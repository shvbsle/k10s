//! The landing screen: every node, GPU allocation against real utilisation,
//! and what kitty says about it.
//!
//! Data: nodes and ALL pods (allocation is cluster-wide), plus a kitty
//! scraper. Watch events only mark the view dirty; a 250ms tick turns that
//! into at most four row rebuilds a second, however busy the cluster is.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::marker::PhantomData;
use std::sync::Arc;
use std::time::Duration;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use k8s_openapi::api::core::v1::{Node, Pod};
use k8s_openapi::apimachinery::pkg::apis::meta::v1::Time;
use kube::ResourceExt;
use kube::api::{Api, Patch, PatchParams};
use kube::runtime::reflector::Store;
use kube::runtime::watcher;
use ratatui::Frame;
use ratatui::layout::Constraint::{self, Fill, Length};
use ratatui::layout::{Layout, Rect};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Paragraph};

use crate::k8s::kitty::{self, KittyMsg, NodeTelemetry, Scrape, Straggler};
use crate::k8s::watch::{WatchMsg, reflect};
use crate::k8s::{format, gpu};
use crate::theme;
use crate::view::{Action, Confirm, Ctx, Hint, Level, Msg, Payload, Tasks, View, ViewTx};
use crate::views::node::NodeView;
use crate::views::pods::PodsKind;
use crate::views::resource::{display_name, kubectl_edit, to_value};
use crate::views::{describe::DescribeView, yaml::YamlView};
use crate::widgets::bar;
use crate::widgets::table::{Column, Row, SortKey, Table, col};

pub fn new() -> FleetView {
    FleetView::default()
}

// ------------------------------------------------------------- history

/// Samples kept per series: 4 minutes at kitty's 2s cadence.
pub const HISTORY: usize = 120;

/// A fixed-size ring of utilisation percentages.
#[derive(Clone, Default, Debug)]
pub struct Ring(VecDeque<f32>);

impl Ring {
    pub fn push(&mut self, pct: f64) {
        if self.0.len() == HISTORY {
            self.0.pop_front();
        }
        self.0.push_back(pct as f32);
    }
}

/// Util history for one node: GPU average, CPU, and each GPU.
#[derive(Clone, Default, Debug)]
pub struct NodeHist {
    pub gpu: Ring,
    pub cpu: Ring,
    pub gpus: BTreeMap<u32, Ring>,
}

impl NodeHist {
    pub fn record(&mut self, t: &NodeTelemetry) {
        if let Some(u) = t.avg_util() {
            self.gpu.push(u);
        }
        if let Some(c) = t.cpu_util {
            self.cpu.push(c * 100.0);
        }
        for (id, g) in &t.gpus {
            if let Some(u) = g.sm_util {
                self.gpus.entry(*id).or_default().push(u);
            }
        }
        self.gpus.retain(|id, _| t.gpus.contains_key(id));
    }
}

const BLOCKS: [char; 8] = ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];

/// The newest `width` samples of a 0..=100 series as block characters,
/// right-aligned so "now" is always the last column.
pub fn spark(r: &Ring, width: usize) -> String {
    let n = r.0.len().min(width);
    let mut s = " ".repeat(width - n);
    for v in r.0.iter().skip(r.0.len() - n) {
        let i = (v.clamp(0.0, 100.0) / 100.0 * 7.0).round() as usize;
        s.push(BLOCKS[i]);
    }
    s
}

// ---------------------------------------------------------------- rows

/// Everything one node row shows, computed once per rebuild.
pub struct NodeData {
    pub obj: Arc<Node>,
    pub name: String,
    instance: String,
    created: Option<Time>,
    status: &'static str,
    cordoned: bool,
    gpu_total: u32,
    gpu_label: String,
    gpu_alloc: u32,
    cpu_req: i64,
    cpu_alloc: i64,
    mem_req: f64,
    mem_alloc: f64,
    pods: u32,
    util: Option<f64>,
    mem_pct: Option<f64>,
    temp: Option<f64>,
    power: Option<f64>,
    cpu_util: Option<f64>,
    idle: Option<u32>,
    util_spark: String,
    cpu_spark: String,
}

impl NodeData {
    fn free(&self) -> u32 {
        self.gpu_total.saturating_sub(self.gpu_alloc)
    }

    fn ready(&self) -> bool {
        self.status == "Ready"
    }
}

pub fn node_status(n: &Node) -> &'static str {
    let ready = n
        .status
        .as_ref()
        .and_then(|s| s.conditions.as_ref())
        .and_then(|c| c.iter().find(|c| c.type_ == "Ready"));
    match ready.map(|c| c.status.as_str()) {
        Some("True") => "Ready",
        Some("False") => "NotReady",
        _ => "Unknown",
    }
}

pub fn cordoned(n: &Node) -> bool {
    n.spec.as_ref().and_then(|s| s.unschedulable) == Some(true)
}

/// `8× H100-80GB-HBM3`, or the accelerator family when unlabelled.
pub fn gpu_label(n: &Node) -> String {
    match gpu::node_accel(n) {
        Some((accel, c)) => format!("{c}× {}", gpu::gpu_model(n).unwrap_or(accel.label())),
        None => String::new(),
    }
}

/// One column of a fleet tab. Tabs are lists of these, so the three row
/// types share every cell renderer.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum F {
    Node,
    Instance,
    Gpu,
    Alloc,
    Util,
    Mem,
    Temp,
    Power,
    Flags,
    Status,
    Age,
    Cpu,
    MemReq,
    CpuUtil,
    Pods,
}

