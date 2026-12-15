//! ConfigMaps, Secrets and PersistentVolumeClaims.

use std::sync::Arc;

use k8s_openapi::api::core::v1::{ConfigMap, PersistentVolumeClaim, Secret};
use k8s_openapi::apimachinery::pkg::apis::meta::v1::Time;
use kube::ResourceExt;
use kube::api::Api;
use ratatui::layout::Constraint::{Fill, Length, Max};
use ratatui::text::Line;
use serde_json::Value;

use crate::k8s::watch;
use crate::theme;
use crate::views::resource::{Kind, to_value};
use crate::views::workloads::{age_cell, age_key, text_cell, uid};
use crate::widgets::table::{Column, Row, SortKey, col, ns_col};

/// Name, a short text column, a key count and age. ConfigMaps and Secrets
/// differ only in the text column (nothing vs. type).
pub struct DataRow<K> {
    obj: Arc<K>,
    uid: String,
    name: String,
    namespace: String,
    type_: String,
    keys: usize,
    created: Option<Time>,
}

const CM_COLUMNS: &[Column] = &[
    ns_col(),
    col("NAME", Fill(1)),
    col("DATA", Length(4)),
    col("AGE", Length(6)),
];

const SECRET_COLUMNS: &[Column] = &[
    ns_col(),
    col("NAME", Fill(1)),
    col("TYPE", Max(40)),
    col("DATA", Length(4)),
    col("AGE", Length(6)),
];

impl Row for DataRow<ConfigMap> {
    fn columns() -> &'static [Column] {
        CM_COLUMNS
    }

    fn id(&self) -> &str {
        &self.uid
    }

    fn cell(&self, col: usize) -> Line<'_> {
        match col {
            0 => Line::styled(&*self.namespace, theme::dim()),
            1 => Line::raw(&*self.name),
            2 => Line::styled(self.keys.to_string(), theme::dim()),
            3 => age_cell(self.created.as_ref()),
            _ => Line::default(),
        }
    }

    fn sort_key(&self, col: usize) -> SortKey<'_> {
        match col {
            0 => SortKey::Str(&self.namespace),
            1 => SortKey::Str(&self.name),
            2 => SortKey::Num(self.keys as f64),
            _ => age_key(self.created.as_ref()),
        }
    }
}

impl Row for DataRow<Secret> {
    fn columns() -> &'static [Column] {
        SECRET_COLUMNS
    }

    fn id(&self) -> &str {
        &self.uid
    }

    fn cell(&self, col: usize) -> Line<'_> {
        match col {
            0 => Line::styled(&*self.namespace, theme::dim()),
            1 => Line::raw(&*self.name),
            2 => text_cell(&self.type_),
            3 => Line::styled(self.keys.to_string(), theme::dim()),
            4 => age_cell(self.created.as_ref()),
            _ => Line::default(),
        }
    }

    fn sort_key(&self, col: usize) -> SortKey<'_> {
        match col {
            0 => SortKey::Str(&self.namespace),
            1 => SortKey::Str(&self.name),
            2 => SortKey::Str(&self.type_),
            3 => SortKey::Num(self.keys as f64),
            _ => age_key(self.created.as_ref()),
        }
    }
}

pub struct ConfigMapsKind;

impl Kind for ConfigMapsKind {
    type K = ConfigMap;
    type Row = DataRow<ConfigMap>;

    fn title(&self) -> String {
        "configmaps".into()
    }

    fn api(&self, client: &kube::Client, ns: Option<&str>) -> Api<ConfigMap> {
        watch::api(client, ns)
    }

    fn rows(&self, objs: Vec<Arc<ConfigMap>>) -> Vec<Self::Row> {
        objs.into_iter()
            .map(|o| DataRow {
                uid: uid(&*o),
                name: o.name_any(),
                namespace: o.namespace().unwrap_or_default(),
                type_: String::new(),
                keys: o.data.as_ref().map_or(0, |d| d.len())
                    + o.binary_data.as_ref().map_or(0, |d| d.len()),
                created: o.metadata.creation_timestamp.clone(),
                obj: o,
            })
            .collect()
    }

