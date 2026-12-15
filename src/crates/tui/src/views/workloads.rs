//! Controllers that own pods: deployments, statefulsets, daemonsets,
//! replicasets, jobs and cronjobs. Plus the helpers other resource views
//! share (selectors, cells, confirmed patches, logs over many pods).

use std::collections::BTreeMap;
use std::fmt::Debug;
use std::marker::PhantomData;
use std::sync::Arc;

use crossterm::event::{KeyCode, KeyEvent};
use k8s_openapi::NamespaceResourceScope;
use k8s_openapi::api::apps::v1::{DaemonSet, Deployment, ReplicaSet, StatefulSet};
use k8s_openapi::api::batch::v1::{CronJob, Job};
use k8s_openapi::api::core::v1::{Pod, PodTemplateSpec};
use k8s_openapi::apimachinery::pkg::apis::meta::v1::{LabelSelector, Time};
use kube::api::{Api, ListParams, Patch, PatchParams};
use kube::{Resource, ResourceExt};
use ratatui::Frame;
use ratatui::layout::Constraint::{Fill, Length};
use ratatui::layout::Rect;
use ratatui::text::Line;
use ratatui::widgets::Paragraph;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::json;

use crate::k8s::{format, gpu, pod, watch};
use crate::theme;
use crate::view::{Action, Confirm, Ctx, Hint, Level, Msg, Payload, Tasks, View, ViewTx};
use crate::views::logs::{LogTarget, LogsView};
use crate::views::pods::PodsKind;
use crate::views::resource::{Kind, ResourceView};
use crate::widgets::table::{Column, Row, SortKey, col, ns_col};

// ------------------------------------------------------------- helpers

pub const NONE: &str = "—";

/// `a=b,c in (d,e),!f` from a label selector, kubectl syntax. `None` when it
/// selects nothing in particular (empty), so callers never list every pod.
pub fn selector(sel: Option<&LabelSelector>) -> Option<String> {
    let sel = sel?;
    let mut parts: Vec<String> = sel
        .match_labels
        .iter()
        .flatten()
        .map(|(k, v)| format!("{k}={v}"))
        .collect();
    for e in sel.match_expressions.iter().flatten() {
        let vals = e.values.as_deref().unwrap_or_default().join(",");
        parts.push(match e.operator.as_str() {
            "In" => format!("{} in ({vals})", e.key),
            "NotIn" => format!("{} notin ({vals})", e.key),
            "Exists" => e.key.clone(),
            _ => format!("!{}", e.key),
        });
    }
    (!parts.is_empty()).then(|| parts.join(","))
}

/// `a=b,c=d` from a plain label map (service selectors).
pub fn labels(map: Option<&BTreeMap<String, String>>) -> Option<String> {
    let s = map?
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join(",");
    (!s.is_empty()).then_some(s)
}

/// GPUs one pod of this template reserves.
pub fn template_gpus(t: Option<&PodTemplateSpec>) -> u32 {
    let pod = Pod {
        spec: t.and_then(|t| t.spec.clone()),
        ..Default::default()
    };
    gpu::pod_requests(&pod).gpus
}

pub fn uid<K: Resource>(obj: &K) -> String {
    obj.meta()
        .uid
        .clone()
        .or_else(|| obj.meta().name.clone())
        .unwrap_or_default()
}

pub fn gpu_cell(n: u32) -> Line<'static> {
    match n {
        0 => Line::styled("·", theme::faint()),
        n => Line::styled(n.to_string(), theme::bold(theme::GPU)),
    }
}

/// A count, yellow when it is short of `want`.
pub fn count_cell(n: Option<i32>, want: Option<i32>) -> Line<'static> {
    match n {
        None => Line::styled(NONE, theme::faint()),
        Some(n) if want.is_some_and(|w| n < w) => {
            Line::styled(n.to_string(), theme::fg(theme::WARN))
        }
        Some(n) => Line::styled(n.to_string(), theme::dim()),
    }
}

pub fn text_cell(s: &str) -> Line<'_> {
    if s.is_empty() {
        Line::styled(NONE, theme::faint())
    } else {
        Line::styled(s, theme::dim())
    }
}

pub fn age_cell(t: Option<&Time>) -> Line<'static> {
    Line::styled(format::age(t), theme::dim())
}

pub fn age_key(t: Option<&Time>) -> SortKey<'static> {
    SortKey::Num(format::age_secs(t) as f64)
}

pub fn num_key(n: Option<i32>) -> SortKey<'static> {
    SortKey::Num(n.unwrap_or(-1) as f64)
}

