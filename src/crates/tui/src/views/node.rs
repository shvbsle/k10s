//! One node up close: what it is, what its GPUs are doing, which training
//! ranks run on it, and its pods.

use std::collections::BTreeMap;
use std::sync::Arc;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use k8s_openapi::api::core::v1::{Node, Pod};
use kube::ResourceExt;
use kube::api::Api;
use kube::runtime::reflector::Store;
use kube::runtime::watcher;
use ratatui::Frame;
use ratatui::layout::Constraint::{Fill, Length, Max};
use ratatui::layout::{Layout, Rect};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Cell, Padding, Paragraph, Row as TRow, Table as TTable};

use crate::k8s::kitty::{self, KittyMsg, NodeTelemetry, Scrape};
use crate::k8s::watch::{WatchMsg, reflect};
use crate::k8s::{format, gpu, quantity};
use crate::theme;
use crate::view::{Action, Ctx, Hint, Payload, Tasks, View, ViewTx};
use crate::views::fleet::{self, NodeHist, spark};
use crate::views::pods::{PodRow, PodsKind};
use crate::views::resource::{Kind, display_name, kubectl_edit, to_value};
use crate::views::{describe::DescribeView, yaml::YamlView};
use crate::widgets::bar;
use crate::widgets::table::{Column, Table, col, fit};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Focus {
    Pods,
    Gpus,
    Ranks,
}

pub struct NodeView {
    name: String,
    node: Arc<Node>,
    kind: PodsKind,
    nodes: Option<Store<Node>>,
    pods_store: Option<Store<Pod>>,
    pods: Table<PodRow>,
    req: gpu::Requests,
    pod_count: usize,
    /// `None` until the first round; `Some(None)` when no kitty pod runs here.
    kitty: Option<Option<Scrape>>,
    hist: NodeHist,
    /// Job RTT medians from the fleet (which sees every rank).
    medians: BTreeMap<String, f64>,
    info: Vec<Line<'static>>,
    focus: Focus,
    gpu_scroll: usize,
    rank_scroll: usize,
    area: Rect,
    tasks: Tasks,
}

struct Areas {
    info: Rect,
    gpus: Rect,
    ranks: Rect,
    pods: Rect,
}

impl NodeView {
    pub fn new(node: Arc<Node>, hist: NodeHist, medians: BTreeMap<String, f64>) -> Self {
        let name = node.name_any();
        let mut v = Self {
            kind: PodsKind {
                node: Some(name.clone()),
                ..Default::default()
            },
            name,
            node,
            nodes: None,
            pods_store: None,
            pods: Table::new(1, false),
            req: gpu::Requests::default(),
            pod_count: 0,
            kitty: None,
            hist,
            medians,
            info: Vec::new(),
            focus: Focus::Pods,
            gpu_scroll: 0,
            rank_scroll: 0,
            area: Rect::default(),
            tasks: Tasks::default(),
        };
        v.info = v.info_lines();
        v
    }

    fn tele(&self) -> Option<&NodeTelemetry> {
        match &self.kitty {
            Some(Some(Ok(t))) => Some(t),
            _ => None,
        }
    }

    fn n_gpus(&self) -> usize {
        self.tele().map_or(0, |t| t.gpus.len())
    }

    fn n_ranks(&self) -> usize {
        self.tele().map_or(0, |t| t.ranks.len())
    }

    fn layout(&self, area: Rect) -> Areas {
        let gpu_h = if self.n_gpus() > 0 {
            self.n_gpus() + 3
        } else {
            4
        };
        let top_h = (self.info.len() + 2)
            .max(gpu_h)
            .min(area.height as usize * 55 / 100)
            .max(5) as u16;
        let ranks_h = match self.n_ranks() {
            0 => 0,
            n => (n as u16 + 3).min(9),
        };
        let [top, ranks, pods] =
            Layout::vertical([Length(top_h), Length(ranks_h), Fill(1)]).areas(area);
        let info_w = (area.width * 2 / 5).clamp(44, 66);
        let [info, gpus] = Layout::horizontal([Length(info_w), Fill(1)]).areas(top);
        Areas {
            info,
            gpus,
            ranks,
            pods,
        }
    }

