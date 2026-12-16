//! Telemetry from kitty, the k10s node agent.
//!
//! Kitty runs as a DaemonSet and serves Prometheus text on `:9100/metrics`
//! (metric names contain dots: `gpu.sm_utilization{gpu_id="0"} 42`). We find
//! its pods with a reflector, scrape each Ready one through the API server's
//! pod proxy every couple of seconds, and send the owning view one typed
//! [`KittyMsg`] per round. Nothing is shared: every view spawns its own.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::time::Duration;

use futures::StreamExt;
use k8s_openapi::api::core::v1::Pod;
use kube::ResourceExt;
use kube::api::Api;
use kube::runtime::{WatchStreamExt, reflector, watcher};

use crate::view::{Tasks, ViewTx};

pub const LABEL_SELECTOR: &str = "app.kubernetes.io/name=kitty";
pub const INSTALL_HINT: &str = "helm install kitty k10s/kitty";
const DEFAULT_PORT: i32 = 9100;
const EVERY: Duration = Duration::from_secs(2);
const TIMEOUT: Duration = Duration::from_secs(3);
// ponytail: fixed fan-out; at 2,000 nodes a round takes ~2,000/32 requests'
// latency. Make it adaptive if rounds start overrunning EVERY.
const PARALLEL: usize = 32;

/// GPU SM utilisation at or above this counts as "working".
pub const BUSY_UTIL: f64 = 5.0;
/// A rank is a straggler when its RTT is this many times its job's median.
pub const STRAGGLER_FACTOR: f64 = 3.0;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct GpuSample {
    /// Percent, 0..=100.
    pub sm_util: Option<f64>,
    pub mem_util: Option<f64>,
    pub mem_used: Option<f64>,
    pub mem_total: Option<f64>,
    pub power_w: Option<f64>,
    pub temp_c: Option<f64>,
}