/// Push the pods matched by `labels`, or toast why not.
pub fn open_pods(namespace: &str, labels: Option<String>, scope: String, ctx: &Ctx) -> Action {
    match labels {
        Some(l) => Action::Push(Box::new(
            PodsKind {
                namespace: Some(namespace.to_string()),
                labels: Some(l),
                scope: Some(scope),
                ..Default::default()
            }
            .view(),
        )),
        None => {
            ctx.toast(Level::Warn, format!("{scope} has no pod selector"));
            Action::None
        }
    }
}

/// Logs of every pod matching `labels` in `ns`.
pub fn open_logs(ns: String, labels: Option<String>, title: String, ctx: &Ctx) -> Action {
    match labels {
        Some(l) => Action::Push(Box::new(PodLogsView::new(ns, l, title))),
        None => {
            ctx.toast(Level::Warn, format!("{title} has no pod selector"));
            Action::None
        }
    }
}

/// A merge patch behind a yes/no prompt; the result is toasted.
pub fn confirm_patch<K>(
    api: Api<K>,
    name: String,
    prompt: String,
    done: String,
    patch: serde_json::Value,
) -> Action
where
    K: Resource + Clone + DeserializeOwned + Debug + Send + Sync + 'static,
{
    Action::Confirm(Confirm {
        prompt,
        on_yes: Box::new(move |ctx: &Ctx| {
            let tx = ctx.tx.clone();
            tokio::spawn(async move {
                let r = api
                    .patch(&name, &PatchParams::default(), &Patch::Merge(&patch))
                    .await;
                let (level, text) = match r {
                    Ok(_) => (Level::Info, done),
                    Err(e) => (Level::Error, format!("{name}: {e}")),
                };
                let _ = tx.send(Msg::Toast(level, text));
            });
        }),
    })
}

// ------------------------------------------------ logs over many pods

/// Resolves a label selector to pods once, then becomes a
/// [`LogsView::multi`] over them.
pub struct PodLogsView {
    ns: String,
    labels: String,
    title: String,
    inner: Option<LogsView>,
    error: Option<String>,
    ctx: Option<(Ctx, ViewTx)>,
    area: Rect,
    tasks: Tasks,
}

struct Targets(Result<Vec<LogTarget>, String>);

impl PodLogsView {
    pub fn new(ns: String, labels: String, title: String) -> Self {
        Self {
            ns,
            labels,
            title,
            inner: None,
            error: None,
            ctx: None,
            area: Rect::default(),
            tasks: Tasks::default(),
        }
    }
}

impl View for PodLogsView {
    fn title(&self) -> String {
        match &self.inner {
            Some(v) => v.title(),
            None => format!("logs {}", self.title),
        }
    }

    fn hints(&self) -> Vec<Hint> {
        self.inner.as_ref().map(View::hints).unwrap_or_default()
    }

    fn start(&mut self, ctx: &Ctx, tx: ViewTx) {
        if let Some(v) = &mut self.inner {
            return v.start(ctx, tx);
        }
        let ctx2 = Ctx {
            client: ctx.client.clone(),
            namespace: ctx.namespace.clone(),
            context: ctx.context.clone(),
            tx: ctx.tx.clone(),
        };
        self.ctx = Some((ctx2, tx.clone()));
        let api: Api<Pod> = Api::namespaced(ctx.client.clone(), &self.ns);
        let lp = ListParams::default().labels(&self.labels);
        self.tasks.spawn(async move {
            let r = api.list(&lp).await.map_err(|e| e.to_string()).map(|l| {
                let mut items = l.items;
                // Training ranks read better as rank-N than as pod hashes.
                let rank = |p: &Pod| -> Option<u32> {
                    p.labels()
                        .get("batch.kubernetes.io/job-completion-index")?
                        .parse()
                        .ok()
                };
                items.sort_by_key(|p| (rank(p), p.name_any()));
                items
                    .iter()
                    .map(|p| LogTarget {
                        namespace: p.namespace().unwrap_or_default(),
                        pod: p.name_any(),
                        // The API refuses multi-container pods without
                        // one; take the default like kubectl does.
                        container: pod::containers(p).into_iter().next(),
                        tag: rank(p).map(|r| format!("rank-{r}")),
                    })
                    .collect()
            });
            tx.send(Targets(r));
        });
    }

    fn on_msg(&mut self, payload: Payload) {
        let payload = match payload.downcast::<Targets>() {
            Ok(t) => t,
            Err(p) => {
                if let Some(v) = &mut self.inner {
                    v.on_msg(p);
                }
                return;
            }
        };
        match payload.0 {
            Ok(t) if t.is_empty() => self.error = Some(format!("no pods match {}", self.labels)),
            Ok(t) => {
                let mut v = LogsView::multi(self.title.clone(), t);
                if let Some((ctx, tx)) = self.ctx.take() {
                    v.start(&ctx, tx);
                }
                v.set_area(self.area);
                self.inner = Some(v);
            }
            Err(e) => self.error = Some(e),
        }
    }