    fn object<'a>(&self, row: &'a Self::Row) -> &'a Arc<ConfigMap> {
        &row.obj
    }

    fn sort(&self) -> (usize, bool) {
        (1, false)
    }
}

pub struct SecretsKind;

/// The secret as yaml/describe show it: every value replaced by its size,
/// and the last-applied annotation (a full plaintext copy) dropped.
pub fn masked(s: &Secret) -> Value {
    let mut v = to_value(s);
    if let Some(a) = v
        .pointer_mut("/metadata/annotations")
        .and_then(Value::as_object_mut)
    {
        a.remove("kubectl.kubernetes.io/last-applied-configuration");
        if a.is_empty()
            && let Some(m) = v.get_mut("metadata").and_then(Value::as_object_mut)
        {
            m.remove("annotations");
        }
    }
    let sizes = s
        .data
        .iter()
        .flatten()
        .map(|(k, b)| (k, b.0.len()))
        .chain(s.string_data.iter().flatten().map(|(k, t)| (k, t.len())));
    let mut out = serde_json::Map::new();
    for (k, n) in sizes {
        out.insert(k.clone(), Value::String(format!("<hidden: {n} bytes>")));
    }
    if let Some(o) = v.as_object_mut() {
        o.remove("stringData");
        if out.is_empty() {
            o.remove("data");
        } else {
            o.insert("data".into(), Value::Object(out));
        }
    }
    v
}

impl Kind for SecretsKind {
    type K = Secret;
    type Row = DataRow<Secret>;

    fn title(&self) -> String {
        "secrets".into()
    }

    fn api(&self, client: &kube::Client, ns: Option<&str>) -> Api<Secret> {
        watch::api(client, ns)
    }

    fn rows(&self, objs: Vec<Arc<Secret>>) -> Vec<Self::Row> {
        objs.into_iter()
            .map(|o| DataRow {
                uid: uid(&*o),
                name: o.name_any(),
                namespace: o.namespace().unwrap_or_default(),
                type_: o.type_.clone().unwrap_or_default(),
                keys: o.data.as_ref().map_or(0, |d| d.len()),
                created: o.metadata.creation_timestamp.clone(),
                obj: o,
            })
            .collect()
    }

    fn object<'a>(&self, row: &'a Self::Row) -> &'a Arc<Secret> {
        &row.obj
    }

    fn sort(&self) -> (usize, bool) {
        (1, false)
    }

    fn value(&self, obj: &Secret) -> Value {
        masked(obj)
    }
}

pub struct PvcRow {
    obj: Arc<PersistentVolumeClaim>,
    uid: String,
    name: String,
    namespace: String,
    phase: String,
    volume: String,
    capacity: String,
    modes: String,
    class: String,
    created: Option<Time>,
}

impl PvcRow {
    pub fn new(obj: Arc<PersistentVolumeClaim>) -> Self {
        let spec = obj.spec.as_ref();
        let st = obj.status.as_ref();
        let modes = st
            .and_then(|s| s.access_modes.as_ref())
            .or(spec.and_then(|s| s.access_modes.as_ref()))
            .iter()
            .flat_map(|m| m.iter())
            .map(|m| match m.as_str() {
                "ReadWriteOnce" => "RWO",
                "ReadOnlyMany" => "ROX",
                "ReadWriteMany" => "RWX",
                "ReadWriteOncePod" => "RWOP",
                other => other,
            })
            .collect::<Vec<_>>()
            .join(",");
        Self {
            uid: uid(&*obj),
            name: obj.name_any(),
            namespace: obj.namespace().unwrap_or_default(),
            phase: st.and_then(|s| s.phase.clone()).unwrap_or_default(),
            volume: spec.and_then(|s| s.volume_name.clone()).unwrap_or_default(),
            capacity: st
                .and_then(|s| s.capacity.as_ref())
                .and_then(|c| c.get("storage"))
                .map(|q| q.0.clone())
                .unwrap_or_default(),
            modes,
            class: spec
                .and_then(|s| s.storage_class_name.clone())
                .unwrap_or_default(),
            created: obj.metadata.creation_timestamp.clone(),
            obj,
        }
    }
}