impl GpuSample {
    pub fn mem_ratio(&self) -> Option<f64> {
        match (self.mem_used, self.mem_total) {
            (Some(u), Some(t)) if t > 0.0 => Some((u / t).clamp(0.0, 1.0)),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct RankSample {
    /// Empty when the process didn't set a job label.
    pub job: String,
    pub rank: Option<u32>,
    pub pid: Option<u32>,
    pub rtt_us: Option<f64>,
    pub retransmits: Option<f64>,
    pub out_segs: Option<f64>,
    pub tx_queue: Option<f64>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct NodeTelemetry {
    pub gpus: BTreeMap<u32, GpuSample>,
    /// Ratio, 0..=1.
    pub cpu_util: Option<f64>,
    pub mem_available: Option<f64>,
    pub ranks: Vec<RankSample>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum ScrapeError {
    /// The kitty pod exists but isn't Ready yet.
    NotReady,
    /// RBAC: the user may not `get pods/proxy`.
    Forbidden,
    Timeout,
    Failed(String),
}

impl ScrapeError {
    pub fn label(&self) -> &str {
        match self {
            ScrapeError::NotReady => "not ready",
            ScrapeError::Forbidden => "pods/proxy forbidden",
            ScrapeError::Timeout => "timeout",
            ScrapeError::Failed(e) => e,
        }
    }
}

pub type Scrape = Result<NodeTelemetry, ScrapeError>;

/// One scrape round: every node that has a kitty pod. An empty map means
/// kitty isn't installed (or not on the filtered node).
#[derive(Debug)]
pub struct KittyMsg(pub BTreeMap<String, Scrape>);

struct Target {
    node: String,
    ns: String,
    pod: String,
    port: i32,
    ready: bool,
}

fn target(pod: &Pod) -> Option<Target> {
    let spec = pod.spec.as_ref()?;
    let node = spec.node_name.clone()?;
    let port = spec
        .containers
        .iter()
        .flat_map(|c| c.ports.iter().flatten())
        .find(|p| p.name.as_deref() == Some("metrics"))
        .map_or(DEFAULT_PORT, |p| p.container_port);
    let ready = pod
        .status
        .as_ref()
        .and_then(|s| s.conditions.as_ref())
        .is_some_and(|c| c.iter().any(|c| c.type_ == "Ready" && c.status == "True"));
    Some(Target {
        node,
        ns: pod.namespace().unwrap_or_default(),
        pod: pod.name_any(),
        port,
        ready,
    })
}

/// Discover kitty pods (optionally on one node) and scrape them every 2s
/// until the view drops `tasks` or goes away.
pub fn spawn(client: kube::Client, node: Option<String>, tx: ViewTx, tasks: &mut Tasks) {
    let mut cfg = watcher::Config::default().labels(LABEL_SELECTOR);
    if let Some(n) = &node {
        cfg = cfg.fields(&format!("spec.nodeName={n}"));
    }
    let (store, writer) = reflector::store();
    let api: Api<Pod> = Api::all(client.clone());
    tasks.spawn(async move {
        let stream = reflector::reflector(writer, watcher::watcher(api, cfg).default_backoff());
        stream.for_each(|_| async {}).await;
    });
    tasks.spawn(async move {
        if store.wait_until_ready().await.is_err() {
            return;
        }
        let mut first = true;
        loop {
            if !first {
                // ponytail: every 2s, stretched to 5ms per node so a 2,000
                // node fleet costs the API server ~200 proxy req/s, not 1,000.
                let n = store.state().len() as u32;
                tokio::time::sleep(EVERY.max(Duration::from_millis(5) * n)).await;
            }
            first = false;
            // One target per node; prefer a Ready pod during rollouts.
            let mut by_node: BTreeMap<String, Target> = BTreeMap::new();
            for t in store.state().iter().filter_map(|p| target(p)) {
                if !by_node.get(&t.node).is_some_and(|old| old.ready) {
                    by_node.insert(t.node.clone(), t);
                }
            }
            let round: BTreeMap<String, Scrape> = futures::stream::iter(by_node.into_values())
                .map(|t| {
                    let client = client.clone();
                    async move {
                        let r = if t.ready {
                            scrape(&client, &t).await
                        } else {
                            Err(ScrapeError::NotReady)
                        };
                        (t.node, r)
                    }
                })
                .buffer_unordered(PARALLEL)
                .collect()
                .await;
            if !tx.send(KittyMsg(round)) {
                break;
            }
        }
    });
}

async fn scrape(client: &kube::Client, t: &Target) -> Scrape {
    let path = format!(
        "/api/v1/namespaces/{}/pods/{}:{}/proxy/metrics",
        t.ns, t.pod, t.port
    );
    let req = http::Request::get(path)
        .body(Vec::new())
        .map_err(|e| ScrapeError::Failed(e.to_string()))?;
    match tokio::time::timeout(TIMEOUT, client.request_text(req)).await {
        Err(_) => Err(ScrapeError::Timeout),
        Ok(Err(kube::Error::Api(s))) if s.is_forbidden() => Err(ScrapeError::Forbidden),
        Ok(Err(kube::Error::Api(s))) => Err(ScrapeError::Failed(format!("HTTP {}", s.code))),
        Ok(Err(e)) => Err(ScrapeError::Failed(e.to_string())),
        Ok(Ok(text)) => Ok(NodeTelemetry::parse(&text)),
    }
}

// ------------------------------------------------------------- parsing

/// One line of Prometheus text exposition.
#[derive(Debug, PartialEq)]
pub struct Sample<'a> {
    pub name: &'a str,
    pub labels: Vec<(&'a str, Cow<'a, str>)>,
    pub value: f64,
}

impl Sample<'_> {
    pub fn label(&self, key: &str) -> Option<&str> {
        self.labels
            .iter()
            .find(|(k, _)| *k == key)
            .map(|(_, v)| v.as_ref())
    }
}

/// Parse Prometheus text format. Malformed lines are skipped, never fatal.
/// Metric names may contain any non-space characters (kitty uses dots).
pub fn parse(text: &str) -> impl Iterator<Item = Sample<'_>> {
    text.lines().filter_map(parse_line)
}

fn parse_line(line: &str) -> Option<Sample<'_>> {
    let line = line.trim();
    if line.is_empty() || line.starts_with('#') {
        return None;
    }
    let name_end = line.find(|c: char| c == '{' || c.is_whitespace())?;
    let name = &line[..name_end];
    let mut rest = &line[name_end..];
    let mut labels = Vec::new();
    if let Some(r) = rest.strip_prefix('{') {
        rest = r;
        loop {
            rest = rest.trim_start_matches([' ', ',']);
            if let Some(r) = rest.strip_prefix('}') {
                rest = r;
                break;
            }
            let eq = rest.find('=')?;
            let key = rest[..eq].trim();
            let (val, r) = quoted(rest[eq + 1..].trim_start())?;
            labels.push((key, val));
            rest = r;
        }
    }
    // Value, then an optional timestamp we ignore.
    let value = parse_value(rest.split_whitespace().next()?)?;
    (!name.is_empty()).then_some(Sample {
        name,
        labels,
        value,
    })
}

/// A `"..."` label value with `\\`, `\"` and `\n` escapes; returns the
/// value and what follows the closing quote.
fn quoted(s: &str) -> Option<(Cow<'_, str>, &str)> {
    let body = s.strip_prefix('"')?;
    let mut owned: Option<String> = None;
    let mut chars = body.char_indices();
    while let Some((i, c)) = chars.next() {
        match c {
            '"' => {
                let v = owned.map_or(Cow::Borrowed(&body[..i]), Cow::Owned);
                return Some((v, &body[i + 1..]));
            }
            '\\' => {
                let o = owned.get_or_insert_with(|| body[..i].to_string());
                match chars.next()?.1 {
                    'n' => o.push('\n'),
                    other => o.push(other),
                }
            }
            c => {
                if let Some(o) = owned.as_mut() {
                    o.push(c);
                }
            }
        }
    }
    None
}

fn parse_value(s: &str) -> Option<f64> {
    match s {
        "NaN" => Some(f64::NAN),
        "+Inf" | "Inf" => Some(f64::INFINITY),
        "-Inf" => Some(f64::NEG_INFINITY),
        _ => s.parse().ok(),
    }
}

/// Real readings only: NaN, ±Inf and negatives (counter overflow in a
/// broken exporter) become "no data" instead of nonsense on screen.
fn reading(v: f64) -> Option<f64> {
    (v.is_finite() && v >= 0.0).then_some(v)
}

/// `gpu.sm_utilization` and `gpu_sm_utilization` both match `("gpu", "sm_utilization")`.
fn split_name<'a>(name: &'a str, prefix: &str) -> Option<&'a str> {
    name.strip_prefix(prefix)?.strip_prefix(['.', '_'])
}

