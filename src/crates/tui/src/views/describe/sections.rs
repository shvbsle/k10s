//! Pure builders: an API object in, styled describe lines out.
//!
//! Known kinds are deserialized into their k8s-openapi types; anything
//! else (or a typed parse failure) falls back to metadata + a YAML tree.

use std::collections::BTreeMap;

use k8s_openapi::api::apps::v1::{DaemonSet, Deployment, ReplicaSet, StatefulSet};
use k8s_openapi::api::batch::v1::Job;
use k8s_openapi::api::core::v1::{
    Container, ContainerState, ContainerStatus, Namespace, Node, Pod, PodTemplateSpec, Service,
    Toleration, Volume,
};
use k8s_openapi::apimachinery::pkg::api::resource::Quantity;
use k8s_openapi::apimachinery::pkg::apis::meta::v1::{LabelSelector, ObjectMeta, Time};
use k8s_openapi::apimachinery::pkg::util::intstr::IntOrString;
use ratatui::text::{Line, Span};
use serde::de::DeserializeOwned;
use serde_json::Value;

use super::doc::{Doc, bad, dim, gpu, none, ok, opt, v, warn};
use crate::k8s::gpu::{self as accel, ACCEL_RESOURCES};
use crate::k8s::{format, pod as podfmt, quantity};
use crate::views::yaml::highlight;

/// Describe lines for an object of `kind` (`Pod`, `Node`, ...).
pub fn build(kind: &str, value: &Value) -> Vec<Line<'static>> {
    let mut d = Doc::default();
    let typed = match kind {
        "Pod" => parse(value).map(|o| pod(&mut d, &o)),
        "Node" => parse(value).map(|o| node(&mut d, &o)),
        "Deployment" => parse(value).map(|o| deployment(&mut d, &o)),
        "StatefulSet" => parse(value).map(|o| statefulset(&mut d, &o)),
        "DaemonSet" => parse(value).map(|o| daemonset(&mut d, &o)),
        "ReplicaSet" => parse(value).map(|o| replicaset(&mut d, &o)),
        "Job" => parse(value).map(|o| job(&mut d, &o)),
        "Service" => parse(value).map(|o| service(&mut d, &o)),
        "Namespace" => parse(value).map(|o| namespace(&mut d, &o)),
        _ => None,
    };
    if typed.is_none() {
        d = Doc::default();
        generic(&mut d, kind, value);
    }
    d.finish()
}

fn parse<T: DeserializeOwned>(v: &Value) -> Option<T> {
    serde_json::from_value(v.clone()).ok()
}

// ---------------------------------------------------------------- common

/// Name, namespace, age, controller. Kind fns add their own top-level
/// fields right after, so the whole header shares one key column.
fn header(d: &mut Doc, m: &ObjectMeta) {
    d.kv("Name", opt(m.name.clone()));
    if let Some(ns) = &m.namespace {
        d.kv("Namespace", v(ns));
    }
    d.kv("Created", when(m.creation_timestamp.as_ref()));
    if let Some(ts) = &m.deletion_timestamp {
        d.kv("Deleting", warn(format!("since {}", stamp(ts))));
    }
    for o in m.owner_references.iter().flatten() {
        let key = if o.controller == Some(true) {
            "Controlled By"
        } else {
            "Owner"
        };
        d.kv(key, v(format!("{}/{}", o.kind, o.name)));
    }
}

/// Labels and annotations, each a section of aligned `key value` rows.
fn labels(d: &mut Doc, m: &ObjectMeta) {
    map_section(d, "Labels", m.labels.as_ref());
    let mut ann = m.annotations.clone().unwrap_or_default();
    // kubectl hides this too: it is the whole object again.
    ann.remove("kubectl.kubernetes.io/last-applied-configuration");
    map_section(d, "Annotations", Some(&ann));
}

fn map_section(d: &mut Doc, title: &str, map: Option<&BTreeMap<String, String>>) {
    let Some(map) = map.filter(|m| !m.is_empty()) else {
        return;
    };
    d.section(title);
    for (k, val) in map {
        d.kv(k, v(val.replace('\n', " ")));
    }
}

fn stamp(t: &Time) -> String {
    t.0.strftime("%Y-%m-%d %H:%M:%S").to_string()
}

/// `2026-12-15 02:33:34  (7m ago)`.
fn when(t: Option<&Time>) -> Span<'static> {
    match t {
        Some(t) => v(format!("{}  ({} ago)", stamp(t), format::age(Some(t)))),
        None => none(),
    }
}

fn int_or_str(x: &IntOrString) -> String {
    match x {
        IntOrString::Int(i) => i.to_string(),
        IntOrString::String(s) => s.clone(),
    }
}

fn is_accel(resource: &str) -> bool {
    ACCEL_RESOURCES.iter().any(|(k, _)| *k == resource) || resource.ends_with("/gpu")
}

/// `cpu 250m  memory 128Mi  nvidia.com/gpu 1`, accelerators in amber.
fn resources(map: Option<&BTreeMap<String, Quantity>>) -> Vec<Span<'static>> {
    let Some(map) = map.filter(|m| !m.is_empty()) else {
        return vec![none()];
    };
    let mut out = Vec::new();
    for (k, q) in map {
        if !out.is_empty() {
            out.push(Span::raw("  "));
        }
        out.push(dim(format!("{k} ")));
        out.push(if is_accel(k) { gpu(&q.0) } else { v(&q.0) });
    }
    out
}

fn selector(s: &LabelSelector) -> String {
    let mut parts: Vec<String> = s
        .match_labels
        .iter()
        .flatten()
        .map(|(k, v)| format!("{k}={v}"))
        .collect();
    for e in s.match_expressions.iter().flatten() {
        let vals = e.values.as_deref().unwrap_or_default().join(",");
        parts.push(format!("{} {} ({vals})", e.key, e.operator));
    }
    if parts.is_empty() {
        "<all>".into()
    } else {
        parts.join(",")
    }
}

