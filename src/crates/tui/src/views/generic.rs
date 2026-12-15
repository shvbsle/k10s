//! A table over any resource the API server knows, CRDs included
//! (PyTorchJob, RayCluster, NodePool...). Resolved by name through API
//! discovery, which runs once per context and is cached.

use std::sync::{Arc, Mutex};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use k8s_openapi::api::core::v1::Secret;
use k8s_openapi::apimachinery::pkg::apis::meta::v1::{APIResourceList, Time};
use kube::api::{Api, ApiResource, DeleteParams, DynamicObject};
use kube::runtime::reflector::Store;
use kube::runtime::watcher;
use kube::{Client, ResourceExt};
use ratatui::Frame;
use ratatui::layout::Constraint::{Fill, Length};
use ratatui::layout::Rect;
use ratatui::text::{Line, Span};
use serde_json::Value;

use crate::k8s::pod::Health;
use crate::k8s::watch::{WatchMsg, reflect_dyn};
use crate::theme;
use crate::view::{Action, Confirm, Ctx, Hint, Level, Msg, Payload, Tasks, View, ViewTx};
use crate::views::config::masked;
use crate::views::describe::DescribeView;
use crate::views::pods::status_style;
use crate::views::resource::{kubectl, to_value};
use crate::views::workloads::{NONE, age_cell, age_key, uid};
use crate::views::yaml::YamlView;
use crate::widgets::table::{Column, Row, SortKey, Table, col, ns_col};

// ------------------------------------------------------------ discovery

#[derive(Clone, Debug)]
pub struct ApiInfo {
    pub ar: ApiResource,
    pub namespaced: bool,
    pub singular: String,
    pub short: Vec<String>,
}

type Apis = Arc<Vec<ApiInfo>>;

/// (context, resources). One cluster at a time is all the app needs.
static CACHE: Mutex<Option<(String, Apis)>> = Mutex::new(None);

fn cached(context: &str) -> Option<Apis> {
    let c = CACHE.lock().ok()?;
    c.as_ref()
        .filter(|(ctx, _)| ctx == context)
        .map(|(_, a)| a.clone())
}

/// Every listable, watchable resource at its group's preferred version,
/// core first. Groups that fail (a dead aggregated API) are skipped.
async fn discover(client: Client) -> Result<Vec<ApiInfo>, String> {
    let core = client
        .list_core_api_resources("v1")
        .await
        .map_err(|e| format!("discovery: {e}"))?;
    let groups = client
        .list_api_groups()
        .await
        .map_err(|e| format!("discovery: {e}"))?;
    let gvs = groups.groups.iter().filter_map(|g| {
        g.preferred_version
            .as_ref()
            .or(g.versions.first())
            .map(|v| v.group_version.clone())
    });
    let lists = futures::future::join_all(gvs.map(|gv| {
        let c = client.clone();
        async move { c.list_api_group_resources(&gv).await }
    }))
    .await;
    let mut out = api_infos(&core);
    for l in lists.into_iter().flatten() {
        out.extend(api_infos(&l));
    }
    Ok(out)
}

pub fn api_infos(list: &APIResourceList) -> Vec<ApiInfo> {
    let (group, version) = match list.group_version.split_once('/') {
        Some((g, v)) => (g, v),
        None => ("", list.group_version.as_str()),
    };
    list.resources
        .iter()
        .filter(|r| !r.name.contains('/'))
        .filter(|r| r.verbs.iter().any(|v| v == "watch") && r.verbs.iter().any(|v| v == "list"))
        .map(|r| ApiInfo {
            ar: ApiResource {
                group: group.into(),
                version: version.into(),
                api_version: list.group_version.clone(),
                kind: r.kind.clone(),
                plural: r.name.clone(),
            },
            namespaced: r.namespaced,
            singular: r.singular_name.clone(),
            short: r.short_names.clone().unwrap_or_default(),
        })
        .collect()
}

