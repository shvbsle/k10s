//! Pods and the containers inside one pod.

use std::sync::Arc;

use crossterm::event::{KeyCode, KeyEvent};
use k8s_openapi::api::core::v1::{ContainerStatus, Pod};
use k8s_openapi::apimachinery::pkg::apis::meta::v1::Time;
use kube::ResourceExt;
use kube::api::Api;
use kube::runtime::watcher;
use ratatui::layout::Constraint::{Fill, Length, Max};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

use crate::k8s::pod::{self, Health};
use crate::k8s::{format, gpu, watch};
use crate::theme;
use crate::view::{Action, Ctx, Hint};
use crate::views::logs::LogsView;
use crate::views::resource::{Kind, ResourceView, kubectl};
use crate::widgets::table::{Column, Row, SortKey, col, ns_col};

/// Which pods to show.
#[derive(Default, Clone)]
pub struct PodsKind {
    /// Pin to this namespace regardless of the app's namespace (drill-down
    /// from a workload must not pick up same-labelled pods elsewhere).
    pub namespace: Option<String>,
    /// Only pods scheduled on this node (`spec.nodeName`).
    pub node: Option<String>,
    /// Only pods matching this label selector (e.g. from a deployment).
    pub labels: Option<String>,
    /// Breadcrumb suffix, e.g. the deployment name.
    pub scope: Option<String>,
}

impl PodsKind {
    pub fn view(self) -> ResourceView<Self> {
        ResourceView::new(self)
    }
}

pub struct PodRow {
    obj: Arc<Pod>,
    uid: String,
    name: String,
    namespace: String,
    ready: (usize, usize),
    status: String,
    health: Health,
    restarts: i32,
    req: gpu::Requests,
    node: String,
    ip: String,
    created: Option<Time>,
}

impl PodRow {
    pub fn new(obj: Arc<Pod>) -> Self {
        Self {
            uid: obj.uid().unwrap_or_default(),
            name: obj.name_any(),
            namespace: obj.namespace().unwrap_or_default(),
            ready: pod::ready(&obj),
            status: pod::status(&obj),
            health: pod::health(&pod::status(&obj)),
            restarts: pod::restarts(&obj),
            req: gpu::pod_requests(&obj),
            node: obj
                .spec
                .as_ref()
                .and_then(|s| s.node_name.clone())
                .unwrap_or_default(),
            ip: obj
                .status
                .as_ref()
                .and_then(|s| s.pod_ip.clone())
                .unwrap_or_default(),
            created: obj.metadata.creation_timestamp.clone(),
            obj,
        }
    }
}

const POD_COLUMNS: &[Column] = &[
    ns_col(),
    col("NAME", Fill(2)),
    col("READY", Length(5)),
    col("STATUS", Length(17)),
    col("RESTARTS", Length(8)),
    col("GPU", Length(3)),
    col("CPU", Length(5)),
    col("MEM", Length(6)),
    col("IP", Length(15)),
    col("NODE", Fill(1)),
    col("AGE", Length(6)),
];

pub fn status_style(h: Health) -> Style {
    match h {
        Health::Ok => theme::fg(theme::OK),
        Health::Pending => theme::fg(theme::WARN),
        Health::Bad => theme::bold(theme::BAD),
    }
}

impl Row for PodRow {
    fn columns() -> &'static [Column] {
        POD_COLUMNS
    }

    fn id(&self) -> &str {
        &self.uid
    }

    fn drop_order() -> &'static [usize] {
        // IP, MEM, CPU, RESTARTS, NODE, NAMESPACE
        &[8, 7, 6, 4, 9, 0]
    }

    fn cell(&self, col: usize) -> Line<'_> {
        match col {
            0 => Line::styled(&*self.namespace, theme::dim()),
            1 => Line::raw(&*self.name),
            2 => {
                let (r, t) = self.ready;
                Line::styled(format!("{r}/{t}"), theme::health(r == t && t > 0, r > 0))
            }
            3 => Line::styled(&*self.status, status_style(self.health)),
            4 => match self.restarts {
                0 => Line::styled("0", theme::faint()),
                n => Line::styled(
                    n.to_string(),
                    theme::fg(if n > 5 { theme::BAD } else { theme::WARN }),
                ),
            },
            5 => match self.req.gpus {
                0 => Line::styled("·", theme::faint()),
                n => Line::styled(n.to_string(), theme::bold(theme::GPU)),
            },
            6 if self.req.cpu_millis == 0 => Line::styled("·", theme::faint()),
            6 => Line::styled(format::cpu(self.req.cpu_millis), theme::dim()),
            7 if self.req.mem_bytes == 0.0 => Line::styled("·", theme::faint()),
            7 => Line::styled(format::bytes(self.req.mem_bytes), theme::dim()),
            8 => Line::styled(&*self.ip, theme::dim()),
            9 => Line::styled(&*self.node, theme::dim()),
            10 => Line::styled(format::age(self.created.as_ref()), theme::dim()),
            _ => Line::default(),
        }
    }

    fn sort_key(&self, col: usize) -> SortKey<'_> {
        match col {
            0 => SortKey::Str(&self.namespace),
            1 => SortKey::Str(&self.name),
            2 => SortKey::Num(self.ready.0 as f64),
            3 => SortKey::Str(&self.status),
            4 => SortKey::Num(self.restarts as f64),
            5 => SortKey::Num(self.req.gpus as f64),
            6 => SortKey::Num(self.req.cpu_millis as f64),
            7 => SortKey::Num(self.req.mem_bytes),
            8 => SortKey::Str(&self.ip),
            9 => SortKey::Str(&self.node),
            _ => SortKey::Num(format::age_secs(self.created.as_ref()) as f64),
        }
    }

    fn style(&self) -> Style {
        if self.status == "Terminating" || self.status == "Completed" {
            Style::new().add_modifier(Modifier::DIM)
        } else {
            Style::default()
        }
    }
}