const DASH: &str = "—";

fn dash() -> Line<'static> {
    Line::styled(DASH, theme::faint())
}

fn ratio(a: f64, b: f64) -> f64 {
    if b > 0.0 { a / b } else { 0.0 }
}

fn bar_text(r: f64, color: ratatui::style::Color, text: String) -> Line<'static> {
    let mut l = bar(r, 6, color);
    l.spans
        .push(Span::styled(format!(" {text}"), theme::fg(theme::FG)));
    l
}

fn util_cell(spark: &str, pct: Option<f64>, loud: bool) -> Line<'_> {
    let Some(p) = pct else {
        return dash();
    };
    // Low util only matters when someone is paying for the GPUs.
    let color = if loud { theme::util(p) } else { theme::DIM };
    Line::from(vec![
        Span::styled(spark, theme::fg(color)),
        Span::styled(format!(" {p:>3.0}%"), theme::fg(color)),
    ])
}

impl NodeData {
    fn cell(&self, f: F) -> Line<'_> {
        match f {
            F::Node => Line::styled(&*self.name, theme::fg(theme::FG)),
            F::Instance if self.instance.is_empty() => dash(),
            F::Instance => Line::styled(&*self.instance, theme::dim()),
            F::Gpu if self.gpu_total == 0 => Line::styled("·", theme::faint()),
            F::Gpu => Line::styled(&*self.gpu_label, theme::fg(theme::GPU)),
            F::Alloc if self.gpu_total == 0 => Line::styled("·", theme::faint()),
            F::Alloc => bar_text(
                ratio(self.gpu_alloc as f64, self.gpu_total as f64),
                theme::GPU,
                format!("{}/{}", self.gpu_alloc, self.gpu_total),
            ),
            F::Util if self.gpu_total == 0 => Line::styled("·", theme::faint()),
            F::Util => util_cell(&self.util_spark, self.util, self.idle.unwrap_or(0) > 0),
            F::Mem => match self.mem_pct {
                Some(p) => Line::styled(format!("{:.0}%", p * 100.0), theme::dim()),
                None => dash(),
            },
            F::Temp => match self.temp {
                Some(t) => Line::styled(format!("{t:.0}°C"), theme::fg(theme::temp(t))),
                None => dash(),
            },
            F::Power => match self.power {
                Some(w) if w >= 1000.0 => {
                    Line::styled(format!("{:.1}kW", w / 1000.0), theme::dim())
                }
                Some(w) => Line::styled(format!("{w:.0}W"), theme::dim()),
                None => dash(),
            },
            F::Flags => self.flags(),
            F::Status => {
                let mut s = vec![Span::styled(
                    self.status,
                    if self.ready() {
                        theme::dim()
                    } else {
                        theme::bold(theme::BAD)
                    },
                )];
                if self.cordoned {
                    s.push(Span::styled(",Cordoned", theme::fg(theme::WARN)));
                }
                Line::from(s)
            }
            F::Age => Line::styled(format::age(self.created.as_ref()), theme::dim()),
            F::Cpu => bar_text(
                ratio(self.cpu_req as f64, self.cpu_alloc as f64),
                theme::CPU,
                format!(
                    "{}/{}",
                    format::cpu(self.cpu_req),
                    format::cpu(self.cpu_alloc)
                ),
            ),
            F::MemReq => bar_text(
                ratio(self.mem_req, self.mem_alloc),
                theme::CPU,
                format!(
                    "{}/{}",
                    format::bytes(self.mem_req),
                    format::bytes(self.mem_alloc)
                ),
            ),
            F::CpuUtil => util_cell(&self.cpu_spark, self.cpu_util.map(|c| c * 100.0), false),
            F::Pods => Line::styled(self.pods.to_string(), theme::dim()),
        }
    }

    fn flags(&self) -> Line<'_> {
        let mut s = Vec::new();
        let mut badge = |text: String, style| {
            if !s.is_empty() {
                s.push(Span::raw(" "));
            }
            s.push(Span::styled(text, style));
        };
        if let Some(i) = self.idle.filter(|&i| i > 0) {
            badge(format!("IDLE {i}"), theme::bold(theme::BAD));
        }
        if self.free() > 0 {
            badge(format!("FREE {}", self.free()), theme::fg(theme::GPU));
        }
        if !self.ready() {
            badge("NOTREADY".into(), theme::bold(theme::BAD));
        }
        if self.cordoned {
            badge("CORDONED".into(), theme::fg(theme::WARN));
        }
        Line::from(s)
    }

    /// Worst-first: idle GPUs, then broken nodes, then free capacity.
    fn severity(&self) -> f64 {
        let idle = self.idle.unwrap_or(0) as f64;
        idle * 1000.0
            + if self.ready() { 0.0 } else { 500.0 }
            + if self.cordoned { 100.0 } else { 0.0 }
            + self.free() as f64
    }

    fn sort_key(&self, f: F) -> SortKey<'_> {
        let opt = |v: Option<f64>| SortKey::Num(v.unwrap_or(-1.0));
        match f {
            F::Node => SortKey::Str(&self.name),
            F::Instance => SortKey::Str(&self.instance),
            F::Gpu => SortKey::Num(self.gpu_total as f64),
            F::Alloc => SortKey::Num(self.gpu_alloc as f64),
            F::Util => opt(self.util),
            F::Mem => opt(self.mem_pct),
            F::Temp => opt(self.temp),
            F::Power => opt(self.power),
            F::Flags => SortKey::Num(self.severity()),
            F::Status => SortKey::Str(self.status),
            F::Age => SortKey::Num(format::age_secs(self.created.as_ref()) as f64),
            F::Cpu => SortKey::Num(ratio(self.cpu_req as f64, self.cpu_alloc as f64)),
            F::MemReq => SortKey::Num(ratio(self.mem_req, self.mem_alloc)),
            F::CpuUtil => opt(self.cpu_util),
            F::Pods => SortKey::Num(self.pods as f64),
        }
    }
}