    fn relayout(&mut self) {
        let a = self.layout(self.area);
        self.pods.set_area(a.pods);
        self.gpu_scroll = self
            .gpu_scroll
            .min(self.n_gpus().saturating_sub(rows_in(a.gpus)));
        self.rank_scroll = self
            .rank_scroll
            .min(self.n_ranks().saturating_sub(rows_in(a.ranks)));
        if self.focus == Focus::Ranks && self.n_ranks() == 0 {
            self.focus = Focus::Pods;
        }
    }

    fn rebuild(&mut self) {
        if let Some(n) = self
            .nodes
            .as_ref()
            .and_then(|s| s.state().into_iter().next())
        {
            self.node = n;
        }
        if let Some(store) = &self.pods_store {
            let pods = store.state();
            let mut req = gpu::Requests::default();
            let mut count = 0;
            for p in pods.iter().filter(|p| gpu::holds_resources(p)) {
                let r = gpu::pod_requests(p);
                req.gpus += r.gpus;
                req.cpu_millis += r.cpu_millis;
                req.mem_bytes += r.mem_bytes;
                count += 1;
            }
            self.req = req;
            self.pod_count = count;
            self.pods.set_rows(self.kind.rows(pods));
        }
        self.info = self.info_lines();
        self.relayout();
    }

    fn info_lines(&self) -> Vec<Line<'static>> {
        let n = &*self.node;
        let st = n.status.as_ref();
        let ni = st.and_then(|s| s.node_info.as_ref());
        let dim = |s: String| Span::styled(s, theme::dim());
        let fg = |s: String| Span::styled(s, theme::fg(theme::FG));
        let key = |s: &'static str| Span::styled(format!("{s:<9}"), theme::header());
        let mut out = Vec::new();

        let mut head = vec![key("instance")];
        head.push(fg(gpu::instance_type(n).unwrap_or("—").to_string()));
        if let Some(z) = gpu::label(n, gpu::LABEL_ZONE) {
            head.push(dim(format!(" · {z}")));
        }
        if let Some(i) = ni {
            head.push(dim(format!(" · {}", i.architecture)));
        }
        out.push(Line::from(head));
        if let Some(i) = ni {
            out.push(Line::from(vec![
                key("kubelet"),
                fg(i.kubelet_version.clone()),
            ]));
            out.push(Line::from(vec![
                key("runtime"),
                fg(i.container_runtime_version.clone()),
            ]));
            out.push(Line::from(vec![
                key("kernel"),
                fg(i.kernel_version.clone()),
            ]));
            out.push(Line::from(vec![key("os"), dim(i.os_image.clone())]));
        }
        let mut status = vec![key("status")];
        let s = fleet::node_status(n);
        status.push(Span::styled(
            s,
            if s == "Ready" {
                theme::fg(theme::OK)
            } else {
                theme::bold(theme::BAD)
            },
        ));
        if fleet::cordoned(n) {
            status.push(Span::styled("  CORDONED", theme::fg(theme::WARN)));
        }
        status.push(dim(format!(
            "  age {}",
            format::age(n.metadata.creation_timestamp.as_ref())
        )));
        out.push(Line::from(status));
        // Only unhealthy conditions: Ready != True, or a pressure/problem
        // condition that is True.
        for c in st.and_then(|s| s.conditions.as_ref()).into_iter().flatten() {
            let bad = if c.type_ == "Ready" {
                c.status != "True"
            } else {
                c.status == "True"
            };
            if bad {
                let why = c.reason.clone().or(c.message.clone()).unwrap_or_default();
                out.push(Line::from(vec![
                    Span::raw("         "),
                    Span::styled(
                        format!("✗ {}={} ", c.type_, c.status),
                        theme::bold(theme::BAD),
                    ),
                    Span::styled(why, theme::fg(theme::BAD)),
                ]));
            }
        }
        let taints = n.spec.as_ref().and_then(|s| s.taints.as_ref());
        let taint_text = match taints {
            Some(t) if !t.is_empty() => t
                .iter()
                .map(|t| match &t.value {
                    Some(v) => format!("{}={v}:{}", t.key, t.effect),
                    None => format!("{}:{}", t.key, t.effect),
                })
                .collect::<Vec<_>>()
                .join(", "),
            _ => "none".into(),
        };
        out.push(Line::from(vec![key("taints"), dim(taint_text)]));
        out.push(Line::default());