/// `kubectl exec -it` with bash if the image has it, sh otherwise.
pub fn shell(ctx: &Ctx, ns: &str, pod: &str, container: &str) -> Action {
    let mut c = kubectl(ctx);
    c.args(["exec", "-it", "-n", ns, pod, "-c", container, "--"]);
    c.args([
        "sh",
        "-c",
        "command -v bash >/dev/null && exec bash || exec sh",
    ]);
    Action::Suspend(c)
}

impl Kind for PodsKind {
    type K = Pod;
    type Row = PodRow;

    fn title(&self) -> String {
        match (&self.scope, &self.node) {
            (Some(s), _) => format!("pods@{s}"),
            (None, Some(n)) => format!("pods@{n}"),
            _ => "pods".into(),
        }
    }

    fn api(&self, client: &kube::Client, ns: Option<&str>) -> Api<Pod> {
        watch::api(client, self.namespace.as_deref().or(ns))
    }

    fn pinned(&self) -> Option<&str> {
        self.namespace.as_deref()
    }

    fn watch_config(&self) -> watcher::Config {
        let mut c = watcher::Config::default();
        if let Some(n) = &self.node {
            c = c.fields(&format!("spec.nodeName={n}"));
        }
        if let Some(l) = &self.labels {
            c = c.labels(l);
        }
        c
    }

    fn rows(&self, objs: Vec<Arc<Pod>>) -> Vec<PodRow> {
        objs.into_iter().map(PodRow::new).collect()
    }

    fn object<'a>(&self, row: &'a PodRow) -> &'a Arc<Pod> {
        &row.obj
    }

    fn hints(&self) -> Vec<Hint> {
        vec![("⏎", "containers"), ("l", "logs"), ("s", "shell")]
    }

    fn on_key(&self, row: &PodRow, key: KeyEvent, ctx: &Ctx) -> Option<Action> {
        let containers = pod::containers(&row.obj);
        match key.code {
            KeyCode::Enter => Some(Action::Push(Box::new(ContainersKind::view(&row.obj)))),
            KeyCode::Char('l') => Some(Action::Push(Box::new(LogsView::new(
                row.namespace.clone(),
                row.name.clone(),
                containers.first().cloned(),
                containers,
            )))),
            KeyCode::Char('s') => Some(shell(ctx, &row.namespace, &row.name, containers.first()?)),
            _ => None,
        }
    }
}

/// The containers of one pod, watched live through the pod itself.
pub struct ContainersKind {
    namespace: String,
    pod: String,
}

impl ContainersKind {
    pub fn view(pod: &Pod) -> ResourceView<Self> {
        ResourceView::new(Self {
            namespace: pod.namespace().unwrap_or_default(),
            pod: pod.name_any(),
        })
    }
}

pub struct ContainerRow {
    pod: Arc<Pod>,
    id: String,
    name: String,
    role: &'static str,
    image: String,
    state: String,
    health: Health,
    ready: bool,
    restarts: i32,
    gpus: u32,
}

const CONTAINER_COLUMNS: &[Column] = &[
    col("NAME", Max(28)),
    col("ROLE", Length(7)),
    col("IMAGE", Fill(1)),
    col("STATE", Length(18)),
    col("READY", Length(5)),
    col("RESTARTS", Length(8)),
    col("GPU", Length(3)),
];