/// A fleet tab's column set. `DROP` lists column indices to hide first
/// when the terminal is too narrow.
pub trait TabCols: Send + 'static {
    const FIELDS: &'static [F];
    const COLUMNS: &'static [Column];
    const DROP: &'static [usize];
}

pub struct GpuTab;
pub struct CpuTab;
pub struct AllTab;

impl TabCols for GpuTab {
    const FIELDS: &'static [F] = &[
        F::Node,
        F::Instance,
        F::Gpu,
        F::Alloc,
        F::Util,
        F::Mem,
        F::Temp,
        F::Power,
        F::Flags,
        F::Status,
        F::Age,
    ];
    const COLUMNS: &'static [Column] = &[
        col("NODE", Fill(1)),
        col("INSTANCE", Length(13)),
        col("GPU", Length(17)),
        col("ALLOC", Length(12)),
        col("UTIL", Length(13)),
        col("MEM", Length(4)),
        col("TEMP", Length(4)),
        col("POWER", Length(5)),
        col("FLAGS", Length(15)),
        col("STATUS", Length(8)),
        col("AGE", Length(5)),
    ];
    const DROP: &'static [usize] = &[9, 10, 1, 7, 5, 6];
}

impl TabCols for CpuTab {
    const FIELDS: &'static [F] = &[
        F::Node,
        F::Instance,
        F::Cpu,
        F::MemReq,
        F::CpuUtil,
        F::Pods,
        F::Status,
        F::Age,
    ];
    const COLUMNS: &'static [Column] = &[
        col("NODE", Fill(1)),
        col("INSTANCE", Length(13)),
        col("CPU", Length(16)),
        col("MEM", Length(19)),
        col("CPU UTIL", Length(13)),
        col("PODS", Length(4)),
        col("STATUS", Length(17)),
        col("AGE", Length(5)),
    ];
    const DROP: &'static [usize] = &[7, 1, 4];
}

impl TabCols for AllTab {
    const FIELDS: &'static [F] = &[
        F::Node,
        F::Instance,
        F::Gpu,
        F::Alloc,
        F::Util,
        F::Cpu,
        F::MemReq,
        F::CpuUtil,
        F::Pods,
        F::Flags,
        F::Status,
        F::Age,
    ];
    const COLUMNS: &'static [Column] = &[
        col("NODE", Fill(1)),
        col("INSTANCE", Length(13)),
        col("GPU", Length(17)),
        col("ALLOC", Length(12)),
        col("UTIL", Length(13)),
        col("CPU", Length(16)),
        col("MEM", Length(19)),
        col("CPU UTIL", Length(13)),
        col("PODS", Length(4)),
        col("FLAGS", Length(15)),
        col("STATUS", Length(8)),
        col("AGE", Length(5)),
    ];
    const DROP: &'static [usize] = &[10, 11, 1, 7, 6, 8, 2];
}

/// A node as one tab shows it. The tab is part of the type, so each tab
/// has its own typed table, sort and filter.
pub struct NodeRow<T>(pub Arc<NodeData>, PhantomData<T>);

impl<T: TabCols> Row for NodeRow<T> {
    fn columns() -> &'static [Column] {
        T::COLUMNS
    }

    fn id(&self) -> &str {
        &self.0.name
    }

    fn cell(&self, col: usize) -> Line<'_> {
        T::FIELDS
            .get(col)
            .map_or_else(Line::default, |&f| self.0.cell(f))
    }

    fn sort_key(&self, col: usize) -> SortKey<'_> {
        T::FIELDS
            .get(col)
            .map_or(SortKey::Num(0.0), |&f| self.0.sort_key(f))
    }
}

/// Which columns fit in `width`, dropping `drop` in order until they do.
/// Fill columns count as `min_fill` wide.
pub fn visible(cols: &[Column], drop: &[usize], width: u16, min_fill: u16) -> Vec<bool> {
    let w = |c: &Column| match c.width {
        Constraint::Length(n) | Constraint::Max(n) | Constraint::Min(n) => n,
        _ => min_fill,
    };
    let need = |show: &[bool]| {
        let (n, sum) = cols
            .iter()
            .zip(show)
            .filter(|(_, s)| **s)
            .fold((0u16, 0u16), |(n, s), (c, _)| (n + 1, s + w(c)));
        // borders + highlight symbol + 2-col spacing
        sum + 3 + 2 * n.saturating_sub(1)
    };
    let mut show = vec![true; cols.len()];
    for &i in drop {
        if need(&show) <= width {
            break;
        }
        show[i] = false;
    }
    show
}

// ------------------------------------------------------------- summary

#[derive(Debug, Default, PartialEq)]
pub struct Coverage {
    pub reporting: usize,
    pub of: usize,
    /// True when `of` counts GPU nodes rather than all nodes.
    pub gpu_scope: bool,
    /// Error label -> node count.
    pub errors: BTreeMap<String, usize>,
}