impl NodeTelemetry {
    pub fn parse(text: &str) -> Self {
        let mut t = NodeTelemetry::default();
        let mut ranks: BTreeMap<(String, Option<u32>, Option<u32>), RankSample> = BTreeMap::new();
        for s in parse(text) {
            let v = reading(s.value);
            if let Some(m) = split_name(s.name, "gpu") {
                let Some(id) = s.label("gpu_id").and_then(|i| i.parse().ok()) else {
                    continue;
                };
                let g = t.gpus.entry(id).or_default();
                match m {
                    "sm_utilization" => g.sm_util = v.map(|v| v.min(100.0)),
                    "memory_utilization" => g.mem_util = v.map(|v| v.min(100.0)),
                    "memory_used" => g.mem_used = v,
                    "memory_total" => g.mem_total = v,
                    "power_draw_watts" => g.power_w = v,
                    "temperature_c" => g.temp_c = v,
                    _ => {}
                }
            } else if let Some(m) = split_name(s.name, "sys") {
                match m {
                    "cpu_utilization" => t.cpu_util = v.map(|v| v.min(1.0)),
                    "memory_available_bytes" => t.mem_available = v,
                    _ => {}
                }
            } else if let Some(m) = split_name(s.name, "net") {
                let job = s.label("job").unwrap_or_default().to_string();
                let rank = s.label("rank").and_then(|r| r.parse().ok());
                let pid = s.label("pid").and_then(|r| r.parse().ok());
                let r = ranks
                    .entry((job.clone(), rank, pid))
                    .or_insert_with(|| RankSample {
                        job,
                        rank,
                        pid,
                        ..Default::default()
                    });
                match m {
                    "tcp_rtt_us" => r.rtt_us = v,
                    "tcp_retransmits" => r.retransmits = v,
                    "tcp_out_segs" => r.out_segs = v,
                    "tcp_tx_queue_bytes" => r.tx_queue = v,
                    _ => {}
                }
            }
        }
        t.ranks = ranks.into_values().collect();
        t
    }

    /// GPUs reporting SM util at or above [`BUSY_UTIL`].
    pub fn busy_gpus(&self) -> u32 {
        self.gpus
            .values()
            .filter(|g| g.sm_util.is_some_and(|u| u >= BUSY_UTIL))
            .count() as u32
    }

    pub fn avg_util(&self) -> Option<f64> {
        mean(self.gpus.values().filter_map(|g| g.sm_util))
    }
}