fn map_inline(m: Option<&BTreeMap<String, String>>) -> Span<'static> {
    let s: Vec<String> = m
        .iter()
        .flat_map(|m| m.iter())
        .map(|(k, v)| format!("{k}={v}"))
        .collect();
    opt(Some(s.join(",")))
}

fn toleration(t: &Toleration) -> Span<'static> {
    let mut s = t.key.clone().unwrap_or_default();
    if let Some(val) = t.value.as_deref().filter(|v| !v.is_empty()) {
        s += &format!("={val}");
    }
    if let Some(e) = &t.effect {
        s += &format!(":{e}");
    }
    if t.operator.as_deref() == Some("Exists") {
        s += " op=Exists";
    }
    if let Some(secs) = t.toleration_seconds {
        s += &format!(" for {secs}s");
    }
    if s.is_empty() || s.starts_with(' ') {
        s = format!("<all>{s}");
    }
    if t.key.as_deref().is_some_and(is_accel) {
        gpu(s)
    } else {
        v(s)
    }
}

/// A condition row from any kind's condition type.
struct Cond<'a> {
    type_: &'a str,
    status: &'a str,
    reason: Option<&'a str>,
    message: Option<&'a str>,
}

/// Condition `type`/`status` are `String` on some kinds, `Option` on others.
trait Text {
    fn text(&self) -> &str;
}

impl Text for String {
    fn text(&self) -> &str {
        self
    }
}

impl Text for Option<String> {
    fn text(&self) -> &str {
        self.as_deref().unwrap_or_default()
    }
}

macro_rules! conds {
    ($list:expr) => {
        $list
            .into_iter()
            .flatten()
            .map(|c| Cond {
                type_: c.type_.text(),
                status: c.status.text(),
                reason: c.reason.as_deref(),
                message: c.message.as_deref(),
            })
            .collect::<Vec<_>>()
    };
}

/// Condition types where `True` is the unhealthy state.
fn true_is_bad(type_: &str) -> bool {
    type_.ends_with("Pressure")
        || matches!(
            type_,
            "NetworkUnavailable" | "ReplicaFailure" | "Failed" | "FailureTarget" | "Stalled"
        )
}

fn conditions(d: &mut Doc, conds: Vec<Cond>) {
    if conds.is_empty() {
        return;
    }
    d.section("Conditions");
    let rows = conds
        .into_iter()
        .map(|c| {
            let healthy = match c.status {
                "True" => !true_is_bad(c.type_),
                "False" => true_is_bad(c.type_),
                _ => false,
            };
            let status = match (healthy, c.status) {
                (true, s) => ok(s),
                (false, s @ ("True" | "False")) => bad(s),
                (false, s) => warn(s),
            };
            let name = if healthy { v(c.type_) } else { bad(c.type_) };
            let msg = c.message.unwrap_or_default().replace('\n', " ");
            vec![name, status, opt(c.reason), dim(msg)]
        })
        .collect();
    d.table(&["TYPE", "STATUS", "REASON", "MESSAGE"], rows);
}

// ---------------------------------------------------------------- pods

fn health_span(status: String) -> Span<'static> {
    match podfmt::health(&status) {
        podfmt::Health::Ok => ok(status),
        podfmt::Health::Pending => warn(status),
        podfmt::Health::Bad => bad(status),
    }
}

fn pod(d: &mut Doc, p: &Pod) {
    header(d, &p.metadata);
    let spec = p.spec.as_ref();
    let st = p.status.as_ref();
    d.kv("Status", health_span(podfmt::status(p)));
    if let Some(r) = st.and_then(|s| s.reason.as_deref()) {
        d.kv("Reason", bad(r));
    }
    if let Some(m) = st.and_then(|s| s.message.as_deref()) {
        d.kv("Message", v(m.replace('\n', " ")));
    }
    let node = spec.and_then(|s| s.node_name.clone());
    let host = st.and_then(|s| s.host_ip.clone());
    d.kv(
        "Node",
        match (node, host) {
            (Some(n), Some(h)) => v(format!("{n} ({h})")),
            (Some(n), None) => v(n),
            _ => none(),
        },
    );
    if let Some(n) = st.and_then(|s| s.nominated_node_name.as_deref()) {
        d.kv("Nominated Node", v(n));
    }
    d.kv("Started", when(st.and_then(|s| s.start_time.as_ref())));
    let ips: Vec<String> = st
        .and_then(|s| s.pod_ips.as_ref())
        .into_iter()
        .flatten()
        .map(|ip| ip.ip.clone())
        .collect();
    d.kv("IPs", opt(Some(ips.join(", "))));
    d.kv("QoS Class", opt(st.and_then(|s| s.qos_class.clone())));
    let prio = spec.and_then(|s| s.priority).map(|p| p.to_string());
    let class = spec.and_then(|s| s.priority_class_name.as_deref());
    d.kv(
        "Priority",
        opt(prio.map(|p| match class {
            Some(c) => format!("{p} ({c})"),
            None => p,
        })),
    );
    d.kv(
        "Service Account",
        opt(spec.and_then(|s| s.service_account_name.clone())),
    );
    if let Some(rc) = spec.and_then(|s| s.runtime_class_name.as_deref()) {
        d.kv("Runtime Class", v(rc));
    }
    let gpus = accel::pod_requests(p).gpus;
    if gpus > 0 {
        d.kv("GPUs", gpu(gpus.to_string()));
    }
    labels(d, &p.metadata);
    conditions(d, conds!(st.and_then(|s| s.conditions.as_ref())));

    let Some(spec) = spec else { return };
    if let Some(inits) = spec.init_containers.as_ref().filter(|c| !c.is_empty()) {
        d.section("Init Containers");
        for c in inits {
            let role = if c.restart_policy.as_deref() == Some("Always") {
                "sidecar"
            } else {
                "init"
            };
            let cs = status_of(st.and_then(|s| s.init_container_statuses.as_ref()), &c.name);
            container(d, c, cs, Some(role));
        }
    }
    d.section("Containers");
    for c in &spec.containers {
        let cs = status_of(st.and_then(|s| s.container_statuses.as_ref()), &c.name);
        container(d, c, cs, None);
    }
    volumes(d, spec.volumes.as_deref().unwrap_or_default());
    d.section("Scheduling");
    d.kv("Node Selector", map_inline(spec.node_selector.as_ref()));
    d.kv_list(
        "Tolerations",
        spec.tolerations.iter().flatten().map(toleration).collect(),
    );
    if spec.affinity.is_some() {
        d.kv("Affinity", v("set (see yaml)"));
    }
}

