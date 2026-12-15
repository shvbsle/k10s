//! Accelerator accounting from node capacity and pod requests.

use std::collections::BTreeMap;

use k8s_openapi::api::core::v1::{Container, Node, Pod};
use k8s_openapi::apimachinery::pkg::api::resource::Quantity;

use super::quantity;

/// Extended resources that count as "GPUs", in priority order.
pub const ACCEL_RESOURCES: [(&str, Accel); 5] = [
    ("nvidia.com/gpu", Accel::Nvidia),
    ("amd.com/gpu", Accel::Amd),
    ("aws.amazon.com/neuroncore", Accel::Neuron),
    ("aws.amazon.com/neuron", Accel::Neuron),
    ("habana.ai/gaudi", Accel::Gaudi),
];

pub const LABEL_GPU_PRODUCT: &str = "nvidia.com/gpu.product";
pub const LABEL_INSTANCE_TYPE: &str = "node.kubernetes.io/instance-type";
pub const LABEL_INSTANCE_TYPE_BETA: &str = "beta.kubernetes.io/instance-type";
pub const LABEL_ZONE: &str = "topology.kubernetes.io/zone";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Accel {
    Nvidia,
    Amd,
    Neuron,
    Gaudi,
}

impl Accel {
    pub fn label(self) -> &'static str {
        match self {
            Accel::Nvidia => "nvidia",
            Accel::Amd => "amd",
            Accel::Neuron => "neuron",
            Accel::Gaudi => "gaudi",
        }
    }
}

fn get(map: Option<&BTreeMap<String, Quantity>>, key: &str) -> f64 {
    map.and_then(|m| m.get(key)).map_or(0.0, quantity::parse)
}

/// The node's accelerator type and schedulable count (allocatable, falling
/// back to capacity). `None` for CPU-only nodes.
pub fn node_accel(node: &Node) -> Option<(Accel, u32)> {
    let status = node.status.as_ref()?;
    for map in [status.allocatable.as_ref(), status.capacity.as_ref()] {
        for (key, accel) in ACCEL_RESOURCES {
            let n = get(map, key);
            if n > 0.0 {
                return Some((accel, n as u32));
            }
        }
    }
    None
}

pub fn label<'a>(node: &'a Node, key: &str) -> Option<&'a str> {
    node.metadata.labels.as_ref()?.get(key).map(String::as_str)
}

/// GPU product name, shortened: `NVIDIA-H100-80GB-HBM3` -> `H100-80GB-HBM3`.
pub fn gpu_model(node: &Node) -> Option<&str> {
    label(node, LABEL_GPU_PRODUCT).map(|m| m.strip_prefix("NVIDIA-").unwrap_or(m))
}

pub fn instance_type(node: &Node) -> Option<&str> {
    label(node, LABEL_INSTANCE_TYPE).or_else(|| label(node, LABEL_INSTANCE_TYPE_BETA))
}

/// Allocatable CPU millicores and memory bytes.
pub fn node_allocatable(node: &Node) -> (i64, f64) {
    let alloc = node.status.as_ref().and_then(|s| s.allocatable.as_ref());
    let cpu = alloc.and_then(|m| m.get("cpu")).map_or(0, quantity::millis);
    (cpu, get(alloc, "memory"))
}

/// What a pod reserves on its node. Follows the scheduler's rule:
/// max(sum of app containers, largest init container). Extended resources
/// are often set only as limits, in which case the limit is the request.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Requests {
    pub gpus: u32,
    pub cpu_millis: i64,
    pub mem_bytes: f64,
}

pub fn container_requests(c: &Container) -> Requests {
    let res = c.resources.as_ref();
    let req = res.and_then(|r| r.requests.as_ref());
    let lim = res.and_then(|r| r.limits.as_ref());
    let pick = |key: &str| {
        let r = get(req, key);
        if r > 0.0 { r } else { get(lim, key) }
    };
    Requests {
        gpus: ACCEL_RESOURCES.iter().map(|(k, _)| pick(k)).sum::<f64>() as u32,
        cpu_millis: (pick("cpu") * 1000.0).round() as i64,
        mem_bytes: pick("memory"),
    }
}

