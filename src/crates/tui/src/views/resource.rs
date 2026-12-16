//! A live table of one Kubernetes resource type.
//!
//! [`ResourceView<T>`] owns the watch, the table and the common actions
//! (yaml, describe, edit, delete). Each resource type is a small [`Kind`]
//! impl that says how to build typed rows and which extra keys it has, so
//! `ResourceView<PodsKind>` and `ResourceView<DeploymentsKind>` are distinct
//! types with no shared mutable state.

use std::fmt::Debug;
use std::process::Command;
use std::sync::Arc;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use kube::api::{Api, DeleteParams};
use kube::runtime::reflector::Store;
use kube::runtime::watcher;
use kube::{Resource, ResourceExt};
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::text::{Line, Span};
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::k8s::watch::{WatchMsg, reflect};
use crate::theme;
use crate::view::{Action, Confirm, Ctx, Hint, Level, Msg, Payload, Tasks, View, ViewTx};
use crate::views::{describe::DescribeView, yaml::YamlView};
use crate::widgets::table::{Row, Table};

pub trait Kind: Send + 'static {
    type K: Resource<DynamicType = ()>
        + Clone
        + DeserializeOwned
        + Serialize
        + Debug
        + Send
        + Sync
        + 'static;
    type Row: Row + Send;

    /// Breadcrumb, e.g. `pods` or `pods@node-3`.
    fn title(&self) -> String;

    /// Api scoped to `ns` (ignored for cluster-scoped kinds).
    fn api(&self, client: &kube::Client, ns: Option<&str>) -> Api<Self::K>;

    fn watch_config(&self) -> watcher::Config {
        watcher::Config::default()
    }

    /// Build rows from the current store contents.
    fn rows(&self, objs: Vec<Arc<Self::K>>) -> Vec<Self::Row>;

    /// The object a row came from, for yaml/describe/edit/delete.
    fn object<'a>(&self, row: &'a Self::Row) -> &'a Arc<Self::K>;

    /// Initial (column, descending).
    fn sort(&self) -> (usize, bool) {
        (0, false)
    }

    /// Kind-specific hints, shown before the common ones.
    fn hints(&self) -> Vec<Hint> {
        Vec::new()
    }

    /// Kind-specific keys on the selected row (Enter, logs, shell...).
    fn on_key(&self, _row: &Self::Row, _key: KeyEvent, _ctx: &Ctx) -> Option<Action> {
        None
    }

    /// What `y` and `d` show. Override to hide fields (secret values).
    fn value(&self, obj: &Self::K) -> serde_json::Value {
        to_value(obj)
    }

    /// Cluster-scoped kinds (nodes, namespaces) return false: they ignore
    /// the namespace and keep the NAMESPACE column hidden.
    fn namespaced(&self) -> bool {
        true
    }

    /// A namespace this view is pinned to regardless of the app's (pods of
    /// one workload). Pinned views keep their title and rows on `:ns`.
    fn pinned(&self) -> Option<&str> {
        None
    }
}

pub struct ResourceView<T: Kind> {
    kind: T,
    table: Table<T::Row>,
    store: Option<Store<T::K>>,
    tasks: Tasks,
}

impl<T: Kind> ResourceView<T> {
    pub fn new(kind: T) -> Self {
        let (col, desc) = kind.sort();
        Self {
            kind,
            table: Table::new(col, desc),
            store: None,
            tasks: Tasks::default(),
        }
    }

    fn common_key(&self, obj: &Arc<T::K>, key: KeyEvent, ctx: &Ctx) -> Option<Action> {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        Some(match key.code {
            KeyCode::Char('y') => Action::Push(Box::new(YamlView::new(
                display_name(&**obj),
                self.kind.value(obj),
            ))),
            KeyCode::Char('d') if !ctrl => Action::Push(Box::new(DescribeView::new(
                T::K::kind(&()).to_string(),
                self.kind.value(obj),
            ))),
            KeyCode::Char('e') => Action::Suspend(kubectl_edit(ctx, &**obj)),
            KeyCode::Char('d') if ctrl => self.confirm_delete(obj, ctx),
            _ => return None,
        })
    }