#[derive(Default)]
struct Summary {
    gpu_nodes: usize,
    cpu_nodes: usize,
    gpu_total: u32,
    gpu_alloc: u32,
    idle: Option<u32>,
    util: Option<f64>,
    cpu_req: i64,
    cpu_alloc: i64,
    mem_req: f64,
    mem_alloc: f64,
    /// `None` until the first scrape round; `Some(None)` when kitty is absent.
    kitty: Option<Option<Coverage>>,
    stragglers: Vec<Straggler>,
}

/// kitty coverage over GPU nodes (or every node on a CPU-only cluster).
pub fn coverage(
    gpu_nodes: &[&str],
    all_nodes: &[&str],
    round: &BTreeMap<String, Scrape>,
) -> Option<Coverage> {
    if round.is_empty() {
        return None;
    }
    let gpu_scope = !gpu_nodes.is_empty();
    let scope = if gpu_scope { gpu_nodes } else { all_nodes };
    let mut c = Coverage {
        of: scope.len(),
        gpu_scope,
        ..Default::default()
    };
    for n in scope {
        match round.get(*n) {
            Some(Ok(_)) => c.reporting += 1,
            Some(Err(e)) => *c.errors.entry(e.label().to_string()).or_default() += 1,
            None => *c.errors.entry("no kitty pod".into()).or_default() += 1,
        }
    }
    Some(c)
}

// ---------------------------------------------------------------- view

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
enum Tab {
    #[default]
    Gpu,
    Cpu,
    All,
}

struct Tick;
const TICK: Duration = Duration::from_millis(250);

/// Requests a pod reserves, cached by object identity: the reflector
/// keeps the same `Arc` until the pod changes, so a rebuild over 50k pods
/// only re-parses the ones that did.
type PodCache = HashMap<usize, (Arc<Pod>, Option<(String, gpu::Requests)>)>;

fn pod_entry(p: &Pod) -> Option<(String, gpu::Requests)> {
    let node = p.spec.as_ref()?.node_name.clone()?;
    gpu::holds_resources(p).then(|| (node, gpu::pod_requests(p)))
}

#[derive(Default)]
pub struct FleetView {
    nodes: Option<Store<Node>>,
    pods: Option<Store<Pod>>,
    tasks: Tasks,
    dirty: bool,
    pod_cache: PodCache,
    per_node: HashMap<String, (gpu::Requests, u32)>,
    kitty: Option<BTreeMap<String, Scrape>>,
    hist: HashMap<String, NodeHist>,
    tab: Tab,
    tab_chosen: bool,
    gpu: Table<NodeRow<GpuTab>>,
    cpu: Table<NodeRow<CpuTab>>,
    all: Table<NodeRow<AllTab>>,
    summary: Summary,
    area: Rect,
}

impl<T: TabCols> Default for Table<NodeRow<T>> {
    fn default() -> Self {
        Table::new(0, false)
    }
}

impl FleetView {
    fn aggregate_pods(&mut self) {
        let Some(store) = &self.pods else { return };
        let mut cache = PodCache::with_capacity(self.pod_cache.len());
        let mut per_node: HashMap<String, (gpu::Requests, u32)> = HashMap::new();
        for p in store.state() {
            let key = Arc::as_ptr(&p) as usize;
            let entry = match self.pod_cache.remove(&key) {
                Some(e) => e,
                None => {
                    let e = pod_entry(&p);
                    (p, e)
                }
            };
            if let Some((node, r)) = &entry.1 {
                let (sum, n) = per_node.entry(node.clone()).or_default();
                sum.gpus += r.gpus;
                sum.cpu_millis += r.cpu_millis;
                sum.mem_bytes += r.mem_bytes;
                *n += 1;
            }
            cache.insert(key, entry);
        }
        self.pod_cache = cache;
        self.per_node = per_node;
    }