    fn on_key(&mut self, key: KeyEvent, ctx: &Ctx) -> Action {
        match &mut self.inner {
            Some(v) => v.on_key(key, ctx),
            None => Action::Unhandled,
        }
    }

    fn set_area(&mut self, area: Rect) {
        self.area = area;
        if let Some(v) = &mut self.inner {
            v.set_area(area);
        }
    }

    fn render(&self, f: &mut Frame, area: Rect, ctx: &Ctx) {
        match (&self.inner, &self.error) {
            (Some(v), _) => v.render(f, area, ctx),
            (None, Some(e)) => f.render_widget(
                Paragraph::new(e.as_str()).style(theme::fg(theme::BAD)),
                area,
            ),
            (None, None) => {
                f.render_widget(Paragraph::new("finding pods…").style(theme::dim()), area)
            }
        }
    }

    fn captures_input(&self) -> bool {
        self.inner.as_ref().is_some_and(View::captures_input)
    }

    fn namespaced(&self) -> bool {
        false
    }
}

// ------------------------------------------------ pod controllers

/// What a workload column shows. Each kind lists its columns as data, so
/// one row type serves all four controllers.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Field {
    Ns,
    Name,
    /// `ready/desired`
    ReadyOf,
    Desired,
    Current,
    Ready,
    UpToDate,
    Available,
    Gpu,
    Age,
}

#[derive(Default, Clone, Copy, PartialEq, Eq, Debug)]
pub struct Counts {
    pub desired: Option<i32>,
    pub current: Option<i32>,
    pub ready: Option<i32>,
    pub up_to_date: Option<i32>,
    pub available: Option<i32>,
}

pub trait Workload:
    Resource<DynamicType = (), Scope = NamespaceResourceScope>
    + Clone
    + DeserializeOwned
    + Serialize
    + Debug
    + Send
    + Sync
    + 'static
{
    const TITLE: &'static str;
    const COLUMNS: &'static [Column];
    const FIELDS: &'static [Field];
    /// Columns to hide first on narrow terminals (see `Row::drop_order`).
    const DROP: &'static [usize] = &[];
    /// `+`/`-` patch spec.replicas.
    const SCALABLE: bool;
    /// `r` patches the template's restartedAt annotation.
    const RESTARTABLE: bool;
    fn template(&self) -> Option<&PodTemplateSpec>;
    fn selector(&self) -> Option<&LabelSelector>;
    fn counts(&self) -> Counts;
}

pub struct WorkloadRow<W> {
    obj: Arc<W>,
    uid: String,
    name: String,
    namespace: String,
    counts: Counts,
    gpus: u32,
    created: Option<Time>,
}

impl<W: Workload> WorkloadRow<W> {
    pub fn new(obj: Arc<W>) -> Self {
        let counts = obj.counts();
        Self {
            uid: uid(&*obj),
            name: obj.name_any(),
            namespace: obj.namespace().unwrap_or_default(),
            gpus: template_gpus(obj.template()) * counts.desired.unwrap_or(0).max(0) as u32,
            counts,
            created: obj.meta().creation_timestamp.clone(),
            obj,
        }
    }
}

impl<W: Workload> Row for WorkloadRow<W> {
    fn columns() -> &'static [Column] {
        W::COLUMNS
    }

    fn drop_order() -> &'static [usize] {
        W::DROP
    }

    fn id(&self) -> &str {
        &self.uid
    }

    fn cell(&self, col: usize) -> Line<'_> {
        let c = self.counts;
        match W::FIELDS.get(col) {
            Some(Field::Ns) => Line::styled(&*self.namespace, theme::dim()),
            Some(Field::Name) => Line::raw(&*self.name),
            Some(Field::ReadyOf) => {
                let (r, d) = (c.ready.unwrap_or(0), c.desired.unwrap_or(0));
                Line::styled(format!("{r}/{d}"), theme::health(r >= d, r > 0))
            }
            Some(Field::Desired) => count_cell(c.desired, None),
            Some(Field::Current) => count_cell(c.current, c.desired),
            Some(Field::Ready) => count_cell(c.ready, c.desired),
            Some(Field::UpToDate) => count_cell(c.up_to_date, c.desired),
            Some(Field::Available) => count_cell(c.available, c.desired),
            Some(Field::Gpu) => gpu_cell(self.gpus),
            Some(Field::Age) => age_cell(self.created.as_ref()),
            None => Line::default(),
        }
    }

    fn sort_key(&self, col: usize) -> SortKey<'_> {
        let c = self.counts;
        match W::FIELDS.get(col) {
            Some(Field::Ns) => SortKey::Str(&self.namespace),
            Some(Field::Name) => SortKey::Str(&self.name),
            Some(Field::ReadyOf | Field::Ready) => num_key(c.ready),
            Some(Field::Desired) => num_key(c.desired),
            Some(Field::Current) => num_key(c.current),
            Some(Field::UpToDate) => num_key(c.up_to_date),
            Some(Field::Available) => num_key(c.available),
            Some(Field::Gpu) => SortKey::Num(self.gpus as f64),
            _ => age_key(self.created.as_ref()),
        }
    }
}

