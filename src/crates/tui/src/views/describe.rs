//! `kubectl describe`, typed and GPU-aware: per-kind sections built once
//! from the object, plus its events refreshed every few seconds.

mod doc;
mod sections;

use std::time::Duration;

use crossterm::event::KeyEvent;
use jiff::Timestamp;
use k8s_openapi::api::core::v1::Event;
use kube::api::{Api, ListParams};
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::text::{Line, Span};

use crate::k8s::format;
use crate::theme;
use crate::view::{Action, Ctx, Hint, Payload, Tasks, View, ViewTx};
use crate::widgets::pager::Pager;
use doc::{Doc, bad, dim, v};

const EVENTS_EVERY: Duration = Duration::from_secs(5);

pub struct DescribeView {
    kind: String,
    name: String,
    namespace: Option<String>,
    uid: Option<String>,
    /// Sections built from the object; events are appended below.
    body: Vec<Line<'static>>,
    /// `None` until the first fetch lands.
    events: Option<Result<Vec<EventRow>, String>>,
    pager: Pager,
    tasks: Tasks,
}

/// One event, flattened from the several places the API puts each field.
#[derive(Clone, Debug, PartialEq)]
struct EventRow {
    warning: bool,
    reason: String,
    first: Option<Timestamp>,
    last: Option<Timestamp>,
    count: i32,
    from: String,
    message: String,
}

impl EventRow {
    fn new(e: &Event) -> Self {
        let last = e
            .series
            .as_ref()
            .and_then(|s| s.last_observed_time.as_ref())
            .map(|t| t.0)
            .or_else(|| e.last_timestamp.as_ref().map(|t| t.0))
            .or_else(|| e.event_time.as_ref().map(|t| t.0))
            .or_else(|| e.metadata.creation_timestamp.as_ref().map(|t| t.0));
        let first = e
            .first_timestamp
            .as_ref()
            .map(|t| t.0)
            .or_else(|| e.event_time.as_ref().map(|t| t.0))
            .or(last);
        let count = e
            .series
            .as_ref()
            .and_then(|s| s.count)
            .or(e.count)
            .unwrap_or(1);
        let from = e
            .source
            .as_ref()
            .and_then(|s| s.component.clone())
            .or_else(|| e.reporting_component.clone())
            .unwrap_or_default();
        // Which container, like kubectl: `spec.containers{loader}: ...`.
        let field = e
            .involved_object
            .field_path
            .as_deref()
            .map(|f| format!("{f}: "))
            .unwrap_or_default();
        Self {
            warning: e.type_.as_deref() == Some("Warning"),
            reason: e.reason.clone().unwrap_or_default(),
            first,
            last,
            count,
            from,
            message: format!("{field}{}", e.message.as_deref().unwrap_or_default())
                .replace('\n', " "),
        }
    }
}

/// Events oldest first, newest last, like kubectl.
fn sort_events(rows: &mut [EventRow]) {
    rows.sort_by_key(|r| r.last);
}

/// The Events section: `TYPE REASON AGE FROM MESSAGE`, warnings red.
fn events_section(
    events: &Option<Result<Vec<EventRow>, String>>,
    now: Timestamp,
) -> Vec<Line<'static>> {
    let mut d = Doc::default();
    d.section("Events");
    match events {
        None => d.line(vec![dim("loading…")]),
        Some(Err(e)) => d.line(vec![bad(format!("events unavailable: {e}"))]),
        Some(Ok(rows)) if rows.is_empty() => d.line(vec![dim("none")]),
        Some(Ok(rows)) => {
            let ago = |t: Option<Timestamp>| {
                t.map_or("—".into(), |t| {
                    format::duration(now.as_second() - t.as_second())
                })
            };
            let table = rows
                .iter()
                .map(|r| {
                    let age = if r.count > 1 {
                        format!("{} (x{} over {})", ago(r.last), r.count, ago(r.first))
                    } else {
                        ago(r.last)
                    };
                    let paint = |s: String| if r.warning { bad(s) } else { v(s) };
                    vec![
                        paint(if r.warning { "Warning" } else { "Normal" }.into()),
                        paint(r.reason.clone()),
                        dim(age),
                        dim(r.from.clone()),
                        paint(r.message.clone()),
                    ]
                })
                .collect();
            d.table(&["TYPE", "REASON", "AGE", "FROM", "MESSAGE"], table);
        }
    }
    d.finish()
}

impl DescribeView {
    pub fn new(kind: String, value: serde_json::Value) -> Self {
        let meta = |k: &str| {
            value
                .pointer(&format!("/metadata/{k}"))
                .and_then(|v| v.as_str())
                .map(str::to_string)
        };
        let mut view = Self {
            name: meta("name").unwrap_or_else(|| "?".into()),
            namespace: meta("namespace"),
            uid: meta("uid"),
            body: sections::build(&kind, &value),
            kind,
            events: None,
            pager: Pager::default(),
            tasks: Tasks::default(),
        };
        view.relayout();
        view
    }

    /// `ml/broken-loader`, or just the name for cluster-scoped objects.
    fn target(&self) -> String {
        match &self.namespace {
            Some(ns) => format!("{ns}/{}", self.name),
            None => self.name.clone(),
        }
    }