        // Requests against allocatable, with capacity alongside.
        let cap = st.and_then(|s| s.capacity.as_ref());
        let cap_of = |k: &str| cap.and_then(|m| m.get(k)).map_or(0.0, quantity::parse);
        let (cpu_alloc, mem_alloc) = gpu::node_allocatable(n);
        let ratio = |a: f64, b: f64| if b > 0.0 { a / b } else { 0.0 };
        let gauge = |label: &'static str, r: f64, color, text: String, cap: String| {
            let mut l = vec![key(label)];
            l.extend(bar(r, 10, color).spans);
            l.push(fg(format!(" {text}")));
            l.push(dim(format!("  {cap}")));
            Line::from(l)
        };
        out.push(gauge(
            "cpu",
            ratio(self.req.cpu_millis as f64, cpu_alloc as f64),
            theme::CPU,
            format!(
                "{}/{}",
                format::cpu(self.req.cpu_millis),
                format::cpu(cpu_alloc)
            ),
            format!("cap {}", format::cpu((cap_of("cpu") * 1000.0) as i64)),
        ));
        out.push(gauge(
            "memory",
            ratio(self.req.mem_bytes, mem_alloc),
            theme::CPU,
            format!(
                "{}/{}",
                format::bytes(self.req.mem_bytes),
                format::bytes(mem_alloc)
            ),
            format!("cap {}", format::bytes(cap_of("memory"))),
        ));
        if let Some((accel, total)) = gpu::node_accel(n) {
            let model = gpu::gpu_model(n).unwrap_or(accel.label()).to_string();
            out.push(gauge(
                "gpu",
                ratio(self.req.gpus as f64, total as f64),
                theme::GPU,
                format!("{}/{total}", self.req.gpus),
                model,
            ));
        }
        let max_pods = st
            .and_then(|s| s.allocatable.as_ref())
            .and_then(|m| m.get("pods"))
            .map_or(0.0, quantity::parse);
        out.push(Line::from(vec![
            key("pods"),
            fg(format!("{}", self.pod_count)),
            dim(format!("/{max_pods:.0}")),
        ]));
        out.push(self.kitty_line());
        out
    }

    fn kitty_line(&self) -> Line<'static> {
        let mut l = vec![Span::styled(format!("{:<9}", "kitty"), theme::header())];
        match &self.kitty {
            None => l.push(Span::styled("waiting for first scrape…", theme::dim())),
            Some(None) => {
                l.push(Span::styled("not on this node  ", theme::fg(theme::WARN)));
                l.push(Span::styled(kitty::INSTALL_HINT, theme::key()));
            }
            Some(Some(Err(e))) => {
                l.push(Span::styled(e.label().to_string(), theme::bold(theme::BAD)))
            }
            Some(Some(Ok(t))) => {
                l.push(Span::styled("● ", theme::fg(theme::OK)));
                l.push(Span::styled("cpu ", theme::dim()));
                l.push(match t.cpu_util {
                    Some(c) => Span::styled(format!("{:.0}%", c * 100.0), theme::fg(theme::FG)),
                    None => Span::styled("—", theme::faint()),
                });
                l.push(Span::styled("  mem avail ", theme::dim()));
                l.push(match t.mem_available {
                    Some(m) => Span::styled(format::bytes(m), theme::fg(theme::FG)),
                    None => Span::styled("—", theme::faint()),
                });
            }
        }
        Line::from(l)
    }

    fn panel(&self, title: String, focus: Focus) -> Block<'static> {
        let style = if self.focus == focus {
            theme::bold(theme::ACCENT)
        } else {
            theme::bold(theme::FG)
        };
        Block::bordered()
            .border_type(BorderType::Rounded)
            .border_style(theme::faint())
            .padding(Padding::horizontal(1))
            .title(Span::styled(format!(" {title} "), style))
    }

    /// CPU-only nodes get CPU history where the GPU table would be.
    fn render_cpu(&self, f: &mut Frame, area: Rect) {
        let block = self.panel("CPU".into(), Focus::Gpus);
        let lines = match self.tele() {
            Some(t) => {
                let w = area.width.saturating_sub(4) as usize;
                let mut util = vec![Span::styled("util  ", theme::header())];
                match t.cpu_util {
                    Some(c) => {
                        util.extend(bar(c, 16, theme::CPU).spans);
                        util.push(Span::styled(
                            format!(" {:>3.0}%", c * 100.0),
                            theme::fg(theme::FG),
                        ));
                    }
                    None => util.push(Span::styled("—", theme::faint())),
                }
                vec![
                    Line::from(util),
                    Line::styled(spark(&self.hist.cpu, w), theme::fg(theme::CPU)),
                ]
            }
            None => vec![self.kitty_line()],
        };
        f.render_widget(Paragraph::new(lines).block(block), area);
    }

    fn render_gpus(&self, f: &mut Frame, area: Rect) {
        if gpu::node_accel(&self.node).is_none() && self.n_gpus() == 0 {
            return self.render_cpu(f, area);
        }
        let count = match self.n_gpus() {
            0 => gpu::node_accel(&self.node).map_or(0, |(_, c)| c as usize),
            n => n,
        };
        let block = self.panel(format!("GPUs {count}"), Focus::Gpus);
        let msg = match &self.kitty {
            None => Some(("waiting for kitty…".into(), theme::dim())),
            Some(None) => Some((
                format!(
                    "no telemetry: kitty isn't running here · {}",
                    kitty::INSTALL_HINT
                ),
                theme::fg(theme::WARN),
            )),
            Some(Some(Err(e))) => Some((format!("⚠ kitty: {}", e.label()), theme::fg(theme::BAD))),
            Some(Some(Ok(t))) if t.gpus.is_empty() => {
                Some(("kitty reports no GPUs on this node".into(), theme::dim()))
            }
            _ => None,
        };
        let Some(t) = self.tele().filter(|_| msg.is_none()) else {
            let (m, s) = msg.unwrap_or_default();
            f.render_widget(Paragraph::new(format!(" {m}")).style(s).block(block), area);
            return;
        };
        let idle = kitty::idle_gpus(self.req.gpus, t).unwrap_or(0);
        const FIXED: u16 = 3 + 16 + 21 + 5 + 5;
        // Too narrow for full bars and the history (80-column terminals):
        // short bars, memory as a percentage, no history.
        let compact = area.width < 2 + FIXED + 5 + 8;
        let (sm_bar, sm_w, mem_w) = if compact { (3, 8, 8) } else { (10, 16, 21) };
        let spark_w = area.width.saturating_sub(4 + FIXED + 5).clamp(4, 60) as usize;
        let empty = fleet::Ring::default();
        let rows = t
            .gpus
            .iter()
            .skip(self.gpu_scroll)
            .take(rows_in(area))
            .map(|(id, g)| {
                let hist = self.hist.gpus.get(id).unwrap_or(&empty);
                let util = match g.sm_util {
                    Some(u) => {
                        let low = u < kitty::BUSY_UTIL;
                        let color = if low && idle > 0 {
                            theme::BAD
                        } else if low {
                            theme::DIM
                        } else {
                            theme::util(u)
                        };
                        let mut l = bar(u / 100.0, sm_bar, color);
                        l.spans.push(Span::styled(
                            format!(" {u:>3.0}%"),
                            if low && idle > 0 {
                                theme::bold(theme::BAD)
                            } else {
                                theme::fg(theme::FG)
                            },
                        ));
                        l
                    }
                    None => Line::styled("—", theme::faint()),
                };
                let mem = match (g.mem_ratio(), g.mem_used, g.mem_total) {
                    (Some(r), _, _) if compact => {
                        let mut l = bar(r, 3, theme::GPU);
                        l.spans
                            .push(Span::styled(format!(" {:>3.0}%", r * 100.0), theme::dim()));
                        l
                    }
                    (Some(r), Some(u), Some(tot)) => {
                        let mut l = bar(r, 6, theme::GPU);
                        l.spans.push(Span::styled(
                            format!(" {}/{}", format::bytes(u), format::bytes(tot)),
                            theme::dim(),
                        ));
                        l
                    }
                    _ => Line::styled("—", theme::faint()),
                };
                let temp = match g.temp_c {
                    Some(c) => Span::styled(format!("{c:.0}°C"), theme::fg(theme::temp(c))),
                    None => Span::styled("—", theme::faint()),
                };
                let power = match g.power_w {
                    Some(w) => Span::styled(format!("{w:.0}W"), theme::dim()),
                    None => Span::styled("—", theme::faint()),
                };
                let spark_style = match g.sm_util {
                    Some(u) if u < kitty::BUSY_UTIL && idle > 0 => theme::fg(theme::BAD),
                    _ => theme::dim(),
                };
                let mut cells = vec![
                    Cell::from(Span::styled(id.to_string(), theme::fg(theme::GPU))),
                    Cell::from(util),
                    Cell::from(Span::styled(spark(hist, spark_w), spark_style)),
                    Cell::from(mem),
                    Cell::from(temp),
                    Cell::from(power),
                ];
                if compact {
                    cells.remove(2);
                }
                TRow::new(cells)
            });
        let mut heads = vec!["GPU", "SM UTIL", "HISTORY", "MEMORY", "TEMP", "POWER"];
        let mut widths = vec![
            Length(3),
            Length(sm_w),
            Fill(1),
            Length(mem_w),
            Length(4),
            Length(5),
        ];
        if compact {
            heads[1] = "SM";
            heads[3] = "MEM";
            heads.remove(2);
            widths.remove(2);
        }
        let header = TRow::new(
            heads
                .into_iter()
                .map(|h| Cell::from(Span::styled(h, theme::header()))),
        );
        let table = TTable::new(rows, widths)
            .header(header)
            .block(block)
            .column_spacing(1);
        f.render_widget(table, area);
    }

    fn render_ranks(&self, f: &mut Frame, area: Rect) {
        let Some(t) = self.tele() else { return };
        let local = kitty::job_medians(t.ranks.iter());
        let block = self.panel(format!("ranks {}", t.ranks.len()), Focus::Ranks);
        // OUT SEGS, TX QUEUE, PID, RETRANS go first when narrow.
        let show = fit(
            RANK_COLUMNS,
            vec![true; RANK_COLUMNS.len()],
            &[7, 8, 3, 6],
            area.width,
        );
        let rows = t
            .ranks
            .iter()
            .skip(self.rank_scroll)
            .take(rows_in(area))
            .map(|r| {
                let med = self.medians.get(&r.job).or(local.get(&r.job)).copied();
                let slow =
                    matches!((r.rtt_us, med), (Some(x), Some(m)) if kitty::is_straggler(x, m));
                let num = |v: Option<f64>| match v {
                    Some(v) => Span::styled(format!("{v:.0}"), theme::dim()),
                    None => Span::styled("—", theme::faint()),
                };
                let rtt = match r.rtt_us {
                    Some(x) => Span::styled(
                        kitty::fmt_us(x),
                        if slow {
                            theme::bold(theme::BAD)
                        } else {
                            theme::fg(theme::FG)
                        },
                    ),
                    None => Span::styled("—", theme::faint()),
                };
                let vs = match (r.rtt_us, med) {
                    (Some(x), Some(m)) if m > 0.0 => Span::styled(
                        format!("{:.1}× of {}", x / m, kitty::fmt_us(m)),
                        if slow {
                            theme::fg(theme::BAD)
                        } else {
                            theme::dim()
                        },
                    ),
                    _ => Span::styled("—", theme::faint()),
                };
                let opt = |v: Option<u32>| v.map_or("—".to_string(), |v| v.to_string());
                let cells = vec![
                    Cell::from(Span::styled(
                        if slow { "⚠" } else { " " },
                        theme::bold(theme::BAD),
                    )),
                    Cell::from(Span::styled(
                        if r.job.is_empty() {
                            "—".into()
                        } else {
                            r.job.clone()
                        },
                        theme::fg(theme::FG),
                    )),
                    Cell::from(Span::styled(opt(r.rank), theme::fg(theme::FG))),
                    Cell::from(Span::styled(opt(r.pid), theme::dim())),
                    Cell::from(rtt),
                    Cell::from(vs),
                    Cell::from(num(r.retransmits)),
                    Cell::from(num(r.out_segs)),
                    Cell::from(match r.tx_queue {
                        Some(q) => Span::styled(format::bytes(q), theme::dim()),
                        None => Span::styled("—", theme::faint()),
                    }),
                ];
                TRow::new(
                    cells
                        .into_iter()
                        .zip(&show)
                        .filter(|(_, s)| **s)
                        .map(|(c, _)| c),
                )
            });
        let header = TRow::new(
            RANK_COLUMNS
                .iter()
                .zip(&show)
                .filter(|(_, s)| **s)
                .map(|(c, _)| Cell::from(Span::styled(c.name, theme::header()))),
        );
        let widths: Vec<_> = RANK_COLUMNS
            .iter()
            .zip(&show)
            .filter(|(_, s)| **s)
            .map(|(c, _)| c.width)
            .collect();
        let table = TTable::new(rows, widths)
            .header(header)
            .block(block)
            .column_spacing(2);
        f.render_widget(table, area);
    }

    fn cycle_focus(&mut self) {
        self.focus = match self.focus {
            Focus::Pods => Focus::Gpus,
            Focus::Gpus if self.n_ranks() > 0 => Focus::Ranks,
            _ => Focus::Pods,
        };
    }

    fn scroll(&mut self, delta: isize) -> bool {
        let a = self.layout(self.area);
        let (ng, nr) = (self.n_gpus(), self.n_ranks());
        let (pos, n, h) = match self.focus {
            Focus::Gpus => (&mut self.gpu_scroll, ng, rows_in(a.gpus)),
            Focus::Ranks => (&mut self.rank_scroll, nr, rows_in(a.ranks)),
            Focus::Pods => return false,
        };
        *pos = pos.saturating_add_signed(delta).min(n.saturating_sub(h));
        true
    }

    fn pod_key(&mut self, key: KeyEvent, ctx: &Ctx) -> Option<Action> {
        if self.pods.editing() {
            self.pods.on_key(key);
            return Some(Action::None);
        }
        let row = self.pods.selected()?;
        if let Some(a) = self.kind.on_key(row, key, ctx) {
            return Some(a);
        }
        let pod = self.kind.object(row);
        if key.modifiers.contains(KeyModifiers::CONTROL) {
            return None;
        }
        Some(match key.code {
            KeyCode::Char('d') => {
                Action::Push(Box::new(DescribeView::new("Pod".into(), to_value(&**pod))))
            }
            KeyCode::Char('y') => Action::Push(Box::new(YamlView::new(
                display_name(&**pod),
                to_value(&**pod),
            ))),
            KeyCode::Char('e') => Action::Suspend(kubectl_edit(ctx, &**pod)),
            _ => return None,
        })
    }
}