pub struct WorkloadKind<W>(PhantomData<fn() -> W>);

pub fn workloads<W: Workload>() -> ResourceView<WorkloadKind<W>> {
    ResourceView::new(WorkloadKind(PhantomData))
}

impl<W: Workload> Kind for WorkloadKind<W> {
    type K = W;
    type Row = WorkloadRow<W>;

    fn title(&self) -> String {
        W::TITLE.into()
    }

    fn api(&self, client: &kube::Client, ns: Option<&str>) -> Api<W> {
        watch::api(client, ns)
    }

    fn rows(&self, objs: Vec<Arc<W>>) -> Vec<Self::Row> {
        objs.into_iter().map(WorkloadRow::new).collect()
    }

    fn object<'a>(&self, row: &'a Self::Row) -> &'a Arc<W> {
        &row.obj
    }

    fn sort(&self) -> (usize, bool) {
        (1, false)
    }

    fn hints(&self) -> Vec<Hint> {
        let mut h = vec![("⏎", "pods"), ("l", "logs")];
        if W::RESTARTABLE {
            h.push(("r", "restart"));
        }
        if W::SCALABLE {
            h.push(("+/-", "scale"));
        }
        h
    }

    fn on_key(&self, row: &Self::Row, key: KeyEvent, ctx: &Ctx) -> Option<Action> {
        let label = format!(
            "{} {}/{}",
            W::kind(&()).to_lowercase(),
            row.namespace,
            row.name
        );
        let sel = || selector(row.obj.selector());
        let api = || watch::api::<W>(&ctx.client, Some(&row.namespace));
        Some(match key.code {
            KeyCode::Enter => open_pods(&row.namespace, sel(), row.name.clone(), ctx),
            KeyCode::Char('l') => open_logs(row.namespace.clone(), sel(), row.name.clone(), ctx),
            KeyCode::Char('r') if W::RESTARTABLE => confirm_patch(
                api(),
                row.name.clone(),
                format!("Restart {label}?"),
                format!("restarted {label}"),
                restart_patch(&jiff::Timestamp::now().to_string()),
            ),
            KeyCode::Char(c @ ('+' | '-')) if W::SCALABLE => {
                let cur = row.counts.desired.unwrap_or(0);
                let to = if c == '+' { cur + 1 } else { cur - 1 };
                if to < 0 {
                    return Some(Action::None);
                }
                confirm_patch(
                    api(),
                    row.name.clone(),
                    format!("Scale {label} {cur} → {to}?"),
                    format!("scaled {label} to {to}"),
                    json!({"spec": {"replicas": to}}),
                )
            }
            _ => return None,
        })
    }
}

pub fn restart_patch(now: &str) -> serde_json::Value {
    json!({"spec": {"template": {"metadata": {"annotations": {
        "kubectl.kubernetes.io/restartedAt": now
    }}}}})
}

const DEPLOY_COLUMNS: &[Column] = &[
    ns_col(),
    col("NAME", Fill(1)),
    col("READY", Length(7)),
    col("UP-TO-DATE", Length(10)),
    col("AVAILABLE", Length(9)),
    col("GPU", Length(4)),
    col("AGE", Length(6)),
];

impl Workload for Deployment {
    const TITLE: &'static str = "deployments";
    const COLUMNS: &'static [Column] = DEPLOY_COLUMNS;
    // UP-TO-DATE, AVAILABLE
    const DROP: &'static [usize] = &[3, 4];
    const FIELDS: &'static [Field] = &[
        Field::Ns,
        Field::Name,
        Field::ReadyOf,
        Field::UpToDate,
        Field::Available,
        Field::Gpu,
        Field::Age,
    ];
    const SCALABLE: bool = true;
    const RESTARTABLE: bool = true;

    fn template(&self) -> Option<&PodTemplateSpec> {
        Some(&self.spec.template)
    }

    fn selector(&self) -> Option<&LabelSelector> {
        Some(&self.spec.selector)
    }

    fn counts(&self) -> Counts {
        let st = self.status.as_ref();
        Counts {
            // Unset replicas means 1.
            desired: Some(self.spec.replicas.unwrap_or(1)),
            current: st.and_then(|s| s.replicas),
            ready: Some(st.and_then(|s| s.ready_replicas).unwrap_or(0)),
            up_to_date: Some(st.and_then(|s| s.updated_replicas).unwrap_or(0)),
            available: Some(st.and_then(|s| s.available_replicas).unwrap_or(0)),
        }
    }
}