pub fn mean(it: impl Iterator<Item = f64>) -> Option<f64> {
    let (n, sum) = it.fold((0usize, 0.0), |(n, s), v| (n + 1, s + v));
    (n > 0).then(|| sum / n as f64)
}

/// Allocated GPUs that aren't doing work: allocated minus busy, but only
/// when kitty reported GPUs for the node (no data is not "idle").
pub fn idle_gpus(allocated: u32, t: &NodeTelemetry) -> Option<u32> {
    (!t.gpus.is_empty()).then(|| allocated.saturating_sub(t.busy_gpus()))
}

// ----------------------------------------------------------- stragglers

pub fn median(mut v: Vec<f64>) -> Option<f64> {
    if v.is_empty() {
        return None;
    }
    v.sort_by(f64::total_cmp);
    let m = v.len() / 2;
    Some(if v.len().is_multiple_of(2) {
        (v[m - 1] + v[m]) / 2.0
    } else {
        v[m]
    })
}

/// Median RTT per job, over every rank that reported one.
pub fn job_medians<'a>(ranks: impl Iterator<Item = &'a RankSample>) -> BTreeMap<String, f64> {
    let mut by_job: BTreeMap<String, Vec<f64>> = BTreeMap::new();
    for r in ranks {
        if let Some(rtt) = r.rtt_us {
            by_job.entry(r.job.clone()).or_default().push(rtt);
        }
    }
    by_job
        .into_iter()
        .filter_map(|(j, v)| Some((j, median(v)?)))
        .collect()
}

pub fn is_straggler(rtt_us: f64, median_us: f64) -> bool {
    median_us > 0.0 && rtt_us >= STRAGGLER_FACTOR * median_us
}

#[derive(Clone, Debug, PartialEq)]
pub struct Straggler {
    pub job: String,
    pub rank: Option<u32>,
    pub node: String,
    pub rtt_us: f64,
    pub median_us: f64,
}

/// Ranks whose RTT is at least 3× their job's median, worst first.
pub fn stragglers<'a>(
    round: impl Iterator<Item = (&'a str, &'a NodeTelemetry)> + Clone,
) -> Vec<Straggler> {
    let medians = job_medians(round.clone().flat_map(|(_, t)| &t.ranks));
    let mut out: Vec<Straggler> = round
        .flat_map(|(node, t)| t.ranks.iter().map(move |r| (node, r)))
        .filter_map(|(node, r)| {
            let rtt = r.rtt_us?;
            let med = *medians.get(&r.job)?;
            is_straggler(rtt, med).then(|| Straggler {
                job: r.job.clone(),
                rank: r.rank,
                node: node.to_string(),
                rtt_us: rtt,
                median_us: med,
            })
        })
        .collect();
    out.sort_by(|a, b| (b.rtt_us / b.median_us).total_cmp(&(a.rtt_us / a.median_us)));
    out
}