fn status_of<'a>(
    list: Option<&'a Vec<ContainerStatus>>,
    name: &str,
) -> Option<&'a ContainerStatus> {
    list?.iter().find(|c| c.name == name)
}

fn container(d: &mut Doc, c: &Container, cs: Option<&ContainerStatus>, role: Option<&str>) {
    let mut title = vec![Span::styled(
        c.name.clone(),
        crate::theme::bold(crate::theme::FG),
    )];
    if let Some(r) = role {
        title.push(dim(format!(" ({r})")));
    }
    d.sub(title);
    d.kv("Image", opt(c.image.clone()));
    let cmd: Vec<&str> = c
        .command
        .iter()
        .chain(c.args.iter())
        .flatten()
        .map(String::as_str)
        .collect();
    if !cmd.is_empty() {
        d.kv("Command", v(cmd.join(" ").replace('\n', " ")));
    }
    let ports: Vec<String> = c
        .ports
        .iter()
        .flatten()
        .map(|p| {
            let proto = p.protocol.as_deref().unwrap_or("TCP");
            match &p.name {
                Some(n) => format!("{}/{proto} ({n})", p.container_port),
                None => format!("{}/{proto}", p.container_port),
            }
        })
        .collect();
    d.kv("Ports", opt(Some(ports.join(", "))));
    match cs {
        Some(cs) => {
            d.kvs("State", state(cs.state.as_ref()));
            if let Some(last) = cs.last_state.as_ref().filter(|s| has_state(s)) {
                d.kvs("Last State", state(Some(last)));
            }
            d.kv("Ready", if cs.ready { ok("True") } else { bad("False") });
            d.kv(
                "Restarts",
                match cs.restart_count {
                    0 => v("0"),
                    n => warn(n.to_string()),
                },
            );
        }
        None => d.kv("State", none()),
    }
    let res = c.resources.as_ref();
    d.kvs("Requests", resources(res.and_then(|r| r.requests.as_ref())));
    d.kvs("Limits", resources(res.and_then(|r| r.limits.as_ref())));
    let env = c.env.as_ref().map_or(0, Vec::len);
    let from = c.env_from.as_ref().map_or(0, Vec::len);
    d.kv(
        "Env",
        match from {
            0 => v(format!("{env} vars")),
            f => v(format!("{env} vars, {f} from sources")),
        },
    );
    d.kv_list(
        "Mounts",
        c.volume_mounts
            .iter()
            .flatten()
            .map(|m| {
                let ro = if m.read_only == Some(true) {
                    " (ro)"
                } else {
                    ""
                };
                v(format!("{} ← {}{ro}", m.mount_path, m.name))
            })
            .collect(),
    );
}

fn has_state(s: &ContainerState) -> bool {
    s.running.is_some() || s.waiting.is_some() || s.terminated.is_some()
}

/// `Waiting CrashLoopBackOff`, `Terminated Error exit 1 ...`, `Running since ...`.
fn state(s: Option<&ContainerState>) -> Vec<Span<'static>> {
    let Some(s) = s else { return vec![none()] };
    if let Some(w) = &s.waiting {
        let reason = w.reason.clone().unwrap_or_else(|| "Waiting".into());
        let mut out = vec![v("Waiting  "), health_span(reason)];
        if let Some(m) = &w.message {
            out.push(dim(format!("  {}", m.replace('\n', " "))));
        }
        return out;
    }
    if let Some(t) = &s.terminated {
        let reason = t.reason.clone().unwrap_or_default();
        let failed = t.exit_code != 0 || reason == "OOMKilled";
        let style = if failed { bad } else { ok };
        let mut out = vec![
            v("Terminated  "),
            style(reason),
            style(format!("  exit {}", t.exit_code)),
        ];
        if let Some(sig) = t.signal.filter(|s| *s != 0) {
            out.push(bad(format!("  signal {sig}")));
        }
        if let (Some(a), Some(b)) = (&t.started_at, &t.finished_at) {
            out.push(dim(format!(
                "  ran {} · finished {} ago",
                format::duration(b.0.as_second() - a.0.as_second()),
                format::age(Some(b))
            )));
        }
        if let Some(m) = &t.message {
            out.push(dim(format!("  {}", m.replace('\n', " "))));
        }
        return out;
    }
    match &s.running {
        Some(r) => vec![
            ok("Running"),
            dim(format!(
                "  since {}",
                r.started_at.as_ref().map(stamp).unwrap_or_default()
            )),
        ],
        None => vec![none()],
    }
}