const STS_COLUMNS: &[Column] = &[
    ns_col(),
    col("NAME", Fill(1)),
    col("READY", Length(7)),
    col("GPU", Length(4)),
    col("AGE", Length(6)),
];

impl Workload for StatefulSet {
    const TITLE: &'static str = "statefulsets";
    const COLUMNS: &'static [Column] = STS_COLUMNS;
    const FIELDS: &'static [Field] = &[
        Field::Ns,
        Field::Name,
        Field::ReadyOf,
        Field::Gpu,
        Field::Age,
    ];
    const SCALABLE: bool = true;
    const RESTARTABLE: bool = true;

    fn template(&self) -> Option<&PodTemplateSpec> {
        Some(&self.spec.template)
    }

    fn selector(&self) -> Option<&LabelSelector> {
        Some(&self.spec.selector)
    }

    fn counts(&self) -> Counts {
        let st = self.status.as_ref();
        Counts {
            desired: Some(self.spec.replicas.unwrap_or(1)),
            current: st.map(|s| s.replicas),
            ready: Some(st.and_then(|s| s.ready_replicas).unwrap_or(0)),
            up_to_date: st.and_then(|s| s.updated_replicas),
            available: st.and_then(|s| s.available_replicas),
        }
    }
}

const DS_COLUMNS: &[Column] = &[
    ns_col(),
    col("NAME", Fill(1)),
    col("DESIRED", Length(7)),
    col("CURRENT", Length(7)),
    col("READY", Length(5)),
    col("UP-TO-DATE", Length(10)),
    col("AVAILABLE", Length(9)),
    col("GPU", Length(4)),
    col("AGE", Length(6)),
];

impl Workload for DaemonSet {
    const TITLE: &'static str = "daemonsets";
    const COLUMNS: &'static [Column] = DS_COLUMNS;
    // UP-TO-DATE, AVAILABLE, CURRENT, DESIRED
    const DROP: &'static [usize] = &[5, 6, 3, 2];
    const FIELDS: &'static [Field] = &[
        Field::Ns,
        Field::Name,
        Field::Desired,
        Field::Current,
        Field::Ready,
        Field::UpToDate,
        Field::Available,
        Field::Gpu,
        Field::Age,
    ];
    const SCALABLE: bool = false;
    const RESTARTABLE: bool = true;

    fn template(&self) -> Option<&PodTemplateSpec> {
        Some(&self.spec.template)
    }

    fn selector(&self) -> Option<&LabelSelector> {
        Some(&self.spec.selector)
    }

    fn counts(&self) -> Counts {
        let st = self.status.as_ref();
        Counts {
            desired: st.map(|s| s.desired_number_scheduled),
            current: st.map(|s| s.current_number_scheduled),
            ready: st.map(|s| s.number_ready),
            up_to_date: st.and_then(|s| s.updated_number_scheduled),
            available: st.and_then(|s| s.number_available).or(st.map(|_| 0)),
        }
    }
}

const RS_COLUMNS: &[Column] = &[
    ns_col(),
    col("NAME", Fill(1)),
    col("DESIRED", Length(7)),
    col("CURRENT", Length(7)),
    col("READY", Length(5)),
    col("GPU", Length(4)),
    col("AGE", Length(6)),
];

impl Workload for ReplicaSet {
    const TITLE: &'static str = "replicasets";
    const COLUMNS: &'static [Column] = RS_COLUMNS;
    // CURRENT, DESIRED
    const DROP: &'static [usize] = &[3, 2];
    const FIELDS: &'static [Field] = &[
        Field::Ns,
        Field::Name,
        Field::Desired,
        Field::Current,
        Field::Ready,
        Field::Gpu,
        Field::Age,
    ];
    const SCALABLE: bool = true;
    const RESTARTABLE: bool = false;

    fn template(&self) -> Option<&PodTemplateSpec> {
        self.spec.template.as_ref()
    }

    fn selector(&self) -> Option<&LabelSelector> {
        Some(&self.spec.selector)
    }

    fn counts(&self) -> Counts {
        let st = self.status.as_ref();
        Counts {
            desired: Some(self.spec.replicas.unwrap_or(1)),
            current: st.map(|s| s.replicas),
            ready: Some(st.and_then(|s| s.ready_replicas).unwrap_or(0)),
            up_to_date: None,
            available: st.and_then(|s| s.available_replicas),
        }
    }
}

