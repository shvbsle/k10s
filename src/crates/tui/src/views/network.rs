//! Services and ingresses.

use std::sync::Arc;

use crossterm::event::{KeyCode, KeyEvent};
use k8s_openapi::api::core::v1::Service;
use k8s_openapi::api::networking::v1::Ingress;
use k8s_openapi::apimachinery::pkg::apis::meta::v1::Time;
use kube::ResourceExt;
use kube::api::Api;
use ratatui::layout::Constraint::{Fill, Length, Max};
use ratatui::text::Line;

use crate::k8s::watch;
use crate::theme;
use crate::view::{Action, Ctx, Hint};
use crate::views::resource::Kind;
use crate::views::workloads::{age_cell, age_key, labels, open_pods, text_cell, uid};
use crate::widgets::table::{Column, Row, SortKey, col, ns_col};

pub struct ServiceRow {
    obj: Arc<Service>,
    uid: String,
    name: String,
    namespace: String,
    type_: String,
    cluster_ip: String,
    external_ip: String,
    ports: String,
    selector: Option<String>,
    created: Option<Time>,
}

impl ServiceRow {
    pub fn new(obj: Arc<Service>) -> Self {
        let spec = obj.spec.as_ref();
        let ingress = obj
            .status
            .as_ref()
            .and_then(|s| s.load_balancer.as_ref())
            .and_then(|lb| lb.ingress.as_ref());
        let mut external: Vec<String> = ingress
            .iter()
            .flat_map(|i| i.iter())
            .filter_map(|i| i.ip.clone().or_else(|| i.hostname.clone()))
            .collect();
        external.extend(
            spec.and_then(|s| s.external_ips.clone())
                .unwrap_or_default(),
        );
        if let Some(n) = spec.and_then(|s| s.external_name.clone()) {
            external.push(n);
        }
        let ports = spec
            .and_then(|s| s.ports.as_ref())
            .iter()
            .flat_map(|p| p.iter())
            .map(|p| {
                let proto = p.protocol.as_deref().unwrap_or("TCP");
                match p.node_port {
                    Some(np) => format!("{}:{np}/{proto}", p.port),
                    None => format!("{}/{proto}", p.port),
                }
            })
            .collect::<Vec<_>>()
            .join(",");
        Self {
            uid: uid(&*obj),
            name: obj.name_any(),
            namespace: obj.namespace().unwrap_or_default(),
            type_: spec
                .and_then(|s| s.type_.clone())
                .unwrap_or_else(|| "ClusterIP".into()),
            cluster_ip: spec.and_then(|s| s.cluster_ip.clone()).unwrap_or_default(),
            external_ip: external.join(","),
            ports,
            selector: labels(spec.and_then(|s| s.selector.as_ref())),
            created: obj.metadata.creation_timestamp.clone(),
            obj,
        }
    }
}

const SVC_COLUMNS: &[Column] = &[
    ns_col(),
    col("NAME", Fill(1)),
    col("TYPE", Length(12)),
    col("CLUSTER-IP", Length(15)),
    col("EXTERNAL-IP", Max(20)),
    col("PORTS", Max(24)),
    col("SELECTOR", Fill(1)),
    col("AGE", Length(6)),
];

impl Row for ServiceRow {
    fn columns() -> &'static [Column] {
        SVC_COLUMNS
    }

    fn drop_order() -> &'static [usize] {
        // SELECTOR, EXTERNAL-IP, AGE, NAMESPACE
        &[6, 4, 7, 0]
    }

    fn id(&self) -> &str {
        &self.uid
    }

    fn cell(&self, col: usize) -> Line<'_> {
        match col {
            0 => Line::styled(&*self.namespace, theme::dim()),
            1 => Line::raw(&*self.name),
            2 => Line::styled(&*self.type_, theme::dim()),
            3 => text_cell(&self.cluster_ip),
            4 => text_cell(&self.external_ip),
            5 => text_cell(&self.ports),
            6 => text_cell(self.selector.as_deref().unwrap_or_default()),
            7 => age_cell(self.created.as_ref()),
            _ => Line::default(),
        }
    }

    fn sort_key(&self, col: usize) -> SortKey<'_> {
        match col {
            0 => SortKey::Str(&self.namespace),
            1 => SortKey::Str(&self.name),
            2 => SortKey::Str(&self.type_),
            3 => SortKey::Str(&self.cluster_ip),
            4 => SortKey::Str(&self.external_ip),
            5 => SortKey::Str(&self.ports),
            6 => SortKey::Str(self.selector.as_deref().unwrap_or_default()),
            _ => age_key(self.created.as_ref()),
        }
    }
}

pub struct ServicesKind;

impl Kind for ServicesKind {
    type K = Service;
    type Row = ServiceRow;

    fn title(&self) -> String {
        "services".into()
    }

    fn api(&self, client: &kube::Client, ns: Option<&str>) -> Api<Service> {
        watch::api(client, ns)
    }

    fn rows(&self, objs: Vec<Arc<Service>>) -> Vec<ServiceRow> {
        objs.into_iter().map(ServiceRow::new).collect()
    }

    fn object<'a>(&self, row: &'a ServiceRow) -> &'a Arc<Service> {
        &row.obj
    }

    fn sort(&self) -> (usize, bool) {
        (1, false)
    }

    fn hints(&self) -> Vec<Hint> {
        vec![("⏎", "pods")]
    }

    fn on_key(&self, row: &ServiceRow, key: KeyEvent, ctx: &Ctx) -> Option<Action> {
        (key.code == KeyCode::Enter)
            .then(|| open_pods(&row.namespace, row.selector.clone(), row.name.clone(), ctx))
    }
}