/// kubectl-style lookup: `nodepools`, `nodepool`, `NodePool`, `np`, or
/// qualified as `nodepools.karpenter.sh`. Plurals win over the rest, then
/// earlier (core, built-in) groups win.
pub fn resolve<'a>(apis: &'a [ApiInfo], name: &str) -> Option<&'a ApiInfo> {
    let name = name.to_lowercase();
    let (res, group) = match name.split_once('.') {
        Some((r, g)) => (r, Some(g)),
        None => (name.as_str(), None),
    };
    let in_group = |a: &&ApiInfo| group.is_none_or(|g| a.ar.group == g);
    let by = |f: &dyn Fn(&ApiInfo) -> bool| apis.iter().filter(in_group).find(|a| f(a));
    by(&|a| a.ar.plural == res)
        .or_else(|| by(&|a| a.singular == res))
        .or_else(|| by(&|a| a.ar.kind.to_lowercase() == res))
        .or_else(|| by(&|a| a.short.iter().any(|s| s == res)))
}

// ------------------------------------------------------------ rows

/// The STATUS column from the usual places: `status.phase`, `status.state`,
/// the Ready condition, else the most recent true condition.
pub fn status(obj: &Value) -> Option<String> {
    let st = obj.get("status")?;
    for key in ["phase", "state"] {
        if let Some(p) = st
            .get(key)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            return Some(p.into());
        }
    }
    let conds = st.get("conditions")?.as_array()?;
    let is_true = |c: &&Value| c.get("status").and_then(Value::as_str) == Some("True");
    if let Some(r) = conds
        .iter()
        .find(|c| c.get("type").and_then(Value::as_str) == Some("Ready"))
    {
        return Some(if is_true(&r) { "Ready" } else { "NotReady" }.into());
    }
    conds
        .iter()
        .filter(is_true)
        .max_by_key(|c| {
            c.get("lastTransitionTime")
                .and_then(Value::as_str)
                .unwrap_or("")
        })
        .and_then(|c| c.get("type")?.as_str())
        .map(String::from)
}

pub fn health(status: &str) -> Health {
    let s = status.to_lowercase();
    const BAD: [&str; 7] = [
        "fail",
        "error",
        "notready",
        "degraded",
        "backoff",
        "unhealthy",
        "false",
    ];
    const OK: [&str; 11] = [
        "ready",
        "running",
        "succeeded",
        "complete",
        "completed",
        "available",
        "active",
        "bound",
        "healthy",
        "established",
        "true",
    ];
    if BAD.iter().any(|b| s.contains(b)) {
        Health::Bad
    } else if OK.contains(&s.as_str()) {
        Health::Ok
    } else {
        Health::Pending
    }
}

pub struct DynRow {
    obj: Arc<DynamicObject>,
    uid: String,
    name: String,
    namespace: String,
    status: Option<String>,
    health: Health,
    created: Option<Time>,
}

impl DynRow {
    pub fn new(obj: Arc<DynamicObject>) -> Self {
        let status = status(&obj.data);
        Self {
            uid: uid(&*obj),
            name: obj.name_any(),
            namespace: obj.namespace().unwrap_or_default(),
            health: status.as_deref().map_or(Health::Pending, health),
            status,
            created: obj.metadata.creation_timestamp.clone(),
            obj,
        }
    }
}

const DYN_COLUMNS: &[Column] = &[
    ns_col(),
    col("NAME", Fill(1)),
    col("STATUS", Length(20)),
    col("AGE", Length(6)),
];

impl Row for DynRow {
    fn columns() -> &'static [Column] {
        DYN_COLUMNS
    }

    fn id(&self) -> &str {
        &self.uid
    }

    fn cell(&self, col: usize) -> Line<'_> {
        match col {
            0 => Line::styled(&*self.namespace, theme::dim()),
            1 => Line::raw(&*self.name),
            2 => match &self.status {
                Some(s) => Line::styled(&**s, status_style(self.health)),
                None => Line::styled(NONE, theme::faint()),
            },
            3 => age_cell(self.created.as_ref()),
            _ => Line::default(),
        }
    }

    fn sort_key(&self, col: usize) -> SortKey<'_> {
        match col {
            0 => SortKey::Str(&self.namespace),
            1 => SortKey::Str(&self.name),
            2 => SortKey::Str(self.status.as_deref().unwrap_or_default()),
            _ => age_key(self.created.as_ref()),
        }
    }
}