// ------------------------------------------------------------- jobs

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum JobStatus {
    Running,
    Complete,
    Failed,
    Suspended,
}

impl JobStatus {
    fn label(self) -> &'static str {
        match self {
            JobStatus::Running => "Running",
            JobStatus::Complete => "Complete",
            JobStatus::Failed => "Failed",
            JobStatus::Suspended => "Suspended",
        }
    }
}

pub struct JobRow {
    obj: Arc<Job>,
    uid: String,
    name: String,
    namespace: String,
    succeeded: i32,
    completions: Option<i32>,
    active: i32,
    failed: i32,
    gpus: u32,
    /// Seconds from start to completion (or now).
    duration: Option<i64>,
    status: JobStatus,
    created: Option<Time>,
}

fn condition(job: &Job, ty: &str) -> bool {
    job.status
        .as_ref()
        .and_then(|s| s.conditions.as_ref())
        .is_some_and(|c| c.iter().any(|c| c.type_ == ty && c.status == "True"))
}

impl JobRow {
    pub fn new(obj: Arc<Job>) -> Self {
        let spec = obj.spec.as_ref();
        let st = obj.status.as_ref();
        let status = if condition(&obj, "Failed") {
            JobStatus::Failed
        } else if condition(&obj, "Complete") {
            JobStatus::Complete
        } else if spec.and_then(|s| s.suspend) == Some(true) {
            JobStatus::Suspended
        } else {
            JobStatus::Running
        };
        let start = st
            .and_then(|s| s.start_time.as_ref())
            .map(|t| t.0.as_second());
        let end = st
            .and_then(|s| s.completion_time.as_ref())
            .map(|t| t.0.as_second())
            .unwrap_or_else(|| jiff::Timestamp::now().as_second());
        Self {
            uid: uid(&*obj),
            name: obj.name_any(),
            namespace: obj.namespace().unwrap_or_default(),
            succeeded: st.and_then(|s| s.succeeded).unwrap_or(0),
            completions: spec.and_then(|s| s.completions),
            active: st.and_then(|s| s.active).unwrap_or(0),
            failed: st.and_then(|s| s.failed).unwrap_or(0),
            gpus: template_gpus(spec.map(|s| &s.template))
                * spec.and_then(|s| s.parallelism).unwrap_or(1).max(0) as u32,
            duration: start.map(|s| end - s),
            status,
            created: obj.metadata.creation_timestamp.clone(),
            obj,
        }
    }
}

const JOB_COLUMNS: &[Column] = &[
    ns_col(),
    col("NAME", Fill(1)),
    col("COMPLETIONS", Length(11)),
    col("ACTIVE", Length(6)),
    col("FAILED", Length(6)),
    col("GPU", Length(4)),
    col("DURATION", Length(8)),
    col("STATUS", Length(9)),
    col("AGE", Length(6)),
];

impl Row for JobRow {
    fn columns() -> &'static [Column] {
        JOB_COLUMNS
    }

    fn drop_order() -> &'static [usize] {
        // DURATION, FAILED, ACTIVE, NAMESPACE
        &[6, 4, 3, 0]
    }

    fn id(&self) -> &str {
        &self.uid
    }

    fn cell(&self, col: usize) -> Line<'_> {
        match col {
            0 => Line::styled(&*self.namespace, theme::dim()),
            1 => Line::raw(&*self.name),
            2 => match self.completions {
                Some(c) => Line::styled(format!("{}/{c}", self.succeeded), theme::dim()),
                None => Line::styled(self.succeeded.to_string(), theme::dim()),
            },
            3 => count_cell(Some(self.active), None),
            4 => match self.failed {
                0 => Line::styled("0", theme::faint()),
                n => Line::styled(n.to_string(), theme::fg(theme::BAD)),
            },
            5 => gpu_cell(self.gpus),
            6 => match self.duration {
                Some(d) => Line::styled(format::duration(d), theme::dim()),
                None => Line::styled(NONE, theme::faint()),
            },
            7 => Line::styled(
                self.status.label(),
                match self.status {
                    JobStatus::Running => theme::fg(theme::WARN),
                    JobStatus::Complete => theme::fg(theme::OK),
                    JobStatus::Failed => theme::bold(theme::BAD),
                    JobStatus::Suspended => theme::dim(),
                },
            ),
            8 => age_cell(self.created.as_ref()),
            _ => Line::default(),
        }
    }

    fn sort_key(&self, col: usize) -> SortKey<'_> {
        match col {
            0 => SortKey::Str(&self.namespace),
            1 => SortKey::Str(&self.name),
            2 => SortKey::Num(self.succeeded as f64),
            3 => SortKey::Num(self.active as f64),
            4 => SortKey::Num(self.failed as f64),
            5 => SortKey::Num(self.gpus as f64),
            6 => SortKey::Num(self.duration.unwrap_or(-1) as f64),
            7 => SortKey::Str(self.status.label()),
            _ => age_key(self.created.as_ref()),
        }
    }
}