/// `name  configMap kube-root-ca.crt`: the volume source's kind plus its
/// most telling field. Read off the JSON so every source type works.
fn volumes(d: &mut Doc, vols: &[Volume]) {
    if vols.is_empty() {
        return;
    }
    d.section("Volumes");
    for vol in vols {
        let json = serde_json::to_value(vol).unwrap_or_default();
        let source = json
            .as_object()
            .and_then(|o| o.iter().find(|(k, _)| *k != "name"));
        let Some((kind, src)) = source else {
            d.kv(&vol.name, none());
            continue;
        };
        let detail = [
            "claimName",
            "name",
            "secretName",
            "path",
            "server",
            "driver",
        ]
        .iter()
        .find_map(|k| src.get(k).and_then(Value::as_str))
        .unwrap_or_default();
        d.kvs(&vol.name, vec![dim(format!("{kind} ")), v(detail)]);
    }
}

// ---------------------------------------------------------------- nodes

fn node(d: &mut Doc, n: &Node) {
    header(d, &n.metadata);
    let st = n.status.as_ref();
    let spec = n.spec.as_ref();
    let ready = st
        .and_then(|s| s.conditions.as_ref())
        .and_then(|c| c.iter().find(|c| c.type_ == "Ready"))
        .map(|c| c.status.as_str());
    d.kv(
        "Status",
        if ready == Some("True") {
            ok("Ready")
        } else {
            bad("NotReady")
        },
    );
    let cordoned = spec.and_then(|s| s.unschedulable) == Some(true);
    d.kv(
        "Schedulable",
        if cordoned {
            bad("No (cordoned)")
        } else {
            ok("Yes")
        },
    );
    let roles: Vec<&str> = n
        .metadata
        .labels
        .iter()
        .flatten()
        .filter_map(|(k, _)| k.strip_prefix("node-role.kubernetes.io/"))
        .collect();
    d.kv("Roles", opt(Some(roles.join(","))));
    d.kv("Instance Type", opt(accel::instance_type(n)));
    d.kv("Zone", opt(accel::label(n, accel::LABEL_ZONE)));
    if let Some((kind, count)) = accel::node_accel(n) {
        let model = accel::gpu_model(n)
            .map(|m| format!(" × {m}"))
            .unwrap_or_default();
        d.kv(
            "Accelerators",
            gpu(format!("{count} {}{model}", kind.label())),
        );
    }
    d.kv("Pod CIDR", opt(spec.and_then(|s| s.pod_cidr.clone())));
    d.kv("Provider ID", opt(spec.and_then(|s| s.provider_id.clone())));
    labels(d, &n.metadata);

    d.section("Addresses");
    for a in st.and_then(|s| s.addresses.as_ref()).into_iter().flatten() {
        d.kv(&a.type_, v(&a.address));
    }
    d.section("Taints");
    let taints: Vec<Span> = spec
        .and_then(|s| s.taints.as_ref())
        .into_iter()
        .flatten()
        .map(|t| {
            let val = t
                .value
                .as_deref()
                .map(|v| format!("={v}"))
                .unwrap_or_default();
            let s = format!("{}{val}:{}", t.key, t.effect);
            if is_accel(&t.key) { gpu(s) } else { warn(s) }
        })
        .collect();
    if taints.is_empty() {
        d.line(vec![none()]);
    }
    for t in taints {
        d.line(vec![t]);
    }
    conditions(d, conds!(st.and_then(|s| s.conditions.as_ref())));

    d.section("Resources");
    let cap = st.and_then(|s| s.capacity.as_ref());
    let alloc = st.and_then(|s| s.allocatable.as_ref());
    let keys: std::collections::BTreeSet<&String> = cap
        .iter()
        .chain(alloc.iter())
        .flat_map(|m| m.keys())
        .collect();
    let rows = keys
        .into_iter()
        .map(|k| {
            let fmt = |m: Option<&BTreeMap<String, Quantity>>| match m.and_then(|m| m.get(k)) {
                Some(q) => node_qty(k, q),
                None => "—".into(),
            };
            let paint = if is_accel(k) { gpu } else { v };
            vec![paint(k.clone()), paint(fmt(cap)), paint(fmt(alloc))]
        })
        .collect();
    d.table(&["RESOURCE", "CAPACITY", "ALLOCATABLE"], rows);

    if let Some(i) = st.and_then(|s| s.node_info.as_ref()) {
        d.section("System Info");
        d.kv("OS Image", v(&i.os_image));
        d.kv("Kernel", v(&i.kernel_version));
        d.kv("Architecture", v(&i.architecture));
        d.kv("Container Runtime", v(&i.container_runtime_version));
        d.kv("Kubelet", v(&i.kubelet_version));
        d.kv("Machine ID", dim(&i.machine_id));
    }
}

/// Byte quantities humanized (`61.8Gi`), the rest as written.
fn node_qty(resource: &str, q: &Quantity) -> String {
    let bytes = resource == "memory"
        || resource == "ephemeral-storage"
        || resource.starts_with("hugepages-");
    if bytes {
        format::bytes(quantity::parse(q))
    } else {
        q.0.clone()
    }
}

// ---------------------------------------------------------------- workloads

/// `3 desired · 3 ready · 3 updated · 3 available`, short counts red.
fn replicas(desired: i32, counts: &[(&str, Option<i32>)]) -> Vec<Span<'static>> {
    let mut out = vec![v(format!("{desired} desired"))];
    for (label, n) in counts {
        let n = n.unwrap_or(0);
        out.push(dim(" · "));
        let s = format!("{n} {label}");
        out.push(if n < desired { bad(s) } else { v(s) });
    }
    out
}

