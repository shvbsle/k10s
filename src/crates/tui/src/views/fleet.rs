//! STUB: replaced by the GPU fleet view. Plain node table for now.

use std::sync::Arc;

use crossterm::event::{KeyCode, KeyEvent};
use k8s_openapi::api::core::v1::Node;
use k8s_openapi::apimachinery::pkg::apis::meta::v1::Time;
use kube::ResourceExt;
use kube::api::Api;
use ratatui::layout::Constraint::{Fill, Length};
use ratatui::text::Line;

use crate::k8s::{format, gpu};
use crate::theme;
use crate::view::{Action, Ctx, Hint};
use crate::views::pods::PodsKind;
use crate::views::resource::{Kind, ResourceView};
use crate::widgets::table::{Column, Row, SortKey, col};

pub type FleetView = ResourceView<NodesKind>;

pub fn new() -> FleetView {
    ResourceView::new(NodesKind)
}

pub struct NodesKind;

pub struct NodeRow {
    obj: Arc<Node>,
    name: String,
    gpus: String,
    created: Option<Time>,
}

const COLUMNS: &[Column] = &[
    col("NAME", Fill(1)),
    col("GPU", Length(20)),
    col("AGE", Length(6)),
];

impl Row for NodeRow {
    fn columns() -> &'static [Column] {
        COLUMNS
    }

    fn id(&self) -> &str {
        &self.name
    }

    fn cell(&self, col: usize) -> Line<'_> {
        match col {
            0 => Line::raw(&*self.name),
            1 => Line::styled(&*self.gpus, theme::fg(theme::GPU)),
            _ => Line::styled(format::age(self.created.as_ref()), theme::dim()),
        }
    }

    fn sort_key(&self, col: usize) -> SortKey<'_> {
        match col {
            0 => SortKey::Str(&self.name),
            1 => SortKey::Str(&self.gpus),
            _ => SortKey::Num(format::age_secs(self.created.as_ref()) as f64),
        }
    }
}

impl Kind for NodesKind {
    type K = Node;
    type Row = NodeRow;

    fn title(&self) -> String {
        "fleet".into()
    }

    fn api(&self, client: &kube::Client, _ns: Option<&str>) -> Api<Node> {
        Api::all(client.clone())
    }

    fn rows(&self, objs: Vec<Arc<Node>>) -> Vec<NodeRow> {
        objs.into_iter()
            .map(|n| NodeRow {
                name: n.name_any(),
                gpus: gpu::node_accel(&n)
                    .map(|(_, c)| format!("{c}× {}", gpu::gpu_model(&n).unwrap_or("")))
                    .unwrap_or_default(),
                created: n.metadata.creation_timestamp.clone(),
                obj: n,
            })
            .collect()
    }

    fn object<'a>(&self, row: &'a NodeRow) -> &'a Arc<Node> {
        &row.obj
    }

    fn hints(&self) -> Vec<Hint> {
        vec![("⏎", "pods")]
    }

    fn on_key(&self, row: &NodeRow, key: KeyEvent, _ctx: &Ctx) -> Option<Action> {
        (key.code == KeyCode::Enter).then(|| {
            Action::Push(Box::new(
                PodsKind {
                    node: Some(row.name.clone()),
                    ..Default::default()
                }
                .view(),
            ))
        })
    }

    fn namespaced(&self) -> bool {
        false
    }
}