pub struct JobsKind;

impl Kind for JobsKind {
    type K = Job;
    type Row = JobRow;

    fn title(&self) -> String {
        "jobs".into()
    }

    fn api(&self, client: &kube::Client, ns: Option<&str>) -> Api<Job> {
        watch::api(client, ns)
    }

    fn rows(&self, objs: Vec<Arc<Job>>) -> Vec<JobRow> {
        objs.into_iter().map(JobRow::new).collect()
    }

    fn object<'a>(&self, row: &'a JobRow) -> &'a Arc<Job> {
        &row.obj
    }

    fn sort(&self) -> (usize, bool) {
        (1, false)
    }

    fn hints(&self) -> Vec<Hint> {
        vec![("⏎", "pods"), ("l", "logs (all ranks)")]
    }

    fn on_key(&self, row: &JobRow, key: KeyEvent, ctx: &Ctx) -> Option<Action> {
        let sel = || Some(format!("batch.kubernetes.io/job-name={}", row.name));
        match key.code {
            KeyCode::Enter => Some(open_pods(&row.namespace, sel(), row.name.clone(), ctx)),
            KeyCode::Char('l') => Some(open_logs(
                row.namespace.clone(),
                sel(),
                row.name.clone(),
                ctx,
            )),
            _ => None,
        }
    }
}

// --------------------------------------------------------- cronjobs

pub struct CronJobRow {
    obj: Arc<CronJob>,
    uid: String,
    name: String,
    namespace: String,
    schedule: String,
    suspend: bool,
    active: i32,
    last: Option<Time>,
    gpus: u32,
    created: Option<Time>,
}

impl CronJobRow {
    pub fn new(obj: Arc<CronJob>) -> Self {
        let spec = &obj.spec;
        let st = obj.status.as_ref();
        let job = spec.job_template.spec.as_ref();
        Self {
            uid: uid(&*obj),
            name: obj.name_any(),
            namespace: obj.namespace().unwrap_or_default(),
            schedule: spec.schedule.clone(),
            suspend: spec.suspend.unwrap_or(false),
            active: st
                .and_then(|s| s.active.as_ref())
                .map_or(0, |a| a.len() as i32),
            last: st.and_then(|s| s.last_schedule_time.clone()),
            gpus: template_gpus(job.map(|j| &j.template))
                * job.and_then(|j| j.parallelism).unwrap_or(1).max(0) as u32,
            created: obj.metadata.creation_timestamp.clone(),
            obj,
        }
    }
}

const CJ_COLUMNS: &[Column] = &[
    ns_col(),
    col("NAME", Fill(1)),
    col("SCHEDULE", Length(16)),
    col("SUSPEND", Length(7)),
    col("ACTIVE", Length(6)),
    col("LAST SCHEDULE", Length(13)),
    col("GPU", Length(4)),
    col("AGE", Length(6)),
];

impl Row for CronJobRow {
    fn columns() -> &'static [Column] {
        CJ_COLUMNS
    }

    fn drop_order() -> &'static [usize] {
        // LAST SCHEDULE, SUSPEND, ACTIVE, NAMESPACE
        &[5, 3, 4, 0]
    }

    fn id(&self) -> &str {
        &self.uid
    }

    fn cell(&self, col: usize) -> Line<'_> {
        match col {
            0 => Line::styled(&*self.namespace, theme::dim()),
            1 => Line::raw(&*self.name),
            2 => text_cell(&self.schedule),
            3 if self.suspend => Line::styled("True", theme::fg(theme::WARN)),
            3 => Line::styled("False", theme::dim()),
            4 => count_cell(Some(self.active), None),
            5 if self.last.is_none() => Line::styled(NONE, theme::faint()),
            5 => age_cell(self.last.as_ref()),
            6 => gpu_cell(self.gpus),
            7 => age_cell(self.created.as_ref()),
            _ => Line::default(),
        }
    }

    fn sort_key(&self, col: usize) -> SortKey<'_> {
        match col {
            0 => SortKey::Str(&self.namespace),
            1 => SortKey::Str(&self.name),
            2 => SortKey::Str(&self.schedule),
            3 => SortKey::Num(self.suspend as u8 as f64),
            4 => SortKey::Num(self.active as f64),
            5 => age_key(self.last.as_ref()),
            6 => SortKey::Num(self.gpus as f64),
            _ => age_key(self.created.as_ref()),
        }
    }
}