fn template(d: &mut Doc, t: &PodTemplateSpec) {
    d.section("Pod Template");
    if let Some(m) = &t.metadata {
        d.kv("Labels", map_inline(m.labels.as_ref()));
    }
    let Some(spec) = &t.spec else { return };
    d.kv("Service Account", opt(spec.service_account_name.clone()));
    d.kv("Node Selector", map_inline(spec.node_selector.as_ref()));
    d.kv_list(
        "Tolerations",
        spec.tolerations.iter().flatten().map(toleration).collect(),
    );
    let inits = spec.init_containers.iter().flatten().map(|c| (c, true));
    for (c, init) in inits.chain(spec.containers.iter().map(|c| (c, false))) {
        let mut title = vec![Span::styled(
            c.name.clone(),
            crate::theme::bold(crate::theme::FG),
        )];
        if init {
            title.push(dim(" (init)"));
        }
        d.sub(title);
        d.kv("Image", opt(c.image.clone()));
        let res = c.resources.as_ref();
        d.kvs("Requests", resources(res.and_then(|r| r.requests.as_ref())));
        d.kvs("Limits", resources(res.and_then(|r| r.limits.as_ref())));
    }
    if let Some(vols) = spec.volumes.as_deref() {
        volumes(d, vols);
    }
}

fn strategy(
    type_: Option<&str>,
    surge: Option<&IntOrString>,
    unavail: Option<&IntOrString>,
) -> Span<'static> {
    let mut s = type_.unwrap_or("—").to_string();
    if let Some(x) = surge {
        s += &format!("  max surge {}", int_or_str(x));
    }
    if let Some(x) = unavail {
        s += &format!("  max unavailable {}", int_or_str(x));
    }
    v(s)
}

fn deployment(d: &mut Doc, o: &Deployment) {
    header(d, &o.metadata);
    let st = o.status.as_ref();
    let spec = &o.spec;
    let want = spec.replicas.unwrap_or(1);
    d.kvs(
        "Replicas",
        replicas(
            want,
            &[
                ("ready", st.and_then(|s| s.ready_replicas)),
                ("updated", st.and_then(|s| s.updated_replicas)),
                ("available", st.and_then(|s| s.available_replicas)),
            ],
        ),
    );
    let ru = spec
        .strategy
        .as_ref()
        .and_then(|s| s.rolling_update.as_ref());
    d.kv(
        "Strategy",
        strategy(
            spec.strategy.as_ref().and_then(|s| s.type_.as_deref()),
            ru.and_then(|r| r.max_surge.as_ref()),
            ru.and_then(|r| r.max_unavailable.as_ref()),
        ),
    );
    d.kv("Selector", v(selector(&spec.selector)));
    if spec.paused == Some(true) {
        d.kv("Paused", warn("true"));
    }
    labels(d, &o.metadata);
    conditions(d, conds!(st.and_then(|s| s.conditions.as_ref())));
    template(d, &spec.template);
}

fn statefulset(d: &mut Doc, o: &StatefulSet) {
    header(d, &o.metadata);
    let st = o.status.as_ref();
    let spec = &o.spec;
    d.kvs(
        "Replicas",
        replicas(
            spec.replicas.unwrap_or(1),
            &[
                ("ready", st.and_then(|s| s.ready_replicas)),
                ("updated", st.and_then(|s| s.updated_replicas)),
                ("available", st.and_then(|s| s.available_replicas)),
            ],
        ),
    );
    let ru = spec
        .update_strategy
        .as_ref()
        .and_then(|s| s.rolling_update.as_ref());
    d.kv(
        "Strategy",
        strategy(
            spec.update_strategy
                .as_ref()
                .and_then(|s| s.type_.as_deref()),
            None,
            ru.and_then(|r| r.max_unavailable.as_ref()),
        ),
    );
    d.kv("Selector", v(selector(&spec.selector)));
    d.kv("Service", opt(spec.service_name.clone()));
    d.kv("Pod Management", opt(spec.pod_management_policy.clone()));
    labels(d, &o.metadata);
    conditions(d, conds!(st.and_then(|s| s.conditions.as_ref())));
    template(d, &spec.template);
}

fn daemonset(d: &mut Doc, o: &DaemonSet) {
    header(d, &o.metadata);
    let st = o.status.as_ref();
    let want = st.map_or(0, |s| s.desired_number_scheduled);
    d.kvs(
        "Pods",
        replicas(
            want,
            &[
                ("scheduled", st.map(|s| s.current_number_scheduled)),
                ("ready", st.map(|s| s.number_ready)),
                ("updated", st.and_then(|s| s.updated_number_scheduled)),
                ("available", st.and_then(|s| s.number_available)),
            ],
        ),
    );
    if let Some(n) = st.map(|s| s.number_misscheduled).filter(|n| *n > 0) {
        d.kv("Misscheduled", bad(n.to_string()));
    }
    let spec = &o.spec;
    let ru = spec
        .update_strategy
        .as_ref()
        .and_then(|s| s.rolling_update.as_ref());
    d.kv(
        "Strategy",
        strategy(
            spec.update_strategy
                .as_ref()
                .and_then(|s| s.type_.as_deref()),
            ru.and_then(|r| r.max_surge.as_ref()),
            ru.and_then(|r| r.max_unavailable.as_ref()),
        ),
    );
    d.kv("Selector", v(selector(&spec.selector)));
    labels(d, &o.metadata);
    conditions(d, conds!(st.and_then(|s| s.conditions.as_ref())));
    template(d, &spec.template);
}

fn replicaset(d: &mut Doc, o: &ReplicaSet) {
    header(d, &o.metadata);
    let st = o.status.as_ref();
    let spec = &o.spec;
    d.kvs(
        "Replicas",
        replicas(
            spec.replicas.unwrap_or(1),
            &[
                ("ready", st.and_then(|s| s.ready_replicas)),
                ("available", st.and_then(|s| s.available_replicas)),
            ],
        ),
    );
    d.kv("Selector", v(selector(&spec.selector)));
    labels(d, &o.metadata);
    conditions(d, conds!(st.and_then(|s| s.conditions.as_ref())));
    if let Some(t) = o.spec.template.as_ref() {
        template(d, t);
    }
}