    fn relayout(&mut self) {
        let mut lines = self.body.clone();
        lines.push(Line::default());
        lines.extend(events_section(&self.events, Timestamp::now()));
        // One column of breathing room inside the border.
        for l in &mut lines {
            l.spans.insert(0, Span::raw(" "));
        }
        self.pager.set_lines(lines);
    }
}

impl View for DescribeView {
    fn title(&self) -> String {
        format!("describe {} {}", self.kind.to_lowercase(), self.target())
    }

    fn hints(&self) -> Vec<Hint> {
        vec![
            ("/", "search"),
            ("n/N", "next/prev"),
            ("w", "wrap"),
            ("#", "line numbers"),
            ("h/l", "pan"),
        ]
    }

    fn start(&mut self, ctx: &Ctx, tx: ViewTx) {
        self.tasks = Tasks::default();
        let Some(uid) = self.uid.clone() else {
            self.events = Some(Ok(Vec::new()));
            return self.relayout();
        };
        let api: Api<Event> = match &self.namespace {
            Some(ns) => Api::namespaced(ctx.client.clone(), ns),
            None => Api::all(ctx.client.clone()),
        };
        // Kubelet reports node events with the node *name* as uid, so
        // match nodes by kind+name like kubectl does.
        let fields = if self.kind == "Node" {
            format!("involvedObject.kind=Node,involvedObject.name={}", self.name)
        } else {
            format!("involvedObject.uid={uid}")
        };
        let lp = ListParams::default().fields(&fields);
        self.tasks.spawn(async move {
            loop {
                let rows = api
                    .list(&lp)
                    .await
                    .map(|list| {
                        let mut rows: Vec<EventRow> =
                            list.items.iter().map(EventRow::new).collect();
                        sort_events(&mut rows);
                        rows
                    })
                    .map_err(|e| e.to_string());
                if !tx.send(rows) {
                    break;
                }
                tokio::time::sleep(EVENTS_EVERY).await;
            }
        });
    }

    fn on_msg(&mut self, payload: Payload) {
        if let Ok(rows) = payload.downcast::<Result<Vec<EventRow>, String>>() {
            self.events = Some(*rows);
            self.relayout();
        }
    }

    fn on_key(&mut self, key: KeyEvent, _ctx: &Ctx) -> Action {
        if self.pager.on_key(key) {
            Action::None
        } else {
            Action::Unhandled
        }
    }

    fn set_area(&mut self, area: Rect) {
        self.pager.set_area(area);
    }

    fn render(&self, f: &mut Frame, area: Rect, _ctx: &Ctx) {
        let title = Line::from(vec![
            Span::styled(
                format!(" describe {} ", self.kind.to_lowercase()),
                theme::bold(theme::FG),
            ),
            Span::styled(self.target(), theme::fg(theme::ACCENT)),
        ]);
        self.pager.render(f, area, title);
    }

    fn captures_input(&self) -> bool {
        self.pager.editing()
    }

    fn namespaced(&self) -> bool {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn event(v: serde_json::Value) -> EventRow {
        EventRow::new(&serde_json::from_value(v).unwrap())
    }

    #[test]
    fn events_sorted_newest_last_with_counts() {
        let now: Timestamp = "2026-01-01T00:10:00Z".parse().unwrap();
        let mut rows = vec![
            event(
                json!({"metadata": {}, "involvedObject": {}, "type": "Warning", "reason": "BackOff",
                "count": 11, "firstTimestamp": "2026-01-01T00:00:00Z", "lastTimestamp": "2026-01-01T00:09:59Z",
                "source": {"component": "kubelet"}, "message": "Back-off restarting"}),
            ),
            event(
                json!({"metadata": {}, "involvedObject": {}, "type": "Normal", "reason": "Scheduled",
                "eventTime": "2026-01-01T00:00:00.000000Z", "reportingComponent": "default-scheduler",
                "message": "assigned"}),
            ),
        ];
        sort_events(&mut rows);
        assert_eq!(rows[0].reason, "Scheduled");
        let lines = events_section(&Some(Ok(rows)), now);
        let text: Vec<String> = lines
            .iter()
            .map(|l| l.to_string().trim_end().to_string())
            .collect();
        assert_eq!(
            text[1],
            "  TYPE     REASON     AGE                FROM               MESSAGE"
        );
        assert_eq!(
            text[2],
            "  Normal   Scheduled  10m                default-scheduler  assigned"
        );
        assert_eq!(
            text[3],
            "  Warning  BackOff    1s (x11 over 10m)  kubelet            Back-off restarting"
        );
        assert_eq!(lines[3].spans[1].style.fg, Some(theme::BAD));
    }

    #[test]
    fn title_and_no_panic_on_empty() {
        let v = DescribeView::new(
            "Pod".into(),
            json!({"metadata": {"name": "broken-loader", "namespace": "ml"}}),
        );
        assert_eq!(v.title(), "describe pod ml/broken-loader");
        let n = DescribeView::new("Node".into(), json!({}));
        assert_eq!(n.title(), "describe node ?");
    }
}