    fn rebuild(&mut self) {
        let Some(store) = &self.nodes else { return };
        let nodes = store.state();
        let empty = NodeTelemetry::default();
        let mut s = Summary::default();
        let (mut gpu_rows, mut cpu_rows, mut all_rows) = (Vec::new(), Vec::new(), Vec::new());
        let mut idle_sum = 0u32;
        let mut idle_known = false;
        for n in nodes {
            let name = n.name_any();
            let (req, pods) = self.per_node.get(&name).copied().unwrap_or_default();
            let tele = match self.kitty.as_ref().and_then(|k| k.get(&name)) {
                Some(Ok(t)) => Some(t),
                _ => None,
            };
            let t = tele.unwrap_or(&empty);
            let gpu_total = gpu::node_accel(&n).map_or(0, |(_, c)| c);
            let (cpu_alloc, mem_alloc) = gpu::node_allocatable(&n);
            let idle = if gpu_total > 0 {
                kitty::idle_gpus(req.gpus.min(gpu_total), t)
            } else {
                None
            };
            let hist = self.hist.get(&name);
            let d = Arc::new(NodeData {
                instance: gpu::instance_type(&n).unwrap_or_default().to_string(),
                created: n.metadata.creation_timestamp.clone(),
                status: node_status(&n),
                cordoned: cordoned(&n),
                gpu_total,
                gpu_label: gpu_label(&n),
                gpu_alloc: req.gpus,
                cpu_req: req.cpu_millis,
                cpu_alloc,
                mem_req: req.mem_bytes,
                mem_alloc,
                pods,
                util: t.avg_util(),
                mem_pct: kitty::mean(t.gpus.values().filter_map(|g| g.mem_ratio())),
                temp: t.gpus.values().filter_map(|g| g.temp_c).reduce(f64::max),
                power: t
                    .gpus
                    .values()
                    .filter_map(|g| g.power_w)
                    .reduce(|a, b| a + b),
                cpu_util: t.cpu_util,
                idle,
                util_spark: hist.map_or_else(|| spark(&Ring::default(), 8), |h| spark(&h.gpu, 8)),
                cpu_spark: hist.map_or_else(|| spark(&Ring::default(), 8), |h| spark(&h.cpu, 8)),
                name,
                obj: n,
            });
            s.cpu_req += d.cpu_req;
            s.cpu_alloc += d.cpu_alloc;
            s.mem_req += d.mem_req;
            s.mem_alloc += d.mem_alloc;
            if gpu_total > 0 {
                s.gpu_nodes += 1;
                s.gpu_total += gpu_total;
                s.gpu_alloc += d.gpu_alloc.min(gpu_total);
                if let Some(i) = idle {
                    idle_known = true;
                    idle_sum += i;
                }
                gpu_rows.push(NodeRow(d.clone(), PhantomData));
            } else {
                s.cpu_nodes += 1;
                cpu_rows.push(NodeRow(d.clone(), PhantomData));
            }
            all_rows.push(NodeRow(d, PhantomData));
        }
        s.idle = idle_known.then_some(idle_sum);
        if let Some(round) = &self.kitty {
            let ok = || round.values().filter_map(|r| r.as_ref().ok());
            s.util = kitty::mean(ok().flat_map(|t| t.gpus.values().filter_map(|g| g.sm_util)));
            s.stragglers = kitty::stragglers(
                round
                    .iter()
                    .filter_map(|(n, r)| Some((n.as_str(), r.as_ref().ok()?))),
            );
            let gpu_names: Vec<&str> = gpu_rows.iter().map(|r| r.0.name.as_str()).collect();
            let all_names: Vec<&str> = all_rows.iter().map(|r| r.0.name.as_str()).collect();
            s.kitty = Some(coverage(&gpu_names, &all_names, round));
        }
        if !self.tab_chosen {
            self.tab = if s.gpu_nodes == 0 && s.cpu_nodes > 0 {
                Tab::Cpu
            } else {
                Tab::Gpu
            };
        }
        self.gpu.set_rows(gpu_rows);
        self.cpu.set_rows(cpu_rows);
        self.all.set_rows(all_rows);
        self.summary = s;
        // The summary's height depends on the straggler count.
        self.layout_tables();
    }

    fn summary_height(&self) -> u16 {
        let n = self.summary.stragglers.len();
        2 + 2 + n.min(2) as u16 + (n > 2) as u16
    }

    fn split(&self, area: Rect) -> [Rect; 2] {
        Layout::vertical([Length(self.summary_height()), Fill(1)]).areas(area)
    }

    fn layout_tables(&mut self) {
        let [_, t] = self.split(self.area);
        self.gpu.set_area(t);
        self.cpu.set_area(t);
        self.all.set_area(t);
    }

    fn selected(&self) -> Option<&Arc<NodeData>> {
        match self.tab {
            Tab::Gpu => self.gpu.selected().map(|r| &r.0),
            Tab::Cpu => self.cpu.selected().map(|r| &r.0),
            Tab::All => self.all.selected().map(|r| &r.0),
        }
    }

    fn table_key(&mut self, key: KeyEvent) -> bool {
        match self.tab {
            Tab::Gpu => self.gpu.on_key(key),
            Tab::Cpu => self.cpu.on_key(key),
            Tab::All => self.all.on_key(key),
        }
    }

    fn editing(&self) -> bool {
        match self.tab {
            Tab::Gpu => self.gpu.editing(),
            Tab::Cpu => self.cpu.editing(),
            Tab::All => self.all.editing(),
        }
    }

    fn switch_tab(&mut self, forward: bool) {
        const ORDER: [Tab; 3] = [Tab::Gpu, Tab::Cpu, Tab::All];
        let i = ORDER.iter().position(|t| *t == self.tab).unwrap_or(0);
        self.tab = ORDER[(i + if forward { 1 } else { 2 }) % 3];
        self.tab_chosen = true;
    }

    fn open_node(&self, d: &NodeData) -> Action {
        let hist = self.hist.get(&d.name).cloned().unwrap_or_default();
        let medians = self
            .kitty
            .as_ref()
            .map(|round| {
                kitty::job_medians(
                    round
                        .values()
                        .filter_map(|r| r.as_ref().ok())
                        .flat_map(|t| &t.ranks),
                )
            })
            .unwrap_or_default();
        Action::Push(Box::new(NodeView::new(d.obj.clone(), hist, medians)))
    }