// ------------------------------------------------------------ view

struct Discovered(Result<Apis, String>);

pub struct GenericView {
    name: String,
    api: Option<ApiInfo>,
    table: Table<DynRow>,
    store: Option<Store<DynamicObject>>,
    /// Where to start the watch once discovery answers.
    pending: Option<(Client, Option<String>, ViewTx)>,
    tasks: Tasks,
}

impl GenericView {
    pub fn new(name: &str) -> Self {
        Self {
            name: name.to_string(),
            api: None,
            table: Table::new(1, false),
            store: None,
            pending: None,
            tasks: Tasks::default(),
        }
    }

    fn watch(&mut self, client: Client, ns: Option<String>, tx: ViewTx) {
        let Some(info) = &self.api else { return };
        let api = match (&ns, info.namespaced) {
            (Some(ns), true) => Api::namespaced_with(client, ns, &info.ar),
            _ => Api::all_with(client, &info.ar),
        };
        self.store = Some(reflect_dyn(
            api,
            watcher::Config::default(),
            info.ar.clone(),
            tx,
            &mut self.tasks,
        ));
    }

    fn resolved(&mut self, apis: &[ApiInfo]) -> bool {
        self.api = resolve(apis, &self.name).cloned();
        if self.api.is_none() {
            self.table.loading = false;
            self.table.error = Some(format!("unknown command or resource :{}", self.name));
        }
        self.api.is_some()
    }

    fn label(&self, obj: &DynamicObject) -> String {
        let kind = self
            .api
            .as_ref()
            .map_or("", |a| a.ar.kind.as_str())
            .to_lowercase();
        match obj.namespace() {
            Some(ns) => format!("{kind} {ns}/{}", obj.name_any()),
            None => format!("{kind} {}", obj.name_any()),
        }
    }

    fn value(&self, obj: &DynamicObject) -> Value {
        let v = to_value(obj);
        let secret = self
            .api
            .as_ref()
            .is_some_and(|a| a.ar.group.is_empty() && a.ar.kind == "Secret");
        if !secret {
            return v;
        }
        // Never show secret values, even through the generic path.
        serde_json::from_value::<Secret>(v)
            .map(|s| masked(&s))
            .unwrap_or_else(|_| Value::String("<secret hidden>".into()))
    }

    fn on_row_key(&self, obj: &Arc<DynamicObject>, key: KeyEvent, ctx: &Ctx) -> Option<Action> {
        let info = self.api.as_ref()?;
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        Some(match key.code {
            KeyCode::Char('y') => {
                Action::Push(Box::new(YamlView::new(self.label(obj), self.value(obj))))
            }
            KeyCode::Char('d') if !ctrl => Action::Push(Box::new(DescribeView::new(
                info.ar.kind.clone(),
                self.value(obj),
            ))),
            KeyCode::Char('e') => {
                let mut c = kubectl(ctx);
                let res = match info.ar.group.as_str() {
                    "" => info.ar.plural.clone(),
                    g => format!("{}.{g}", info.ar.plural),
                };
                c.arg("edit").arg(format!("{res}/{}", obj.name_any()));
                if let Some(ns) = obj.namespace() {
                    c.args(["-n", &ns]);
                }
                Action::Suspend(c)
            }
            KeyCode::Char('d') => {
                let name = obj.name_any();
                let label = self.label(obj);
                let api: Api<DynamicObject> = match obj.namespace() {
                    Some(ns) => Api::namespaced_with(ctx.client.clone(), &ns, &info.ar),
                    None => Api::all_with(ctx.client.clone(), &info.ar),
                };
                Action::Confirm(Confirm {
                    prompt: format!("Delete {label}?"),
                    on_yes: Box::new(move |ctx: &Ctx| {
                        let tx = ctx.tx.clone();
                        tokio::spawn(async move {
                            let (level, text) =
                                match api.delete(&name, &DeleteParams::default()).await {
                                    Ok(_) => (Level::Info, format!("deleted {label}")),
                                    Err(e) => (Level::Error, format!("delete {label}: {e}")),
                                };
                            let _ = tx.send(Msg::Toast(level, text));
                        });
                    }),
                })
            }
            _ => return None,
        })
    }
}