fn job(d: &mut Doc, o: &Job) {
    header(d, &o.metadata);
    let st = o.status.as_ref();
    let spec = o.spec.as_ref();
    let count = |n: Option<i32>| n.map_or("—".into(), |n| n.to_string());
    d.kv("Completions", v(count(spec.and_then(|s| s.completions))));
    d.kv("Parallelism", v(count(spec.and_then(|s| s.parallelism))));
    d.kv(
        "Completion Mode",
        opt(spec.and_then(|s| s.completion_mode.clone())),
    );
    d.kv(
        "Backoff Limit",
        v(count(spec.and_then(|s| s.backoff_limit))),
    );
    if spec.and_then(|s| s.suspend) == Some(true) {
        d.kv("Suspended", warn("true"));
    }
    let failed = st.and_then(|s| s.failed).unwrap_or(0);
    d.kvs(
        "Pods",
        vec![
            v(format!("{} active", st.and_then(|s| s.active).unwrap_or(0))),
            dim(" · "),
            v(format!("{} ready", st.and_then(|s| s.ready).unwrap_or(0))),
            dim(" · "),
            ok(format!(
                "{} succeeded",
                st.and_then(|s| s.succeeded).unwrap_or(0)
            )),
            dim(" · "),
            if failed > 0 {
                bad(format!("{failed} failed"))
            } else {
                v("0 failed")
            },
        ],
    );
    let start = st.and_then(|s| s.start_time.as_ref());
    let end = st.and_then(|s| s.completion_time.as_ref());
    d.kv("Started", when(start));
    if end.is_some() {
        d.kv("Completed", when(end));
    }
    if let Some(s) = start {
        let until = end.map_or_else(|| jiff::Timestamp::now().as_second(), |e| e.0.as_second());
        d.kv("Duration", v(format::duration(until - s.0.as_second())));
    }
    if let Some(s) = spec.and_then(|s| s.selector.as_ref()) {
        d.kv("Selector", v(selector(s)));
    }
    labels(d, &o.metadata);
    conditions(d, conds!(st.and_then(|s| s.conditions.as_ref())));
    if let Some(spec) = spec {
        template(d, &spec.template);
    }
}

// ---------------------------------------------------------------- others

fn service(d: &mut Doc, o: &Service) {
    header(d, &o.metadata);
    let spec = o.spec.as_ref();
    d.kv("Type", opt(spec.and_then(|s| s.type_.clone())));
    let ips = spec
        .and_then(|s| s.cluster_ips.clone())
        .or_else(|| spec.and_then(|s| s.cluster_ip.clone()).map(|ip| vec![ip]));
    d.kv("Cluster IPs", opt(ips.map(|v| v.join(", "))));
    if let Some(ext) = spec.and_then(|s| s.external_ips.as_ref()) {
        d.kv("External IPs", v(ext.join(", ")));
    }
    let lb: Vec<String> = o
        .status
        .as_ref()
        .and_then(|s| s.load_balancer.as_ref())
        .and_then(|l| l.ingress.as_ref())
        .into_iter()
        .flatten()
        .filter_map(|i| i.hostname.clone().or_else(|| i.ip.clone()))
        .collect();
    if !lb.is_empty() {
        d.kv("Load Balancer", v(lb.join(", ")));
    }
    if let Some(n) = spec.and_then(|s| s.external_name.as_deref()) {
        d.kv("External Name", v(n));
    }
    d.kv(
        "Selector",
        map_inline(spec.and_then(|s| s.selector.as_ref())),
    );
    d.kv(
        "Session Affinity",
        opt(spec.and_then(|s| s.session_affinity.clone())),
    );
    labels(d, &o.metadata);
    let ports = spec.and_then(|s| s.ports.as_ref());
    if let Some(ports) = ports.filter(|p| !p.is_empty()) {
        d.section("Ports");
        let rows = ports
            .iter()
            .map(|p| {
                vec![
                    opt(p.name.clone()),
                    v(format!(
                        "{}/{}",
                        p.port,
                        p.protocol.as_deref().unwrap_or("TCP")
                    )),
                    opt(p.target_port.as_ref().map(int_or_str)),
                    opt(p.node_port.map(|n| n.to_string())),
                ]
            })
            .collect();
        d.table(&["NAME", "PORT", "TARGET", "NODE PORT"], rows);
    }
}

fn namespace(d: &mut Doc, o: &Namespace) {
    header(d, &o.metadata);
    let phase = o.status.as_ref().and_then(|s| s.phase.clone());
    d.kv(
        "Status",
        match phase.as_deref() {
            Some("Active") => ok("Active"),
            Some(p) => warn(p),
            None => none(),
        },
    );
    labels(d, &o.metadata);
    conditions(
        d,
        conds!(o.status.as_ref().and_then(|s| s.conditions.as_ref())),
    );
}

