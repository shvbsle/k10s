//! Namespaces and kubeconfig contexts.

use std::sync::Arc;

use crossterm::event::{KeyCode, KeyEvent};
use k8s_openapi::api::core::v1::Namespace;
use k8s_openapi::apimachinery::pkg::apis::meta::v1::Time;
use kube::ResourceExt;
use kube::api::Api;
use ratatui::Frame;
use ratatui::layout::Constraint::{Fill, Length};
use ratatui::layout::Rect;
use ratatui::text::{Line, Span};

use crate::k8s::format;
use crate::theme;
use crate::view::{Action, Ctx, Hint, View};
use crate::views::resource::{Kind, ResourceView};
use crate::widgets::table::{Column, Row, SortKey, Table, col};

pub struct NamespacesKind;

pub fn namespaces() -> ResourceView<NamespacesKind> {
    ResourceView::new(NamespacesKind)
}

pub struct NsRow {
    obj: Arc<Namespace>,
    name: String,
    phase: String,
    created: Option<Time>,
}

const NS_COLUMNS: &[Column] = &[
    col("NAME", Fill(1)),
    col("STATUS", Length(12)),
    col("AGE", Length(6)),
];

impl Row for NsRow {
    fn columns() -> &'static [Column] {
        NS_COLUMNS
    }

    fn id(&self) -> &str {
        &self.name
    }

    fn cell(&self, col: usize) -> Line<'_> {
        match col {
            0 => Line::raw(&*self.name),
            1 => Line::styled(
                &*self.phase,
                theme::health(self.phase == "Active", self.phase == "Terminating"),
            ),
            _ => Line::styled(format::age(self.created.as_ref()), theme::dim()),
        }
    }

    fn sort_key(&self, col: usize) -> SortKey<'_> {
        match col {
            0 => SortKey::Str(&self.name),
            1 => SortKey::Str(&self.phase),
            _ => SortKey::Num(format::age_secs(self.created.as_ref()) as f64),
        }
    }
}

impl Kind for NamespacesKind {
    type K = Namespace;
    type Row = NsRow;

    fn title(&self) -> String {
        "namespaces".into()
    }

    fn api(&self, client: &kube::Client, _ns: Option<&str>) -> Api<Namespace> {
        Api::all(client.clone())
    }

    fn rows(&self, objs: Vec<Arc<Namespace>>) -> Vec<NsRow> {
        objs.into_iter()
            .map(|n| NsRow {
                name: n.name_any(),
                phase: n
                    .status
                    .as_ref()
                    .and_then(|s| s.phase.clone())
                    .unwrap_or_default(),
                created: n.metadata.creation_timestamp.clone(),
                obj: n,
            })
            .collect()
    }

    fn object<'a>(&self, row: &'a NsRow) -> &'a Arc<Namespace> {
        &row.obj
    }

    fn hints(&self) -> Vec<Hint> {
        vec![("⏎", "use namespace")]
    }

    fn on_key(&self, row: &NsRow, key: KeyEvent, _ctx: &Ctx) -> Option<Action> {
        (key.code == KeyCode::Enter).then(|| Action::Command(format!("ns {}; pods", row.name)))
    }

    fn namespaced(&self) -> bool {
        false
    }
}

pub struct ContextRow {
    name: String,
    current: bool,
}

const CTX_COLUMNS: &[Column] = &[col("", Length(1)), col("CONTEXT", Fill(1))];

impl Row for ContextRow {
    fn columns() -> &'static [Column] {
        CTX_COLUMNS
    }

    fn id(&self) -> &str {
        &self.name
    }

    fn cell(&self, col: usize) -> Line<'_> {
        match col {
            0 if self.current => Line::styled("●", theme::fg(theme::OK)),
            0 => Line::default(),
            _ if self.current => Line::styled(&*self.name, theme::bold(theme::FG)),
            _ => Line::raw(&*self.name),
        }
    }

    fn sort_key(&self, _col: usize) -> SortKey<'_> {
        SortKey::Str(&self.name)
    }
}

/// Contexts come from kubeconfig, not the API, so this is a plain view.
pub struct ContextsView {
    table: Table<ContextRow>,
}

impl ContextsView {
    pub fn new(active: &str) -> Self {
        let mut table = Table::new(1, false);
        match crate::k8s::contexts() {
            Ok((names, _)) => table.set_rows(
                names
                    .into_iter()
                    .map(|name| ContextRow {
                        current: name == active,
                        name,
                    })
                    .collect(),
            ),
            Err(e) => {
                table.loading = false;
                table.error = Some(e.to_string());
            }
        }
        Self { table }
    }
}

impl View for ContextsView {
    fn title(&self) -> String {
        "contexts".into()
    }

    fn hints(&self) -> Vec<Hint> {
        vec![("⏎", "switch context"), ("/", "filter")]
    }

    fn on_key(&mut self, key: KeyEvent, _ctx: &Ctx) -> Action {
        if !self.table.editing()
            && key.code == KeyCode::Enter
            && let Some(row) = self.table.selected()
        {
            return Action::Command(format!("ctx {}", row.name));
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

    fn render(&self, f: &mut Frame, area: Rect, _ctx: &Ctx) {
        self.table.render(
            f,
            area,
            Line::from(Span::styled(" contexts ", theme::bold(theme::FG))),
            true,
        );
    }

    fn captures_input(&self) -> bool {
        self.table.editing()
    }

    fn namespaced(&self) -> bool {
        false
    }
}