impl View for GenericView {
    fn title(&self) -> String {
        self.api
            .as_ref()
            .map_or_else(|| self.name.clone(), |a| a.ar.plural.clone())
    }

    fn hints(&self) -> Vec<Hint> {
        vec![
            ("d", "describe"),
            ("y", "yaml"),
            ("e", "edit"),
            ("^d", "delete"),
            ("/", "filter"),
            ("<>", "sort"),
        ]
    }

    fn start(&mut self, ctx: &Ctx, tx: ViewTx) {
        self.tasks = Tasks::default();
        self.table.loading = true;
        let ns = ctx.namespace.clone();
        if self.api.is_some() {
            return self.watch(ctx.client.clone(), ns, tx);
        }
        if let Some(apis) = cached(&ctx.context) {
            if self.resolved(&apis) {
                self.watch(ctx.client.clone(), ns, tx);
            }
            return;
        }
        self.pending = Some((ctx.client.clone(), ns, tx.clone()));
        let (client, context) = (ctx.client.clone(), ctx.context.clone());
        self.tasks.spawn(async move {
            let r = discover(client).await.map(|apis| {
                let apis = Arc::new(apis);
                if let Ok(mut c) = CACHE.lock() {
                    *c = Some((context, apis.clone()));
                }
                apis
            });
            tx.send(Discovered(r));
        });
    }

    fn on_msg(&mut self, payload: Payload) {
        let payload = match payload.downcast::<Discovered>() {
            Ok(d) => {
                match d.0 {
                    Ok(apis) => {
                        if self.resolved(&apis)
                            && let Some((client, ns, tx)) = self.pending.take()
                        {
                            self.watch(client, ns, tx);
                        }
                    }
                    Err(e) => {
                        self.table.loading = false;
                        self.table.error = Some(e);
                    }
                }
                return;
            }
            Err(p) => p,
        };
        let Ok(msg) = payload.downcast::<WatchMsg>() else {
            return;
        };
        match *msg {
            WatchMsg::Changed => {
                if let Some(store) = &self.store {
                    self.table
                        .set_rows(store.state().into_iter().map(DynRow::new).collect());
                }
            }
            WatchMsg::Error(e) => {
                self.table.loading = false;
                self.table.error = Some(e);
            }
        }
    }

    fn on_key(&mut self, key: KeyEvent, ctx: &Ctx) -> Action {
        if self.table.editing() {
            self.table.on_key(key);
            return Action::None;
        }
        if let Some(row) = self.table.selected()
            && let Some(a) = self.on_row_key(&row.obj.clone(), key, ctx)
        {
            return a;
        }
        if self.table.on_key(key) {
            Action::None
        } else {
            Action::Unhandled
        }
    }

    fn set_area(&mut self, area: Rect) {
        self.table.set_area(area);
    }

    fn render(&self, f: &mut Frame, area: Rect, ctx: &Ctx) {
        let namespaced = self.api.as_ref().is_none_or(|a| a.namespaced);
        let scope = if namespaced {
            ctx.ns_label()
        } else {
            "cluster"
        };
        let mut spans = vec![
            Span::styled(format!(" {} ", self.title()), theme::bold(theme::FG)),
            Span::styled(format!("‹{scope}›"), theme::fg(theme::ACCENT)),
        ];
        if let Some(a) = self.api.as_ref().filter(|a| !a.ar.group.is_empty()) {
            spans.push(Span::styled(format!(" {}", a.ar.api_version), theme::dim()));
        }
        let hide_ns = !namespaced || ctx.namespace.is_some();
        self.table.render(f, area, Line::from(spans), hide_ns);
    }

    fn captures_input(&self) -> bool {
        self.table.editing()
    }