    fn render_summary(&self, f: &mut Frame, area: Rect) {
        let s = &self.summary;
        let sep = || Span::styled("   ", theme::dim());
        let mut gpu_line = vec![Span::styled(" GPU  ", theme::header())];
        if s.gpu_total > 0 {
            gpu_line.extend(
                bar(
                    ratio(s.gpu_alloc as f64, s.gpu_total as f64),
                    20,
                    theme::GPU,
                )
                .spans,
            );
            gpu_line.push(Span::styled(
                format!(" {}/{}", s.gpu_alloc, s.gpu_total),
                theme::bold(theme::FG),
            ));
            gpu_line.push(Span::styled(" allocated", theme::dim()));
            let free = s.gpu_total - s.gpu_alloc;
            gpu_line.push(sep());
            gpu_line.push(Span::styled(
                format!("{free} free"),
                if free > 0 {
                    theme::fg(theme::GPU)
                } else {
                    theme::dim()
                },
            ));
            if let Some(i) = s.idle {
                gpu_line.push(sep());
                if i > 0 {
                    gpu_line.push(Span::styled(format!("IDLE {i}"), theme::bold(theme::BAD)));
                    gpu_line.push(Span::styled(
                        format!(" allocated, <{:.0}% SM", kitty::BUSY_UTIL),
                        theme::fg(theme::BAD),
                    ));
                } else {
                    gpu_line.push(Span::styled("0 idle", theme::dim()));
                }
            }
            if let Some(u) = s.util {
                gpu_line.push(sep());
                gpu_line.push(Span::styled("util ", theme::dim()));
                gpu_line.push(Span::styled(
                    format!("{u:.0}%"),
                    theme::bold(theme::util(u)),
                ));
                gpu_line.push(Span::styled(" avg", theme::dim()));
            }
            gpu_line.push(Span::styled(
                format!("   {} GPU nodes", s.gpu_nodes),
                theme::dim(),
            ));
        } else {
            gpu_line.push(Span::styled("no GPU nodes in this cluster", theme::dim()));
        }

        let mut cpu_line = vec![Span::styled(" CPU  ", theme::header())];
        cpu_line.extend(bar(ratio(s.cpu_req as f64, s.cpu_alloc as f64), 20, theme::CPU).spans);
        cpu_line.push(Span::styled(
            format!(" {}/{}", format::cpu(s.cpu_req), format::cpu(s.cpu_alloc)),
            theme::bold(theme::FG),
        ));
        cpu_line.push(Span::styled(" cores", theme::dim()));
        cpu_line.push(sep());
        cpu_line.push(Span::styled("MEM ", theme::header()));
        cpu_line.extend(bar(ratio(s.mem_req, s.mem_alloc), 10, theme::CPU).spans);
        cpu_line.push(Span::styled(
            format!(
                " {}/{}",
                format::bytes(s.mem_req),
                format::bytes(s.mem_alloc)
            ),
            theme::bold(theme::FG),
        ));
        cpu_line.push(sep());
        cpu_line.extend(kitty_spans(s.kitty.as_ref()));

        let mut lines = vec![Line::from(gpu_line), Line::from(cpu_line)];
        for st in s.stragglers.iter().take(2) {
            lines.push(Line::from(vec![
                Span::styled(" ⚠ straggler ", theme::bold(theme::BAD)),
                Span::styled(
                    format!(
                        "{} rank {}",
                        if st.job.is_empty() { "?" } else { &st.job },
                        st.rank.map_or("?".into(), |r| r.to_string())
                    ),
                    theme::bold(theme::FG),
                ),
                Span::styled(" @ ", theme::dim()),
                Span::styled(st.node.clone(), theme::fg(theme::FG)),
                Span::styled("  rtt ", theme::dim()),
                Span::styled(kitty::fmt_us(st.rtt_us), theme::bold(theme::BAD)),
                Span::styled(
                    format!(" vs {} median", kitty::fmt_us(st.median_us)),
                    theme::dim(),
                ),
            ]));
        }
        if s.stragglers.len() > 2 {
            lines.push(Line::styled(
                format!("   +{} more stragglers", s.stragglers.len() - 2),
                theme::fg(theme::BAD),
            ));
        }
        let block = Block::bordered()
            .border_type(BorderType::Rounded)
            .border_style(theme::faint())
            .title(Span::styled(" fleet ", theme::bold(theme::FG)));
        f.render_widget(Paragraph::new(lines).block(block), area);
    }

    fn tabs_title(&self) -> Line<'static> {
        let s = &self.summary;
        let mut spans = vec![Span::raw(" ")];
        for (i, (tab, label, n)) in [
            (Tab::Gpu, "GPU", s.gpu_nodes),
            (Tab::Cpu, "CPU", s.cpu_nodes),
            (Tab::All, "All", s.gpu_nodes + s.cpu_nodes),
        ]
        .into_iter()
        .enumerate()
        {
            if i > 0 {
                spans.push(Span::styled(" │ ", theme::faint()));
            }
            let (ls, ns) = if tab == self.tab {
                (theme::bold(theme::ACCENT), theme::fg(theme::ACCENT))
            } else {
                (theme::dim(), theme::faint())
            };
            spans.push(Span::styled(label, ls));
            spans.push(Span::styled(format!(" {n}"), ns));
        }
        spans.push(Span::raw(" "));
        Line::from(spans)
    }
}

fn kitty_spans(k: Option<&Option<Coverage>>) -> Vec<Span<'static>> {
    let mut v = vec![Span::styled("kitty ", theme::header())];
    match k {
        None => v.push(Span::styled("discovering…", theme::dim())),
        Some(None) => {
            v.push(Span::styled("not installed  ", theme::fg(theme::WARN)));
            v.push(Span::styled(kitty::INSTALL_HINT, theme::key()));
        }
        Some(Some(c)) => {
            let style = if c.reporting == c.of {
                theme::dim()
            } else if c.reporting > 0 {
                theme::fg(theme::WARN)
            } else {
                theme::bold(theme::BAD)
            };
            v.push(Span::styled(
                format!(
                    "{}/{} {}nodes reporting",
                    c.reporting,
                    c.of,
                    if c.gpu_scope { "GPU " } else { "" }
                ),
                style,
            ));
            for (e, n) in &c.errors {
                v.push(Span::styled(format!(" · {n} {e}"), theme::fg(theme::BAD)));
            }
        }
    }
    v
}