const PVC_COLUMNS: &[Column] = &[
    ns_col(),
    col("NAME", Fill(1)),
    col("STATUS", Length(8)),
    col("VOLUME", Max(42)),
    col("CAPACITY", Length(8)),
    col("ACCESS MODES", Length(12)),
    col("STORAGECLASS", Max(20)),
    col("AGE", Length(6)),
];

impl Row for PvcRow {
    fn columns() -> &'static [Column] {
        PVC_COLUMNS
    }

    fn drop_order() -> &'static [usize] {
        // VOLUME, ACCESS MODES, AGE, NAMESPACE
        &[3, 5, 7, 0]
    }

    fn id(&self) -> &str {
        &self.uid
    }

    fn cell(&self, col: usize) -> Line<'_> {
        match col {
            0 => Line::styled(&*self.namespace, theme::dim()),
            1 => Line::raw(&*self.name),
            2 => Line::styled(
                &*self.phase,
                theme::health(self.phase == "Bound", self.phase == "Pending"),
            ),
            3 => text_cell(&self.volume),
            4 => text_cell(&self.capacity),
            5 => text_cell(&self.modes),
            6 => text_cell(&self.class),
            7 => age_cell(self.created.as_ref()),
            _ => Line::default(),
        }
    }

    fn sort_key(&self, col: usize) -> SortKey<'_> {
        match col {
            0 => SortKey::Str(&self.namespace),
            1 => SortKey::Str(&self.name),
            2 => SortKey::Str(&self.phase),
            3 => SortKey::Str(&self.volume),
            4 => SortKey::Str(&self.capacity),
            5 => SortKey::Str(&self.modes),
            6 => SortKey::Str(&self.class),
            _ => age_key(self.created.as_ref()),
        }
    }
}

pub struct PvcsKind;

impl Kind for PvcsKind {
    type K = PersistentVolumeClaim;
    type Row = PvcRow;

    fn title(&self) -> String {
        "persistentvolumeclaims".into()
    }

    fn api(&self, client: &kube::Client, ns: Option<&str>) -> Api<PersistentVolumeClaim> {
        watch::api(client, ns)
    }

    fn rows(&self, objs: Vec<Arc<PersistentVolumeClaim>>) -> Vec<PvcRow> {
        objs.into_iter().map(PvcRow::new).collect()
    }

    fn object<'a>(&self, row: &'a PvcRow) -> &'a Arc<PersistentVolumeClaim> {
        &row.obj
    }

    fn sort(&self) -> (usize, bool) {
        (1, false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn secret_values_never_reach_yaml() {
        let s: Secret = serde_json::from_value(json!({
            "metadata": {"name": "db", "annotations": {
                "kubectl.kubernetes.io/last-applied-configuration": "{\"data\":{\"password\":\"aHVudGVyMg==\"}}",
                "keep": "me"
            }},
            "type": "Opaque",
            "data": {"password": "aHVudGVyMg=="},
            "stringData": {"token": "s3cr3t"}
        }))
        .unwrap();
        let v = masked(&s);
        let text = v.to_string();
        assert!(!text.contains("aHVudGVyMg"), "{text}");
        assert!(!text.contains("hunter2"));
        assert!(!text.contains("s3cr3t"));
        assert_eq!(v["data"]["password"], "<hidden: 7 bytes>");
        assert_eq!(v["data"]["token"], "<hidden: 6 bytes>");
        assert_eq!(v["metadata"]["annotations"]["keep"], "me");
        assert!(v.get("stringData").is_none());
    }

    #[test]
    fn pvc_row() {
        let p = PvcRow::new(Arc::new(
            serde_json::from_value(json!({
                "metadata": {"name": "data"},
                "spec": {"accessModes": ["ReadWriteOnce", "ReadOnlyMany"], "storageClassName": "standard"},
                "status": {"phase": "Bound", "capacity": {"storage": "10Gi"}}
            }))
            .unwrap(),
        ));
        assert_eq!(p.modes, "RWO,ROX");
        assert_eq!(p.capacity, "10Gi");
        let empty = PvcRow::new(Arc::new(
            serde_json::from_value(json!({"metadata": {}})).unwrap(),
        ));
        assert_eq!(empty.cell(3).to_string(), "—");
    }
}