/// Any other kind: metadata, conditions if it has them, spec/status trees.
fn generic(d: &mut Doc, kind: &str, value: &Value) {
    let meta: ObjectMeta = value.get("metadata").and_then(parse).unwrap_or_default();
    header(d, &meta);
    labels(d, &meta);
    let conds: Vec<(String, String, Option<String>, Option<String>)> = value
        .pointer("/status/conditions")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|c| {
            let s = |k: &str| c.get(k).and_then(Value::as_str).map(str::to_string);
            (
                s("type").unwrap_or_default(),
                s("status").unwrap_or_default(),
                s("reason"),
                s("message"),
            )
        })
        .collect();
    conditions(
        d,
        conds
            .iter()
            .map(|(t, s, r, m)| Cond {
                type_: t,
                status: s,
                reason: r.as_deref(),
                message: m.as_deref(),
            })
            .collect(),
    );
    if kind == "Secret" {
        // Never print secret values, only how big they are (like kubectl).
        if let Some(data) = value.get("data").and_then(Value::as_object) {
            d.section("Data");
            for (k, val) in data {
                let b64 = val.as_str().unwrap_or_default();
                // Views hand describe the masked secret (`config::masked`),
                // whose values already say their size.
                let size = match b64
                    .strip_prefix("<hidden: ")
                    .and_then(|s| s.strip_suffix('>'))
                {
                    Some(size) => size.to_string(),
                    None => {
                        let n = (b64.len() / 4 * 3).saturating_sub(b64.matches('=').count().min(2));
                        format!("{n} bytes")
                    }
                };
                d.kv(k, v(size));
            }
        }
    }
    // Kinds without spec/status keep their fields at the top level
    // (Event reason/message, StorageClass provisioner, ...).
    const SKIP: [&str; 6] = ["apiVersion", "kind", "metadata", "spec", "status", "data"];
    let rest: serde_json::Map<String, Value> = value
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(k, v)| !SKIP.contains(&k.as_str()) && !v.is_null())
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    if !rest.is_empty() {
        d.section("Fields");
        let yaml = serde_yaml_ng::to_string(&rest).unwrap_or_default();
        for l in yaml.lines() {
            d.line(highlight(l).spans);
        }
    }
    for (key, title) in [("spec", "Spec"), ("status", "Status"), ("data", "Data")] {
        if kind == "Secret" && key == "data" {
            continue;
        }
        let Some(val) = value.get(key).filter(|v| !v.is_null()) else {
            continue;
        };
        d.section(title);
        let yaml = serde_yaml_ng::to_string(val).unwrap_or_default();
        for l in yaml.lines() {
            d.line(highlight(l).spans);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::theme;
    use serde_json::json;

    fn text(lines: &[Line]) -> Vec<String> {
        lines
            .iter()
            .map(|l| l.to_string().trim_end().to_string())
            .collect()
    }

    fn find<'a>(lines: &'a [Line<'static>], needle: &str) -> &'a Line<'static> {
        lines
            .iter()
            .find(|l| l.to_string().contains(needle))
            .unwrap_or_else(|| panic!("no line with {needle:?} in {:#?}", text(lines)))
    }

    #[test]
    fn secret_sizes_from_masked_and_raw_values() {
        let masked = json!({"metadata": {"name": "s"}, "data": {"pw": "<hidden: 7 bytes>"}});
        assert!(
            find(&build("Secret", &masked), "pw")
                .to_string()
                .contains("7 bytes")
        );
        let raw = json!({"metadata": {"name": "s"}, "data": {"pw": "aHVudGVyMg=="}});
        assert!(
            find(&build("Secret", &raw), "pw")
                .to_string()
                .contains("7 bytes")
        );
    }

    fn color_of(line: &Line, word: &str) -> Option<ratatui::style::Color> {
        line.spans
            .iter()
            .find(|s| s.content.contains(word))?
            .style
            .fg
    }

    #[test]
    fn crashlooping_pod() {
        let lines = build(
            "Pod",
            &json!({
                "metadata": {"name": "broken-loader", "namespace": "ml",
                    "ownerReferences": [{"apiVersion": "v1", "kind": "ReplicaSet", "name": "rs-1", "uid": "u", "controller": true}]},
                "spec": {"nodeName": "w3", "containers": [{
                    "name": "loader", "image": "busybox:1.36",
                    "resources": {"limits": {"nvidia.com/gpu": "2"}, "requests": {"cpu": "100m"}}
                }]},
                "status": {"phase": "Running", "hostIP": "10.0.0.5", "qosClass": "Burstable",
                    "conditions": [{"type": "Ready", "status": "False"}, {"type": "PodScheduled", "status": "True"}],
                    "containerStatuses": [{
                        "name": "loader", "ready": false, "restartCount": 6, "image": "busybox:1.36", "imageID": "",
                        "state": {"waiting": {"reason": "CrashLoopBackOff"}},
                        "lastState": {"terminated": {"exitCode": 1, "reason": "Error"}}
                    }]}
            }),
        );
        let t = text(&lines);
        assert!(
            t.contains(&"Status           CrashLoopBackOff".into()),
            "{t:#?}"
        );
        assert!(t.contains(&"Controlled By    ReplicaSet/rs-1".into()));
        assert!(t.contains(&"Node             w3 (10.0.0.5)".into()));
        assert!(
            t.contains(&"Started          —".into()),
            "missing fields render —"
        );
        assert!(t.contains(&"    Restarts    6".into()));
        assert!(t.contains(&"    Last State  Terminated  Error  exit 1".into()));
        assert!(t.contains(&"    Limits      nvidia.com/gpu 2".into()));
        assert_eq!(
            color_of(find(&lines, "Status  "), "CrashLoop"),
            Some(theme::BAD)
        );
        assert_eq!(color_of(find(&lines, "Limits"), "2"), Some(theme::GPU));
        assert_eq!(color_of(find(&lines, "GPUs"), "2"), Some(theme::GPU));
        assert_eq!(
            color_of(find(&lines, "    Ready "), "False"),
            Some(theme::BAD)
        );
        assert_eq!(
            color_of(find(&lines, "PodScheduled"), "True"),
            Some(theme::OK)
        );
    }

    #[test]
    fn oom_killed_is_red() {
        let lines = build(
            "Pod",
            &json!({"spec": {"containers": [{"name": "a"}]},
                "status": {"containerStatuses": [{"name": "a", "ready": false, "restartCount": 1, "image": "x", "imageID": "",
                    "state": {"terminated": {"exitCode": 137, "reason": "OOMKilled"}}}]}}),
        );
        assert_eq!(
            color_of(find(&lines, "State  "), "OOMKilled"),
            Some(theme::BAD)
        );
    }

    #[test]
    fn gpu_node() {
        let lines = build(
            "Node",
            &json!({
                "metadata": {"name": "gpu-1", "labels": {
                    "node.kubernetes.io/instance-type": "p5.48xlarge",
                    "nvidia.com/gpu.product": "NVIDIA-H100-80GB-HBM3"}},
                "spec": {"unschedulable": true, "taints": [{"key": "nvidia.com/gpu", "effect": "NoSchedule"}]},
                "status": {
                    "capacity": {"cpu": "32", "memory": "64Gi", "nvidia.com/gpu": "8"},
                    "allocatable": {"cpu": "31", "memory": "60Gi", "nvidia.com/gpu": "7"},
                    "conditions": [{"type": "Ready", "status": "False"}, {"type": "MemoryPressure", "status": "False"}]
                }
            }),
        );
        let t = text(&lines);
        assert!(t.contains(&"Status         NotReady".into()), "{t:#?}");
        assert!(t.contains(&"Schedulable    No (cordoned)".into()));
        assert!(t.contains(&"Instance Type  p5.48xlarge".into()));
        assert!(t.contains(&"Accelerators   7 nvidia × H100-80GB-HBM3".into()));
        assert!(t.contains(&"  nvidia.com/gpu  8         7".into()));
        assert!(t.contains(&"  memory          64.0Gi    60.0Gi".into()));
        assert_eq!(
            color_of(find(&lines, "NotReady"), "NotReady"),
            Some(theme::BAD)
        );
        assert_eq!(
            color_of(find(&lines, "nvidia.com/gpu  8"), "8"),
            Some(theme::GPU)
        );
        assert_eq!(
            color_of(find(&lines, "nvidia.com/gpu:NoSchedule"), "nvidia"),
            Some(theme::GPU)
        );
        // False is healthy for pressure conditions.
        assert_eq!(
            color_of(find(&lines, "MemoryPressure"), "False"),
            Some(theme::OK)
        );
    }

    #[test]
    fn deployment_and_job() {
        let dep = text(&build(
            "Deployment",
            &json!({"metadata": {"name": "inference"},
                "spec": {"replicas": 3, "selector": {"matchLabels": {"app": "inference"}},
                    "strategy": {"type": "RollingUpdate", "rollingUpdate": {"maxSurge": "25%", "maxUnavailable": 1}},
                    "template": {"spec": {"containers": [{"name": "server", "image": "busybox"}]}}},
                "status": {"readyReplicas": 2, "updatedReplicas": 3, "availableReplicas": 2}}),
        ));
        assert!(
            dep.contains(&"Replicas  3 desired · 2 ready · 3 updated · 2 available".into()),
            "{dep:#?}"
        );
        assert!(dep.contains(&"Strategy  RollingUpdate  max surge 25%  max unavailable 1".into()));
        assert!(dep.contains(&"Selector  app=inference".into()));
        assert!(dep.contains(&"    Image     busybox".into()));

        let job = text(&build(
            "Job",
            &json!({"metadata": {"name": "train"},
                "spec": {"completions": 4, "parallelism": 4, "completionMode": "Indexed",
                    "template": {"spec": {"containers": [{"name": "t"}]}}},
                "status": {"active": 3, "failed": 1,
                    "startTime": "2026-01-01T00:00:00Z", "completionTime": "2026-01-01T01:02:00Z"}}),
        ));
        assert!(job.contains(&"Completion Mode  Indexed".into()), "{job:#?}");
        assert!(
            job.contains(&"Pods             3 active · 0 ready · 0 succeeded · 1 failed".into())
        );
        assert!(job.contains(&"Duration         1h2m".into()));
    }

    #[test]
    fn service_ports() {
        let t = text(&build(
            "Service",
            &json!({"metadata": {"name": "inference"},
                "spec": {"type": "ClusterIP", "clusterIP": "10.96.0.1", "selector": {"app": "inference"},
                    "ports": [{"port": 80, "targetPort": 8080, "protocol": "TCP"}]}}),
        ));
        assert!(t.contains(&"Cluster IPs       10.96.0.1".into()), "{t:#?}");
        assert!(t.contains(&"  —     80/TCP  8080    —".into()));
    }

    #[test]
    fn generic_fallback_and_garbage() {
        let t = text(&build(
            "Widget",
            &json!({"metadata": {"name": "w", "labels": {"a": "b"}},
                "spec": {"size": 3},
                "status": {"conditions": [{"type": "Synced", "status": "False", "reason": "Oops"}]}}),
        ));
        assert!(t.contains(&"Name     w".into()), "{t:#?}");
        assert!(t.contains(&"  a  b".into()));
        assert!(t.contains(&"  size: 3".into()));
        assert!(t.iter().any(|l| l.starts_with("  Synced  False   Oops")));

        // Secrets show sizes, never values.
        let t = text(&build(
            "Secret",
            &json!({"metadata": {"name": "s"}, "data": {"token": "c2VjcmV0", "k": "YQ=="}, "stringData": {"x": "y"}}),
        ));
        assert!(t.contains(&"  token  6 bytes".into()), "{t:#?}");
        assert!(t.contains(&"  k      1 bytes".into()));
        assert!(!t.iter().any(|l| l.contains("c2VjcmV0")));

        // A typed kind that fails to parse falls back instead of panicking.
        let t = text(&build("Pod", &json!({"spec": "nonsense"})));
        assert!(t.contains(&"Name     —".into()), "{t:#?}");
        assert!(!build("Node", &json!(null)).is_empty());
    }
}