    fn confirm_delete(&self, obj: &Arc<T::K>, ctx: &Ctx) -> Action {
        let name = obj.name_any();
        let label = display_name(&**obj);
        let api = self.kind.api(&ctx.client, obj.namespace().as_deref());
        Action::Confirm(Confirm {
            prompt: format!("Delete {label}?"),
            on_yes: Box::new(move |ctx: &Ctx| {
                let tx = ctx.tx.clone();
                tokio::spawn(async move {
                    let (level, text) = match api.delete(&name, &DeleteParams::default()).await {
                        Ok(_) => (Level::Info, format!("deleted {label}")),
                        Err(e) => (Level::Error, format!("delete {label}: {e}")),
                    };
                    let _ = tx.send(Msg::Toast(level, text));
                });
            }),
        })
    }
}

impl<T: Kind> View for ResourceView<T> {
    fn title(&self) -> String {
        self.kind.title()
    }

    fn hints(&self) -> Vec<Hint> {
        let mut h = self.kind.hints();
        h.extend([
            ("d", "describe"),
            ("y", "yaml"),
            ("e", "edit"),
            ("^d", "delete"),
            ("/", "filter"),
            ("<>", "sort"),
        ]);
        h
    }

    fn start(&mut self, ctx: &Ctx, tx: ViewTx) {
        self.tasks = Tasks::default();
        self.table.reset();
        let ns = if self.kind.namespaced() {
            ctx.namespace.as_deref()
        } else {
            None
        };
        self.table.hide_ns =
            ns.is_some() || !self.kind.namespaced() || self.kind.pinned().is_some();
        let api = self.kind.api(&ctx.client, ns);
        self.store = Some(reflect(api, self.kind.watch_config(), tx, &mut self.tasks));
    }

    fn on_msg(&mut self, payload: Payload) {
        let Ok(msg) = payload.downcast::<WatchMsg>() else {
            return;
        };
        match *msg {
            WatchMsg::Changed => {
                if let Some(store) = &self.store {
                    let rows = self.kind.rows(store.state());
                    self.table.set_rows(rows);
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
        if let Some(row) = self.table.selected() {
            if let Some(a) = self.kind.on_key(row, key, ctx) {
                return a;
            }
            let obj = self.kind.object(row).clone();
            if let Some(a) = self.common_key(&obj, key, ctx) {
                return a;
            }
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
        let pinned = self.kind.pinned();
        let scope = match (self.kind.namespaced(), pinned) {
            (false, _) => "cluster",
            (true, Some(ns)) => ns,
            (true, None) => ctx.ns_label(),
        };
        let title = Line::from(vec![
            Span::styled(format!(" {} ", self.kind.title()), theme::bold(theme::FG)),
            Span::styled(format!("‹{scope}›"), theme::fg(theme::ACCENT)),
        ]);
        self.table.render(f, area, title);
    }

    fn captures_input(&self) -> bool {
        self.table.editing()
    }

    fn namespaced(&self) -> bool {
        self.kind.namespaced() && self.kind.pinned().is_none()
    }
}

/// `kind/name` or `kind/ns/name`, for titles and prompts.
pub fn display_name<K: Resource<DynamicType = ()>>(obj: &K) -> String {
    let kind = K::kind(&()).to_lowercase();
    match obj.meta().namespace.as_deref() {
        Some(ns) => format!("{kind} {ns}/{}", obj.meta().name.as_deref().unwrap_or("?")),
        None => format!("{kind} {}", obj.meta().name.as_deref().unwrap_or("?")),
    }
}

/// Serialize for yaml/describe, dropping managedFields noise.
pub fn to_value<K: Serialize>(obj: &K) -> serde_json::Value {
    let mut v = serde_json::to_value(obj).unwrap_or_default();
    if let Some(meta) = v.get_mut("metadata").and_then(|m| m.as_object_mut()) {
        meta.remove("managedFields");
    }
    v
}

/// `pods`, `deployments.apps`, ... for kubectl.
pub fn kubectl_resource<K: Resource<DynamicType = ()>>() -> String {
    let plural = K::plural(&());
    let group = K::group(&());
    if group.is_empty() {
        plural.to_string()
    } else {
        format!("{plural}.{group}")
    }
}

pub fn kubectl(ctx: &Ctx) -> Command {
    let mut c = Command::new("kubectl");
    c.args(["--context", &ctx.context]);
    c
}

pub fn kubectl_edit<K: Resource<DynamicType = ()>>(ctx: &Ctx, obj: &K) -> Command {
    let mut c = kubectl(ctx);
    c.arg("edit").arg(format!(
        "{}/{}",
        kubectl_resource::<K>(),
        obj.meta().name.as_deref().unwrap_or_default()
    ));
    if let Some(ns) = &obj.meta().namespace {
        c.args(["-n", ns]);
    }
    c
}