/// `850µs`, `2.1ms`, `51ms`.
pub fn fmt_us(us: f64) -> String {
    if us < 1000.0 {
        format!("{us:.0}µs")
    } else if us < 10_000.0 {
        format!("{:.1}ms", us / 1000.0)
    } else {
        format!("{:.0}ms", us / 1000.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_kitty_text() {
        let text = r#"
# HELP gpu.sm_utilization SM busy
# TYPE gpu.sm_utilization gauge
gpu.sm_utilization{gpu_id="0",node="n",vendor="nvidia"} 42
gpu.sm_utilization{gpu_id="1",node="n",vendor="nvidia"} 0.5 1700000000000
gpu.memory_used{gpu_id="0",node="n"} 4e9
gpu.memory_total{gpu_id="0",node="n"} 8e9
gpu.temperature_c{gpu_id="1"} NaN
gpu.power_draw_watts{gpu_id="1"} +Inf
gpu.memory_used{gpu_id="1"} -2147483648
sys.cpu_utilization{node="n"} 0.25
sys.memory_available_bytes{node="n"} 8000000000
net.tcp_rtt_us{node="n",pid="4003",rank="3",job="llama"} 50557
net.tcp_retransmits{node="n",pid="4003",rank="3",job="llama"} 1204
garbage line without value
gpu.sm_utilization{gpu_id="9" 7
"#;
        let t = NodeTelemetry::parse(text);
        assert_eq!(t.gpus.len(), 2, "broken label set is skipped");
        assert_eq!(t.gpus[&0].sm_util, Some(42.0));
        assert_eq!(t.gpus[&0].mem_ratio(), Some(0.5));
        assert_eq!(t.gpus[&1].sm_util, Some(0.5), "timestamp ignored");
        assert_eq!(t.gpus[&1].temp_c, None, "NaN is no data");
        assert_eq!(t.gpus[&1].power_w, None, "Inf is no data");
        assert_eq!(t.gpus[&1].mem_used, None, "negative is no data");
        assert_eq!(t.cpu_util, Some(0.25));
        assert_eq!(t.mem_available, Some(8e9));
        assert_eq!(t.ranks.len(), 1);
        let r = &t.ranks[0];
        assert_eq!(
            (r.job.as_str(), r.rank, r.pid),
            ("llama", Some(3), Some(4003))
        );
        assert_eq!(r.rtt_us, Some(50557.0));
        assert_eq!(r.retransmits, Some(1204.0));
        assert_eq!(r.tx_queue, None);
    }

    #[test]
    fn label_escapes_and_specials() {
        let s: Vec<_> = parse(r#"m{a="x\"y",b="back\\slash", c="new\nline",} -Inf"#).collect();
        assert_eq!(s.len(), 1);
        assert_eq!(s[0].label("a"), Some("x\"y"));
        assert_eq!(s[0].label("b"), Some("back\\slash"));
        assert_eq!(s[0].label("c"), Some("new\nline"));
        assert_eq!(s[0].value, f64::NEG_INFINITY);
        let s: Vec<_> = parse("up 1\nnan_metric NaN\n  # comment\n").collect();
        assert_eq!(s[0].name, "up");
        assert!(s[1].value.is_nan());
        assert_eq!(s.len(), 2);
        // Prometheus-legal underscore names map the same as kitty's dots.
        let t = NodeTelemetry::parse(r#"gpu_sm_utilization{gpu_id="0"} 9"#);
        assert_eq!(t.gpus[&0].sm_util, Some(9.0));
    }

    fn gpus(utils: &[f64]) -> NodeTelemetry {
        NodeTelemetry {
            gpus: utils
                .iter()
                .enumerate()
                .map(|(i, &u)| {
                    (
                        i as u32,
                        GpuSample {
                            sm_util: Some(u),
                            ..Default::default()
                        },
                    )
                })
                .collect(),
            ..Default::default()
        }
    }

    #[test]
    fn idle_is_allocated_minus_busy() {
        let t = gpus(&[90.0, 80.0, 5.0, 4.9, 0.0, 0.0, 70.0, 60.0]);
        assert_eq!(t.busy_gpus(), 5);
        assert_eq!(idle_gpus(8, &t), Some(3));
        assert_eq!(
            idle_gpus(4, &t),
            Some(0),
            "busy beyond allocated never goes negative"
        );
        assert_eq!(
            idle_gpus(8, &NodeTelemetry::default()),
            None,
            "no data is not idle"
        );
        assert_eq!(t.avg_util().map(|u| u.round()), Some(39.0));
    }

    fn rank(job: &str, r: u32, rtt: f64) -> RankSample {
        RankSample {
            job: job.into(),
            rank: Some(r),
            rtt_us: Some(rtt),
            ..Default::default()
        }
    }

    #[test]
    fn straggler_vs_job_median() {
        let a = NodeTelemetry {
            ranks: vec![rank("llama", 0, 2000.0), rank("llama", 1, 2100.0)],
            ..Default::default()
        };
        let b = NodeTelemetry {
            ranks: vec![
                rank("llama", 2, 1900.0),
                rank("llama", 3, 51000.0),
                rank("solo", 0, 90000.0),
            ],
            ..Default::default()
        };
        let round = [("a", &a), ("b", &b)];
        let s = stragglers(round.iter().copied());
        assert_eq!(s.len(), 1, "a lone rank is its own median");
        assert_eq!((s[0].job.as_str(), s[0].rank), ("llama", Some(3)));
        assert_eq!(s[0].node, "b");
        assert_eq!(s[0].median_us, 2050.0);
        assert!(!is_straggler(5999.0, 2000.0));
        assert!(is_straggler(6000.0, 2000.0));
        assert!(!is_straggler(1.0, 0.0));
        assert_eq!(median(vec![]), None);
        assert_eq!(fmt_us(51000.0), "51ms");
        assert_eq!(fmt_us(2050.0), "2.0ms");
    }
}