fn container_state(cs: Option<&ContainerStatus>) -> (String, Health) {
    let Some(state) = cs.and_then(|c| c.state.as_ref()) else {
        return ("Waiting".into(), Health::Pending);
    };
    if state.running.is_some() {
        ("Running".into(), Health::Ok)
    } else if let Some(t) = &state.terminated {
        let r = t
            .reason
            .clone()
            .unwrap_or_else(|| format!("ExitCode:{}", t.exit_code));
        let h = if t.exit_code == 0 {
            Health::Ok
        } else {
            Health::Bad
        };
        (r, h)
    } else if let Some(w) = &state.waiting {
        let r = w.reason.clone().unwrap_or_else(|| "Waiting".into());
        let h = if r == "ContainerCreating" || r == "PodInitializing" {
            Health::Pending
        } else {
            Health::Bad
        };
        (r, h)
    } else {
        ("Unknown".into(), Health::Pending)
    }
}

impl Row for ContainerRow {
    fn columns() -> &'static [Column] {
        CONTAINER_COLUMNS
    }

    fn id(&self) -> &str {
        &self.id
    }

    fn cell(&self, col: usize) -> Line<'_> {
        match col {
            0 => Line::raw(&*self.name),
            1 => Line::styled(self.role, theme::dim()),
            2 => Line::styled(&*self.image, theme::dim()),
            3 => Line::styled(&*self.state, status_style(self.health)),
            4 => Line::styled(
                if self.ready { "✓" } else { "✗" },
                theme::health(self.ready, false),
            ),
            5 => Line::styled(self.restarts.to_string(), theme::dim()),
            6 => match self.gpus {
                0 => Line::styled("·", theme::faint()),
                n => Line::from(Span::styled(n.to_string(), theme::bold(theme::GPU))),
            },
            _ => Line::default(),
        }
    }

    fn sort_key(&self, col: usize) -> SortKey<'_> {
        match col {
            // Keep spec order by default: init, then sidecars/main.
            0 => SortKey::Str(&self.id),
            1 => SortKey::Str(self.role),
            2 => SortKey::Str(&self.image),
            3 => SortKey::Str(&self.state),
            5 => SortKey::Num(self.restarts as f64),
            6 => SortKey::Num(self.gpus as f64),
            _ => SortKey::Num(self.ready as u8 as f64),
        }
    }
}

impl Kind for ContainersKind {
    type K = Pod;
    type Row = ContainerRow;

    fn title(&self) -> String {
        self.pod.clone()
    }

    fn api(&self, client: &kube::Client, _ns: Option<&str>) -> Api<Pod> {
        Api::namespaced(client.clone(), &self.namespace)
    }

    fn pinned(&self) -> Option<&str> {
        Some(&self.namespace)
    }

    fn watch_config(&self) -> watcher::Config {
        watcher::Config::default().fields(&format!("metadata.name={}", self.pod))
    }

    fn rows(&self, objs: Vec<Arc<Pod>>) -> Vec<ContainerRow> {
        let mut out = Vec::new();
        for p in objs {
            let Some(spec) = p.spec.as_ref() else {
                continue;
            };
            let st = p.status.as_ref();
            let find = |list: Option<&Vec<ContainerStatus>>, name: &str| {
                list.and_then(|l| l.iter().find(|c| c.name == name))
                    .cloned()
            };
            let inits = spec.init_containers.iter().flatten().map(|c| {
                let sidecar = c.restart_policy.as_deref() == Some("Always");
                (
                    c,
                    if sidecar { "sidecar" } else { "init" },
                    find(st.and_then(|s| s.init_container_statuses.as_ref()), &c.name),
                )
            });
            let mains = spec.containers.iter().map(|c| {
                (
                    c,
                    "main",
                    find(st.and_then(|s| s.container_statuses.as_ref()), &c.name),
                )
            });
            for (i, (c, role, cs)) in inits.chain(mains).enumerate() {
                let (state, health) = container_state(cs.as_ref());
                let gpus = gpu::container_requests(c).gpus;
                out.push(ContainerRow {
                    pod: p.clone(),
                    id: format!("{i:03}"),
                    name: c.name.clone(),
                    role,
                    image: c.image.clone().unwrap_or_default(),
                    state,
                    health,
                    ready: cs.as_ref().is_some_and(|c| c.ready),
                    restarts: cs.as_ref().map_or(0, |c| c.restart_count),
                    gpus,
                });
            }
        }
        out
    }

    fn object<'a>(&self, row: &'a ContainerRow) -> &'a Arc<Pod> {
        &row.pod
    }

    fn hints(&self) -> Vec<Hint> {
        vec![("⏎/l", "logs"), ("s", "shell")]
    }

    fn on_key(&self, row: &ContainerRow, key: KeyEvent, ctx: &Ctx) -> Option<Action> {
        match key.code {
            KeyCode::Enter | KeyCode::Char('l') => Some(Action::Push(Box::new(LogsView::new(
                self.namespace.clone(),
                self.pod.clone(),
                Some(row.name.clone()),
                pod::containers(&row.pod),
            )))),
            KeyCode::Char('s') => Some(shell(ctx, &self.namespace, &self.pod, &row.name)),
            _ => None,
        }
    }
}