    fn namespaced(&self) -> bool {
        self.api.as_ref().is_none_or(|a| a.namespaced)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn apis() -> Vec<ApiInfo> {
        let core: APIResourceList = serde_json::from_value(json!({
            "groupVersion": "v1",
            "resources": [
                {"name": "pods", "singularName": "pod", "kind": "Pod", "namespaced": true,
                 "shortNames": ["po"], "verbs": ["list", "watch", "get"]},
                {"name": "pods/log", "singularName": "", "kind": "Pod", "namespaced": true, "verbs": ["get"]},
                {"name": "bindings", "singularName": "binding", "kind": "Binding", "namespaced": true, "verbs": ["create"]}
            ]
        }))
        .unwrap();
        let karp: APIResourceList = serde_json::from_value(json!({
            "groupVersion": "karpenter.sh/v1",
            "resources": [
                {"name": "nodepools", "singularName": "nodepool", "kind": "NodePool", "namespaced": false,
                 "shortNames": ["np"], "verbs": ["list", "watch"]}
            ]
        }))
        .unwrap();
        let mut v = api_infos(&core);
        v.extend(api_infos(&karp));
        v
    }

    #[test]
    fn discovery_filters_subresources_and_unwatchable() {
        let a = apis();
        assert_eq!(a.len(), 2);
        assert_eq!(a[1].ar.group, "karpenter.sh");
        assert_eq!(a[1].ar.version, "v1");
        assert_eq!(a[0].ar.group, "");
    }

    #[test]
    fn resolves_like_kubectl() {
        let a = apis();
        for n in [
            "nodepools",
            "nodepool",
            "NodePool",
            "np",
            "nodepools.karpenter.sh",
        ] {
            assert_eq!(
                resolve(&a, n).map(|i| i.ar.kind.as_str()),
                Some("NodePool"),
                "{n}"
            );
        }
        assert_eq!(
            resolve(&a, "po").map(|i| i.ar.plural.as_str()),
            Some("pods")
        );
        assert!(resolve(&a, "nodepools.other.io").is_none());
        assert!(resolve(&a, "bindings").is_none());
        assert!(resolve(&a, "nope").is_none());
    }

    #[test]
    fn status_sources() {
        assert_eq!(
            status(&json!({"status": {"phase": "Bound"}})).as_deref(),
            Some("Bound")
        );
        assert_eq!(
            status(&json!({"status": {"state": "ready"}})).as_deref(),
            Some("ready")
        );
        let nodepool = json!({"status": {"conditions": [
            {"type": "ValidationSucceeded", "status": "True"},
            {"type": "Ready", "status": "False"}
        ]}});
        assert_eq!(status(&nodepool).as_deref(), Some("NotReady"));
        let pytorchjob = json!({"status": {"conditions": [
            {"type": "Created", "status": "True", "lastTransitionTime": "2026-01-01T00:00:00Z"},
            {"type": "Running", "status": "False", "lastTransitionTime": "2026-01-01T00:05:00Z"},
            {"type": "Succeeded", "status": "True", "lastTransitionTime": "2026-01-01T00:05:00Z"}
        ]}});
        assert_eq!(status(&pytorchjob).as_deref(), Some("Succeeded"));
        assert_eq!(status(&json!({"spec": {}})), None);
        assert_eq!(status(&json!({"status": {"conditions": "junk"}})), None);
    }

    #[test]
    fn health_words() {
        assert_eq!(health("Succeeded"), Health::Ok);
        assert_eq!(health("ready"), Health::Ok);
        assert_eq!(health("NotReady"), Health::Bad);
        assert_eq!(health("Failed"), Health::Bad);
        assert_eq!(health("Provisioning"), Health::Pending);
    }

    #[test]
    fn row_without_status() {
        let r = DynRow::new(Arc::new(
            serde_json::from_value(
                json!({"apiVersion": "x/v1", "kind": "X", "metadata": {"name": "a"}}),
            )
            .unwrap(),
        ));
        assert_eq!(r.cell(2).to_string(), NONE);
        assert_eq!(r.cell(1).to_string(), "a");
    }
}