const RANK_COLUMNS: &[Column] = &[
    col("", Length(1)),
    col("JOB", Max(28)),
    col("RANK", Length(5)),
    col("PID", Length(7)),
    col("RTT", Length(7)),
    col("VS MEDIAN", Length(16)),
    col("RETRANS", Length(8)),
    col("OUT SEGS", Length(10)),
    col("TX QUEUE", Length(8)),
];

/// Data rows that fit in a bordered table with a header.
fn rows_in(area: Rect) -> usize {
    area.height.saturating_sub(3) as usize
}

impl View for NodeView {
    fn title(&self) -> String {
        format!("node {}", self.name)
    }

    fn hints(&self) -> Vec<Hint> {
        let mut h = vec![("⇥", "focus")];
        if self.focus == Focus::Pods {
            h.extend([
                ("⏎", "containers"),
                ("l", "logs"),
                ("s", "shell"),
                ("d", "describe pod"),
                ("y", "yaml"),
                ("e", "edit"),
                ("/", "filter"),
            ]);
        } else {
            h.extend([("j/k", "scroll"), ("d", "describe node"), ("y", "yaml")]);
        }
        h.push(("c", "cordon"));
        h
    }

    fn start(&mut self, ctx: &Ctx, tx: ViewTx) {
        self.tasks = Tasks::default();
        self.pods.loading = true;
        self.nodes = Some(reflect(
            Api::all(ctx.client.clone()),
            watcher::Config::default().fields(&format!("metadata.name={}", self.name)),
            tx.clone(),
            &mut self.tasks,
        ));
        self.pods_store = Some(reflect(
            self.kind.api(&ctx.client, None),
            self.kind.watch_config(),
            tx.clone(),
            &mut self.tasks,
        ));
        kitty::spawn(
            ctx.client.clone(),
            Some(self.name.clone()),
            tx,
            &mut self.tasks,
        );
    }

