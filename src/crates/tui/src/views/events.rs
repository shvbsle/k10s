//! Cluster or namespace events, newest first, warnings in red.

use std::sync::Arc;

use k8s_openapi::api::core::v1::Event;
use k8s_openapi::apimachinery::pkg::apis::meta::v1::Time;
use kube::ResourceExt;
use kube::api::Api;
use ratatui::layout::Constraint::{Fill, Length, Max};
use ratatui::style::Style;
use ratatui::text::Line;

use crate::k8s::{format, watch};
use crate::theme;
use crate::views::resource::Kind;
use crate::views::workloads::{age_key, uid};
use crate::widgets::table::{Column, Row, SortKey, col, ns_col};

pub struct EventRow {
    obj: Arc<Event>,
    uid: String,
    namespace: String,
    last_seen: Option<Time>,
    type_: String,
    reason: String,
    object: String,
    message: String,
    count: i32,
}

impl EventRow {
    pub fn new(obj: Arc<Event>) -> Self {
        let o = &obj.involved_object;
        // Newer clients only set eventTime/series; older ones lastTimestamp.
        let last_seen = obj
            .series
            .as_ref()
            .and_then(|s| s.last_observed_time.as_ref())
            .map(|t| Time(t.0))
            .or_else(|| obj.last_timestamp.clone())
            .or_else(|| obj.event_time.as_ref().map(|t| Time(t.0)))
            .or_else(|| obj.first_timestamp.clone())
            .or_else(|| obj.metadata.creation_timestamp.clone());
        let count = obj
            .series
            .as_ref()
            .and_then(|s| s.count)
            .or(obj.count)
            .unwrap_or(1);
        Self {
            uid: uid(&*obj),
            namespace: obj.namespace().unwrap_or_default(),
            last_seen,
            type_: obj.type_.clone().unwrap_or_default(),
            reason: obj.reason.clone().unwrap_or_default(),
            object: format!(
                "{}/{}",
                o.kind.as_deref().unwrap_or("?").to_lowercase(),
                o.name.as_deref().unwrap_or("?")
            ),
            message: obj
                .message
                .as_deref()
                .unwrap_or_default()
                .replace('\n', " "),
            count,
            obj,
        }
    }

    fn warning(&self) -> bool {
        self.type_ == "Warning"
    }
}

const EVENT_COLUMNS: &[Column] = &[
    ns_col(),
    col("LAST SEEN", Length(10)),
    col("TYPE", Length(7)),
    col("REASON", Max(24)),
    col("OBJECT", Max(40)),
    col("MESSAGE", Fill(1)),
    col("COUNT", Length(5)),
];

impl Row for EventRow {
    fn columns() -> &'static [Column] {
        EVENT_COLUMNS
    }

    fn drop_order() -> &'static [usize] {
        // COUNT, NAMESPACE, TYPE, REASON: OBJECT and MESSAGE stay
        &[6, 0, 2, 3]
    }

    fn id(&self) -> &str {
        &self.uid
    }

    fn cell(&self, col: usize) -> Line<'_> {
        let s = |t: &str| -> Line<'_> {
            if self.warning() {
                Line::raw(t.to_string())
            } else {
                Line::styled(t.to_string(), theme::dim())
            }
        };
        match col {
            0 => s(&self.namespace),
            1 => s(&format::age(self.last_seen.as_ref())),
            2 => s(&self.type_),
            3 => s(&self.reason),
            4 => s(&self.object),
            5 => Line::raw(&*self.message),
            6 => s(&self.count.to_string()),
            _ => Line::default(),
        }
    }

    fn sort_key(&self, col: usize) -> SortKey<'_> {
        match col {
            0 => SortKey::Str(&self.namespace),
            2 => SortKey::Str(&self.type_),
            3 => SortKey::Str(&self.reason),
            4 => SortKey::Str(&self.object),
            5 => SortKey::Str(&self.message),
            6 => SortKey::Num(self.count as f64),
            _ => age_key(self.last_seen.as_ref()),
        }
    }

    fn style(&self) -> Style {
        if self.warning() {
            theme::fg(theme::BAD)
        } else {
            Style::default()
        }
    }
}

pub struct EventsKind;

impl Kind for EventsKind {
    type K = Event;
    type Row = EventRow;

    fn title(&self) -> String {
        "events".into()
    }

    fn api(&self, client: &kube::Client, ns: Option<&str>) -> Api<Event> {
        watch::api(client, ns)
    }

    fn rows(&self, objs: Vec<Arc<Event>>) -> Vec<EventRow> {
        objs.into_iter().map(EventRow::new).collect()
    }

    fn object<'a>(&self, row: &'a EventRow) -> &'a Arc<Event> {
        &row.obj
    }

    /// LAST SEEN ascending age = newest first.
    fn sort(&self) -> (usize, bool) {
        (1, false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn event_row() {
        let e = EventRow::new(Arc::new(
            serde_json::from_value(json!({
                "metadata": {"name": "x", "namespace": "ml"},
                "involvedObject": {"kind": "Pod", "name": "bad-image"},
                "type": "Warning", "reason": "Failed", "message": "pull\nfailed",
                "count": 7, "lastTimestamp": "2026-01-01T00:00:00Z"
            }))
            .unwrap(),
        ));
        assert_eq!(e.object, "pod/bad-image");
        assert_eq!(e.message, "pull failed");
        assert_eq!(e.count, 7);
        assert!(e.warning());
        assert!(e.last_seen.is_some());
        let bare = EventRow::new(Arc::new(
            serde_json::from_value(json!({"metadata": {}, "involvedObject": {}})).unwrap(),
        ));
        assert_eq!(bare.count, 1);
        assert_eq!(bare.cell(1).to_string(), "—");
    }

    #[test]
    fn series_wins_over_legacy_fields() {
        let e = EventRow::new(Arc::new(
            serde_json::from_value(json!({
                "metadata": {}, "involvedObject": {}, "count": 2,
                "lastTimestamp": "2020-01-01T00:00:00Z",
                "series": {"count": 9, "lastObservedTime": "2026-01-01T00:00:00.000000Z"}
            }))
            .unwrap(),
        ));
        assert_eq!(e.count, 9);
        assert_eq!(e.last_seen.unwrap().0.as_second(), 1767225600);
    }
}