/// Cordon or uncordon behind a confirm, patching `spec.unschedulable`.
pub fn cordon(node: &Node) -> Action {
    let name = node.name_any();
    let to = !cordoned(node);
    let verb = if to { "cordon" } else { "uncordon" };
    Action::Confirm(Confirm {
        prompt: format!("{} node {name}?", if to { "Cordon" } else { "Uncordon" }),
        on_yes: Box::new(move |ctx: &Ctx| {
            let api: Api<Node> = Api::all(ctx.client.clone());
            let tx = ctx.tx.clone();
            tokio::spawn(async move {
                let patch = serde_json::json!({"spec": {"unschedulable": to}});
                let (level, text) = match api
                    .patch(&name, &PatchParams::default(), &Patch::Merge(&patch))
                    .await
                {
                    Ok(_) => (Level::Info, format!("{verb}ed {name}")),
                    Err(e) => (Level::Error, format!("{verb} {name}: {e}")),
                };
                let _ = tx.send(Msg::Toast(level, text));
            });
        }),
    })
}

/// d / y / e / c on a node. Shared with the node view.
pub fn node_key(node: &Node, key: KeyEvent, ctx: &Ctx) -> Option<Action> {
    if key.modifiers.contains(KeyModifiers::CONTROL) {
        return None;
    }
    Some(match key.code {
        KeyCode::Char('d') => {
            Action::Push(Box::new(DescribeView::new("Node".into(), to_value(node))))
        }
        KeyCode::Char('y') => {
            Action::Push(Box::new(YamlView::new(display_name(node), to_value(node))))
        }
        KeyCode::Char('e') => Action::Suspend(kubectl_edit(ctx, node)),
        KeyCode::Char('c') => cordon(node),
        _ => return None,
    })
}

impl View for FleetView {
    fn title(&self) -> String {
        "fleet".into()
    }

    fn hints(&self) -> Vec<Hint> {
        vec![
            ("⏎", "node"),
            ("⇥", "tab"),
            ("p", "pods"),
            ("c", "cordon"),
            ("d", "describe"),
            ("y", "yaml"),
            ("e", "edit"),
            ("/", "filter"),
            ("<>", "sort"),
        ]
    }

    fn start(&mut self, ctx: &Ctx, tx: ViewTx) {
        self.tasks = Tasks::default();
        let c = &ctx.client;
        self.nodes = Some(reflect(
            Api::all(c.clone()),
            watcher::Config::default(),
            tx.clone(),
            &mut self.tasks,
        ));
        self.pods = Some(reflect(
            Api::all(c.clone()),
            watcher::Config::default(),
            tx.clone(),
            &mut self.tasks,
        ));
        kitty::spawn(c.clone(), None, tx.clone(), &mut self.tasks);
        self.tasks.spawn(async move {
            let mut t = tokio::time::interval(TICK);
            while tx.send(Tick) {
                t.tick().await;
            }
        });
    }

    fn on_msg(&mut self, payload: Payload) {
        let payload = match payload.downcast::<WatchMsg>() {
            Ok(m) => {
                match *m {
                    WatchMsg::Changed => self.dirty = true,
                    WatchMsg::Error(e) => {
                        self.gpu.error = Some(e.clone());
                        self.cpu.error = Some(e.clone());
                        self.all.error = Some(e);
                    }
                }
                return;
            }
            Err(p) => p,
        };
        let payload = match payload.downcast::<KittyMsg>() {
            Ok(m) => {
                let KittyMsg(round) = *m;
                self.hist.retain(|n, _| round.contains_key(n));
                for (n, r) in &round {
                    if let Ok(t) = r {
                        self.hist.entry(n.clone()).or_default().record(t);
                    }
                }
                self.kitty = Some(round);
                if self.dirty {
                    self.dirty = false;
                    self.aggregate_pods();
                }
                self.rebuild();
                return;
            }
            Err(p) => p,
        };
        if payload.is::<Tick>() && self.dirty {
            self.dirty = false;
            self.aggregate_pods();
            self.rebuild();
        }
    }

    fn on_key(&mut self, key: KeyEvent, ctx: &Ctx) -> Action {
        if self.editing() {
            self.table_key(key);
            return Action::None;
        }
        match key.code {
            KeyCode::Tab => {
                self.switch_tab(true);
                return Action::None;
            }
            KeyCode::BackTab => {
                self.switch_tab(false);
                return Action::None;
            }
            _ => {}
        }
        if let Some(d) = self.selected().cloned() {
            match key.code {
                KeyCode::Enter => return self.open_node(&d),
                KeyCode::Char('p') => {
                    return Action::Push(Box::new(
                        PodsKind {
                            node: Some(d.name.clone()),
                            ..Default::default()
                        }
                        .view(),
                    ));
                }
                _ => {}
            }
            if let Some(a) = node_key(&d.obj, key, ctx) {
                return a;
            }
        }
        if self.table_key(key) {
            Action::None
        } else {
            Action::Unhandled
        }
    }

    fn set_area(&mut self, area: Rect) {
        self.area = area;
        self.layout_tables();
    }

    fn render(&self, f: &mut Frame, area: Rect, _ctx: &Ctx) {
        let [top, body] = self.split(area);
        self.render_summary(f, top);
        let title = self.tabs_title();
        match self.tab {
            Tab::Gpu => render_tab(&self.gpu, f, body, title),
            Tab::Cpu => render_tab(&self.cpu, f, body, title),
            Tab::All => render_tab(&self.all, f, body, title),
        }
    }