    fn on_msg(&mut self, payload: Payload) {
        let payload = match payload.downcast::<WatchMsg>() {
            Ok(m) => {
                match *m {
                    WatchMsg::Changed => self.rebuild(),
                    WatchMsg::Error(e) => self.pods.error = Some(e),
                }
                return;
            }
            Err(p) => p,
        };
        if let Ok(m) = payload.downcast::<KittyMsg>() {
            let KittyMsg(mut round) = *m;
            let r = round.remove(&self.name);
            if let Some(Ok(t)) = &r {
                self.hist.record(t);
            }
            self.kitty = Some(r);
            self.info = self.info_lines();
            self.relayout();
        }
    }

    fn on_key(&mut self, key: KeyEvent, ctx: &Ctx) -> Action {
        if key.code == KeyCode::Tab && !self.pods.editing() {
            self.cycle_focus();
            return Action::None;
        }
        if self.focus == Focus::Pods {
            if let Some(a) = self.pod_key(key, ctx) {
                return a;
            }
            if key.code == KeyCode::Char('c') {
                return fleet::cordon(&self.node);
            }
            return if self.pods.on_key(key) {
                Action::None
            } else {
                Action::Unhandled
            };
        }
        let moved = match key.code {
            KeyCode::Down | KeyCode::Char('j') => self.scroll(1),
            KeyCode::Up | KeyCode::Char('k') => self.scroll(-1),
            KeyCode::Home | KeyCode::Char('g') => self.scroll(isize::MIN / 2),
            KeyCode::End | KeyCode::Char('G') => self.scroll(isize::MAX / 2),
            _ => false,
        };
        if moved {
            return Action::None;
        }
        fleet::node_key(&self.node, key, ctx).unwrap_or(Action::Unhandled)
    }