pub fn pod_requests(pod: &Pod) -> Requests {
    let Some(spec) = pod.spec.as_ref() else {
        return Requests::default();
    };
    let mut sum = Requests::default();
    for c in &spec.containers {
        let r = container_requests(c);
        sum.gpus += r.gpus;
        sum.cpu_millis += r.cpu_millis;
        sum.mem_bytes += r.mem_bytes;
    }
    for c in spec.init_containers.iter().flatten() {
        let r = container_requests(c);
        sum.gpus = sum.gpus.max(r.gpus);
        sum.cpu_millis = sum.cpu_millis.max(r.cpu_millis);
        sum.mem_bytes = sum.mem_bytes.max(r.mem_bytes);
    }
    sum
}

/// Pods that still hold their node's resources (not Succeeded/Failed).
pub fn holds_resources(pod: &Pod) -> bool {
    !matches!(
        pod.status.as_ref().and_then(|s| s.phase.as_deref()),
        Some("Succeeded" | "Failed")
    )
}

/// Sum of requests per node name, over pods that hold resources.
pub fn requests_by_node<'a>(pods: impl IntoIterator<Item = &'a Pod>) -> BTreeMap<String, Requests> {
    let mut out: BTreeMap<String, Requests> = BTreeMap::new();
    for pod in pods {
        let Some(node) = pod.spec.as_ref().and_then(|s| s.node_name.as_ref()) else {
            continue;
        };
        if !holds_resources(pod) {
            continue;
        }
        let r = pod_requests(pod);
        let e = out.entry(node.clone()).or_default();
        e.gpus += r.gpus;
        e.cpu_millis += r.cpu_millis;
        e.mem_bytes += r.mem_bytes;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn pod(v: serde_json::Value) -> Pod {
        serde_json::from_value(v).unwrap()
    }

    #[test]
    fn gpu_limits_count_as_requests() {
        let p = pod(json!({
            "spec": {
                "nodeName": "n1",
                "containers": [
                    {"name": "a", "resources": {"limits": {"nvidia.com/gpu": "4"}, "requests": {"cpu": "2"}}},
                    {"name": "b", "resources": {"requests": {"cpu": "500m", "memory": "1Gi"}}}
                ],
                "initContainers": [
                    {"name": "i", "resources": {"requests": {"cpu": "8"}}}
                ]
            }
        }));
        let r = pod_requests(&p);
        assert_eq!(r.gpus, 4);
        assert_eq!(r.cpu_millis, 8000, "init container max wins");
        assert_eq!(r.mem_bytes, 1073741824.0);
    }

    #[test]
    fn finished_pods_release_resources() {
        let done = pod(json!({
            "spec": {"nodeName": "n1", "containers": [{"name": "a", "resources": {"limits": {"nvidia.com/gpu": "8"}}}]},
            "status": {"phase": "Succeeded"}
        }));
        let running = pod(json!({
            "spec": {"nodeName": "n1", "containers": [{"name": "a", "resources": {"limits": {"nvidia.com/gpu": "2"}}}]},
            "status": {"phase": "Running"}
        }));
        let by_node = requests_by_node([&done, &running]);
        assert_eq!(by_node["n1"].gpus, 2);
    }

    #[test]
    fn node_classification() {
        let gpu: Node = serde_json::from_value(json!({
            "metadata": {"labels": {"nvidia.com/gpu.product": "NVIDIA-H100-80GB-HBM3"}},
            "status": {"allocatable": {"nvidia.com/gpu": "8", "cpu": "190", "memory": "2000Gi"}}
        }))
        .unwrap();
        assert_eq!(node_accel(&gpu), Some((Accel::Nvidia, 8)));
        assert_eq!(gpu_model(&gpu), Some("H100-80GB-HBM3"));
        let cpu: Node =
            serde_json::from_value(json!({"status": {"allocatable": {"cpu": "4"}}})).unwrap();
        assert_eq!(node_accel(&cpu), None);
        assert_eq!(node_allocatable(&cpu).0, 4000);
    }
}