pub struct IngressRow {
    obj: Arc<Ingress>,
    uid: String,
    name: String,
    namespace: String,
    class: String,
    hosts: String,
    address: String,
    ports: &'static str,
    created: Option<Time>,
}

impl IngressRow {
    pub fn new(obj: Arc<Ingress>) -> Self {
        let spec = obj.spec.as_ref();
        let hosts: Vec<&str> = spec
            .and_then(|s| s.rules.as_ref())
            .iter()
            .flat_map(|r| r.iter())
            .filter_map(|r| r.host.as_deref())
            .collect();
        let address: Vec<String> = obj
            .status
            .as_ref()
            .and_then(|s| s.load_balancer.as_ref())
            .and_then(|lb| lb.ingress.as_ref())
            .iter()
            .flat_map(|i| i.iter())
            .filter_map(|i| i.ip.clone().or_else(|| i.hostname.clone()))
            .collect();
        let tls = spec
            .and_then(|s| s.tls.as_ref())
            .is_some_and(|t| !t.is_empty());
        Self {
            uid: uid(&*obj),
            name: obj.name_any(),
            namespace: obj.namespace().unwrap_or_default(),
            class: spec
                .and_then(|s| s.ingress_class_name.clone())
                .unwrap_or_default(),
            hosts: if hosts.is_empty() {
                "*".into()
            } else {
                hosts.join(",")
            },
            address: address.join(","),
            ports: if tls { "80, 443" } else { "80" },
            created: obj.metadata.creation_timestamp.clone(),
            obj,
        }
    }
}

const ING_COLUMNS: &[Column] = &[
    ns_col(),
    col("NAME", Max(32)),
    col("CLASS", Max(16)),
    col("HOSTS", Fill(1)),
    col("ADDRESS", Max(24)),
    col("PORTS", Length(7)),
    col("AGE", Length(6)),
];

impl Row for IngressRow {
    fn columns() -> &'static [Column] {
        ING_COLUMNS
    }

    fn drop_order() -> &'static [usize] {
        // ADDRESS, CLASS, NAMESPACE
        &[4, 2, 0]
    }

    fn id(&self) -> &str {
        &self.uid
    }

    fn cell(&self, col: usize) -> Line<'_> {
        match col {
            0 => Line::styled(&*self.namespace, theme::dim()),
            1 => Line::raw(&*self.name),
            2 => text_cell(&self.class),
            3 => Line::raw(&*self.hosts),
            4 => text_cell(&self.address),
            5 => Line::styled(self.ports, theme::dim()),
            6 => age_cell(self.created.as_ref()),
            _ => Line::default(),
        }
    }

    fn sort_key(&self, col: usize) -> SortKey<'_> {
        match col {
            0 => SortKey::Str(&self.namespace),
            1 => SortKey::Str(&self.name),
            2 => SortKey::Str(&self.class),
            3 => SortKey::Str(&self.hosts),
            4 => SortKey::Str(&self.address),
            5 => SortKey::Str(self.ports),
            _ => age_key(self.created.as_ref()),
        }
    }
}

pub struct IngressesKind;

impl Kind for IngressesKind {
    type K = Ingress;
    type Row = IngressRow;

    fn title(&self) -> String {
        "ingresses".into()
    }

    fn api(&self, client: &kube::Client, ns: Option<&str>) -> Api<Ingress> {
        watch::api(client, ns)
    }

    fn rows(&self, objs: Vec<Arc<Ingress>>) -> Vec<IngressRow> {
        objs.into_iter().map(IngressRow::new).collect()
    }

    fn object<'a>(&self, row: &'a IngressRow) -> &'a Arc<Ingress> {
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
    fn service_row() {
        let s = ServiceRow::new(Arc::new(
            serde_json::from_value(json!({
                "metadata": {"name": "inference", "namespace": "ml"},
                "spec": {"type": "LoadBalancer", "clusterIP": "10.0.0.1",
                         "ports": [{"port": 80, "nodePort": 30080}, {"port": 53, "protocol": "UDP"}],
                         "selector": {"app": "inference", "tier": "web"}},
                "status": {"loadBalancer": {"ingress": [{"hostname": "lb.example.com"}]}}
            }))
            .unwrap(),
        ));
        assert_eq!(s.ports, "80:30080/TCP,53/UDP");
        assert_eq!(s.external_ip, "lb.example.com");
        assert_eq!(s.selector.as_deref(), Some("app=inference,tier=web"));
        let empty = ServiceRow::new(Arc::new(
            serde_json::from_value(json!({"metadata": {}})).unwrap(),
        ));
        assert_eq!(empty.selector, None);
        assert_eq!(empty.cell(4).to_string(), "—");
    }

    #[test]
    fn ingress_row() {
        let i = IngressRow::new(Arc::new(
            serde_json::from_value(json!({
                "metadata": {"name": "web"},
                "spec": {"ingressClassName": "nginx", "tls": [{"hosts": ["a.io"]}],
                         "rules": [{"host": "a.io"}, {"host": "b.io"}]}
            }))
            .unwrap(),
        ));
        assert_eq!(i.hosts, "a.io,b.io");
        assert_eq!(i.ports, "80, 443");
        assert_eq!(i.class, "nginx");
    }
}