    fn set_area(&mut self, area: Rect) {
        self.area = area;
        self.relayout();
    }

    fn render(&self, f: &mut Frame, area: Rect, _ctx: &Ctx) {
        let a = self.layout(area);
        let info = Paragraph::new(self.info.clone()).block(
            Block::bordered()
                .border_type(BorderType::Rounded)
                .border_style(theme::faint())
                .padding(Padding::horizontal(1))
                .title(Span::styled(
                    format!(" {} ", self.name),
                    theme::bold(theme::FG),
                )),
        );
        f.render_widget(info, a.info);
        self.render_gpus(f, a.gpus);
        if a.ranks.height > 0 {
            self.render_ranks(f, a.ranks);
        }
        let style = if self.focus == Focus::Pods {
            theme::bold(theme::ACCENT)
        } else {
            theme::bold(theme::FG)
        };
        let title = Line::from(Span::styled(" pods ", style));
        // Every pod here is on this node, so NODE is noise; IP goes when
        // NAME would otherwise be squeezed.
        let wide = a.pods.width >= 140;
        self.pods.render_cols(f, a.pods, title, |_, c| {
            c.name != "NODE" && (wide || c.name != "IP")
        });
    }

    fn captures_input(&self) -> bool {
        self.pods.editing()
    }

    fn namespaced(&self) -> bool {
        false
    }
}
