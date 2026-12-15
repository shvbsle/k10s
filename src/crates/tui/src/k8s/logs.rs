//! Follow one container's logs in a background task and hand the owning
//! view batches of raw lines. Reconnects with backoff when the stream ends
//! (container restart, network blip) and resumes from the last timestamp.

use std::time::Duration;

use futures::{AsyncBufReadExt, StreamExt};
use jiff::Timestamp;
use k8s_openapi::api::core::v1::Pod;
use kube::api::{Api, LogParams};

use crate::view::ViewTx;

/// Lines fetched on the first connect.
const TAIL: i64 = 500;
/// A batch is flushed when it gets this big, or after `FLUSH`.
const BATCH: usize = 500;
const FLUSH: Duration = Duration::from_millis(50);
const BACKOFF_MAX: Duration = Duration::from_secs(30);

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StreamState {
    Connecting,
    Live,
    /// The stream ended; retrying after the given delay.
    Reconnecting(Duration),
    Error(String),
    /// Finite output (previous logs) was read to the end.
    Done,
}

pub enum Ev {
    /// Raw lines, each starting with the RFC3339 timestamp the API adds.
    Lines(Vec<String>),
    State(StreamState),
}

/// Sent to the view. `gen` lets the view ignore batches from streams it has
/// already replaced (container switch) that were queued before the abort.
pub struct LogMsg {
    pub generation: u64,
    pub stream: usize,
    pub ev: Ev,
}

pub struct Spec {
    pub pod: String,
    pub container: Option<String>,
    pub previous: bool,
}

/// Runs until the view drops its `Tasks` or the main loop goes away.
pub async fn follow(api: Api<Pod>, spec: Spec, tx: ViewTx, generation: u64, stream: usize) {
    let send = |ev| {
        tx.send(LogMsg {
            generation,
            stream,
            ev,
        })
    };
    let mut last: Option<Timestamp> = None;
    let mut backoff = Duration::from_secs(1);
    send(Ev::State(StreamState::Connecting));
    loop {
        let lp = LogParams {
            container: spec.container.clone(),
            follow: !spec.previous,
            previous: spec.previous,
            timestamps: true,
            tail_lines: last.is_none().then_some(TAIL),
            since_time: last,
            ..Default::default()
        };
        match api.log_stream(&spec.pod, &lp).await {
            Ok(reader) => {
                backoff = Duration::from_secs(1);
                if !send(Ev::State(StreamState::Live)) {
                    return;
                }
                let lines = futures::stream::unfold(Box::pin(reader), |mut r| async {
                    let mut buf = Vec::new();
                    match r.read_until(b'\n', &mut buf).await {
                        Ok(0) | Err(_) => None,
                        Ok(_) => Some((String::from_utf8_lossy(&buf).into_owned(), r)),
                    }
                });
                futures::pin_mut!(lines);
                let mut batch = Vec::new();
                let mut tick = tokio::time::interval(FLUSH);
                loop {
                    tokio::select! {
                        line = lines.next() => match line {
                            Some(line) => {
                                if is_new(&line, &mut last) {
                                    batch.push(line);
                                }
                                if batch.len() < BATCH {
                                    continue;
                                }
                            }
                            None => break,
                        },
                        _ = tick.tick(), if !batch.is_empty() => {}
                    }
                    if !send(Ev::Lines(std::mem::take(&mut batch))) {
                        return;
                    }
                }
                if !batch.is_empty() && !send(Ev::Lines(batch)) {
                    return;
                }
            }
            Err(e) => {
                if !send(Ev::State(StreamState::Error(short_error(&e)))) || spec.previous {
                    return;
                }
            }
        }
        if spec.previous {
            send(Ev::State(StreamState::Done));
            return;
        }
        send(Ev::State(StreamState::Reconnecting(backoff)));
        tokio::time::sleep(backoff).await;
        backoff = (backoff * 2).min(BACKOFF_MAX);
    }
}

/// Splits `2024-01-01T00:00:00.123Z message` into timestamp and message.
pub fn split_ts(line: &str) -> (Option<Timestamp>, &str) {
    match line.split_once(' ') {
        Some((ts, rest)) => match ts.parse() {
            Ok(t) => (Some(t), rest),
            Err(_) => (None, line),
        },
        None => match line.parse() {
            Ok(t) => (Some(t), ""),
            Err(_) => (None, line),
        },
    }
}

/// `since_time` has second precision, so a reconnect replays part of the
/// last second. Drop anything not strictly newer than what we have.
fn is_new(line: &str, last: &mut Option<Timestamp>) -> bool {
    match split_ts(line).0 {
        Some(t) if last.is_some_and(|l| t <= l) => false,
        Some(t) => {
            *last = Some(t);
            true
        }
        None => true,
    }
}

/// The API's message without the HTTP noise around it.
fn short_error(e: &kube::Error) -> String {
    match e {
        kube::Error::Api(s) => s.message.clone(),
        e => e.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_timestamp() {
        let (t, msg) = split_ts("2026-12-15T02:40:34.300492326Z GET /v1 200");
        assert_eq!(msg, "GET /v1 200");
        assert_eq!(t.unwrap().as_second(), 1_797_302_434);
        assert_eq!(split_ts("no timestamp here"), (None, "no timestamp here"));
    }

    #[test]
    fn dedupes_replayed_lines() {
        let mut last = None;
        assert!(is_new("2026-12-15T02:40:34.1Z a", &mut last));
        assert!(is_new("2026-12-15T02:40:34.2Z b", &mut last));
        // Reconnect with since_time floored to :34 replays both.
        assert!(!is_new("2026-12-15T02:40:34.1Z a", &mut last));
        assert!(!is_new("2026-12-15T02:40:34.2Z b", &mut last));
        assert!(is_new("2026-12-15T02:40:34.3Z c", &mut last));
        assert!(is_new("garbage", &mut last));
    }
}