pub struct CronJobsKind;

impl Kind for CronJobsKind {
    type K = CronJob;
    type Row = CronJobRow;

    fn title(&self) -> String {
        "cronjobs".into()
    }

    fn api(&self, client: &kube::Client, ns: Option<&str>) -> Api<CronJob> {
        watch::api(client, ns)
    }

    fn rows(&self, objs: Vec<Arc<CronJob>>) -> Vec<CronJobRow> {
        objs.into_iter().map(CronJobRow::new).collect()
    }

    fn object<'a>(&self, row: &'a CronJobRow) -> &'a Arc<CronJob> {
        &row.obj
    }

    fn sort(&self) -> (usize, bool) {
        (1, false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn arc<T: DeserializeOwned>(v: serde_json::Value) -> Arc<T> {
        Arc::new(serde_json::from_value(v).unwrap())
    }

    fn template(gpus: &str) -> serde_json::Value {
        json!({"spec": {"containers": [{"name": "c", "resources": {"limits": {"nvidia.com/gpu": gpus}}}]}})
    }

    #[test]
    fn deployment_row() {
        let d: Arc<Deployment> = arc(json!({
            "metadata": {"name": "inference", "namespace": "ml", "uid": "u1"},
            "spec": {"replicas": 3, "selector": {"matchLabels": {"app": "inference"}}, "template": template("2")},
            "status": {"replicas": 3, "readyReplicas": 2, "updatedReplicas": 3}
        }));
        let r = WorkloadRow::new(d.clone());
        assert_eq!(r.gpus, 6, "2 GPUs x 3 replicas");
        assert_eq!(r.counts.ready, Some(2));
        assert_eq!(r.counts.available, Some(0));
        assert_eq!(r.cell(2).to_string(), "2/3");
        assert_eq!(selector(d.selector()).as_deref(), Some("app=inference"));
        assert_eq!(Deployment::COLUMNS.len(), Deployment::FIELDS.len());
    }

    #[test]
    fn columns_match_fields() {
        assert_eq!(StatefulSet::COLUMNS.len(), StatefulSet::FIELDS.len());
        assert_eq!(DaemonSet::COLUMNS.len(), DaemonSet::FIELDS.len());
        assert_eq!(ReplicaSet::COLUMNS.len(), ReplicaSet::FIELDS.len());
    }

    #[test]
    fn empty_objects_do_not_panic() {
        let r = WorkloadRow::new(arc::<DaemonSet>(json!({"metadata": {}})));
        assert_eq!(r.gpus, 0);
        assert_eq!(r.cell(2).to_string(), NONE);
        let j = JobRow::new(arc(json!({"metadata": {}})));
        assert_eq!(j.status, JobStatus::Running);
        assert_eq!(j.duration, None);
        let c = CronJobRow::new(arc(json!({"metadata": {}})));
        assert_eq!(c.cell(5).to_string(), NONE);
    }

    #[test]
    fn job_row() {
        let j = JobRow::new(arc(json!({
            "metadata": {"name": "llama", "namespace": "ml"},
            "spec": {"parallelism": 4, "completions": 4, "template": template("8")},
            "status": {"active": 3, "succeeded": 1, "failed": 2,
                       "startTime": "2026-01-01T00:00:00Z", "completionTime": "2026-01-01T01:30:00Z"}
        })));
        assert_eq!(j.gpus, 32);
        assert_eq!(j.duration, Some(5400));
        assert_eq!(j.cell(2).to_string(), "1/4");
        assert_eq!(j.status, JobStatus::Running);
        let failed = JobRow::new(arc(json!({
            "spec": {"template": {}, "suspend": true},
            "status": {"conditions": [{"type": "Failed", "status": "True"}]}
        })));
        assert_eq!(failed.status, JobStatus::Failed, "Failed beats Suspended");
        let suspended = JobRow::new(arc(json!({"spec": {"template": {}, "suspend": true}})));
        assert_eq!(suspended.status, JobStatus::Suspended);
    }

    #[test]
    fn selectors() {
        let s: LabelSelector = serde_json::from_value(json!({
            "matchLabels": {"a": "1"},
            "matchExpressions": [
                {"key": "b", "operator": "In", "values": ["x", "y"]},
                {"key": "c", "operator": "Exists"},
                {"key": "d", "operator": "DoesNotExist"}
            ]
        }))
        .unwrap();
        assert_eq!(selector(Some(&s)).as_deref(), Some("a=1,b in (x,y),c,!d"));
        assert_eq!(selector(Some(&LabelSelector::default())), None);
        assert_eq!(labels(Some(&BTreeMap::new())), None);
    }
}