    fn captures_input(&self) -> bool {
        self.editing()
    }

    fn namespaced(&self) -> bool {
        false
    }
}

fn render_tab<T: TabCols>(t: &Table<NodeRow<T>>, f: &mut Frame, area: Rect, title: Line<'_>) {
    let show = visible(T::COLUMNS, T::DROP, area.width, 18);
    t.render_cols(f, area, title, |i, _| show[i]);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tab_columns_line_up() {
        assert_eq!(GpuTab::FIELDS.len(), GpuTab::COLUMNS.len());
        assert_eq!(CpuTab::FIELDS.len(), CpuTab::COLUMNS.len());
        assert_eq!(AllTab::FIELDS.len(), AllTab::COLUMNS.len());
    }

    #[test]
    fn narrow_terminals_drop_low_priority_columns() {
        let wide = visible(GpuTab::COLUMNS, GpuTab::DROP, 220, 18);
        assert!(wide.iter().all(|s| *s));
        let narrow = visible(GpuTab::COLUMNS, GpuTab::DROP, 120, 18);
        assert!(narrow[0] && narrow[8], "NODE and FLAGS always stay");
        assert!(!narrow[9] && !narrow[10], "STATUS and AGE go first");
        for w in [100, 120, 160, 220] {
            for (cols, drop) in [
                (GpuTab::COLUMNS, GpuTab::DROP),
                (CpuTab::COLUMNS, CpuTab::DROP),
                (AllTab::COLUMNS, AllTab::DROP),
            ] {
                let show = visible(cols, drop, w, 18);
                let n = show.iter().filter(|s| **s).count() as u16;
                let sum: u16 = cols
                    .iter()
                    .zip(&show)
                    .filter(|(_, s)| **s)
                    .map(|(c, _)| match c.width {
                        Constraint::Length(n) => n,
                        _ => 18,
                    })
                    .sum();
                assert!(
                    sum + 3 + 2 * (n - 1) <= w
                        || show.iter().filter(|s| !**s).count() == drop.len(),
                    "fits at {w}"
                );
            }
        }
    }

    #[test]
    fn spark_is_right_aligned_and_scaled() {
        let mut r = Ring::default();
        for v in [0.0, 50.0, 100.0, 250.0] {
            r.push(v);
        }
        assert_eq!(spark(&r, 6), "  ▁▅██");
        assert_eq!(spark(&r, 2), "██");
        for _ in 0..500 {
            r.push(1.0);
        }
        assert_eq!(r.0.len(), HISTORY);
    }

    /// `cargo test -p tui --release -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn perf_2000_nodes_50000_pods() {
        use kube::runtime::reflector;
        use kube::runtime::watcher::Event;
        use serde_json::json;
        let (nodes, mut nw) = reflector::store::<Node>();
        let (pods, mut pw) = reflector::store::<Pod>();
        for i in 0..2000 {
            let n: Node = serde_json::from_value(json!({
                "metadata": {"name": format!("node-{i}"), "labels": {"nvidia.com/gpu.product": "NVIDIA-H100-80GB-HBM3"}},
                "status": {"allocatable": {"nvidia.com/gpu": "8", "cpu": "192", "memory": "2000Gi"},
                           "conditions": [{"type": "Ready", "status": "True"}]}
            }))
            .unwrap();
            nw.apply_watcher_event(&Event::Apply(n));
        }
        for i in 0..50_000 {
            let p: Pod = serde_json::from_value(json!({
                "metadata": {"name": format!("p-{i}"), "namespace": "ml", "uid": format!("u{i}")},
                "spec": {"nodeName": format!("node-{}", i % 2000), "containers": [
                    {"name": "a", "resources": {"limits": {"nvidia.com/gpu": "1"}, "requests": {"cpu": "2", "memory": "8Gi"}}}
                ]}
            }))
            .unwrap();
            pw.apply_watcher_event(&Event::Apply(p));
        }
        let mut v = FleetView {
            nodes: Some(nodes),
            pods: Some(pods),
            ..Default::default()
        };
        let t = std::time::Instant::now();
        v.aggregate_pods();
        let cold = t.elapsed();
        let t = std::time::Instant::now();
        v.aggregate_pods();
        v.rebuild();
        let warm = t.elapsed();
        eprintln!("cold aggregate {cold:?}, warm aggregate+rebuild {warm:?}");
        assert_eq!(v.gpu.len(), 2000);
        assert_eq!(v.summary.gpu_alloc, 2000 * 8);
    }

    #[test]
    fn coverage_counts_scope_and_errors() {
        use crate::k8s::kitty::ScrapeError;
        let mut round = BTreeMap::new();
        round.insert("g1".to_string(), Ok(NodeTelemetry::default()));
        round.insert("g2".to_string(), Err(ScrapeError::Forbidden));
        round.insert("c1".to_string(), Ok(NodeTelemetry::default()));
        let c = coverage(&["g1", "g2", "g3"], &["g1", "g2", "g3", "c1"], &round).unwrap();
        assert_eq!((c.reporting, c.of, c.gpu_scope), (1, 3, true));
        assert_eq!(c.errors["pods/proxy forbidden"], 1);
        assert_eq!(c.errors["no kitty pod"], 1);
        let c = coverage(&[], &["c1"], &round).unwrap();
        assert_eq!((c.reporting, c.of, c.gpu_scope), (1, 1, false));
        assert_eq!(coverage(&["g1"], &["g1"], &BTreeMap::new()), None);
    }
}
