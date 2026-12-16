//! Every screen in k10s, and the `:` command table that opens them.

pub mod cluster;
pub mod config;
pub mod describe;
pub mod events;
pub mod fleet;
pub mod generic;
pub mod logs;
pub mod network;
pub mod node;
pub mod pods;
pub mod resource;
pub mod workloads;
pub mod yaml;

use k8s_openapi::api::apps::v1::{DaemonSet, Deployment, ReplicaSet, StatefulSet};

use crate::view::View;
use crate::views::resource::ResourceView;

pub struct Cmd {
    pub names: &'static [&'static str],
    pub about: &'static str,
    pub make: fn() -> Box<dyn View>,
}

/// Views reachable with `:name`. App-level commands (`ns`, `ctx`, `quit`)
/// are handled by the app itself because they change shared context.
pub const COMMANDS: &[Cmd] = &[
    Cmd {
        names: &["fleet", "nodes", "no", "gpu"],
        about: "GPU fleet: nodes, allocation, utilisation",
        make: || Box::new(fleet::new()),
    },
    Cmd {
        names: &["pods", "po", "pod"],
        about: "pods in the current namespace",
        make: || Box::new(pods::PodsKind::default().view()),
    },
    Cmd {
        names: &["namespaces", "namespace"],
        about: "namespaces (⏎ to switch)",
        make: || Box::new(cluster::namespaces()),
    },
    Cmd {
        names: &["deploy", "dp", "deployments", "deployment"],
        about: "deployments (r restart, +/- scale)",
        make: || Box::new(workloads::workloads::<Deployment>()),
    },
    Cmd {
        names: &["statefulsets", "sts", "statefulset"],
        about: "statefulsets",
        make: || Box::new(workloads::workloads::<StatefulSet>()),
    },
    Cmd {
        names: &["daemonsets", "ds", "daemonset"],
        about: "daemonsets",
        make: || Box::new(workloads::workloads::<DaemonSet>()),
    },
    Cmd {
        names: &["replicasets", "rs", "replicaset"],
        about: "replicasets",
        make: || Box::new(workloads::workloads::<ReplicaSet>()),
    },
    Cmd {
        names: &["jobs", "job"],
        about: "jobs (l: logs of all ranks)",
        make: || Box::new(ResourceView::new(workloads::JobsKind)),
    },
    Cmd {
        names: &["cronjobs", "cj", "cronjob"],
        about: "cronjobs",
        make: || Box::new(ResourceView::new(workloads::CronJobsKind)),
    },
    Cmd {
        names: &["services", "svc", "service"],
        about: "services (⏎ selected pods)",
        make: || Box::new(ResourceView::new(network::ServicesKind)),
    },
    Cmd {
        names: &["ingresses", "ing", "ingress"],
        about: "ingresses",
        make: || Box::new(ResourceView::new(network::IngressesKind)),
    },
    Cmd {
        names: &["configmaps", "cm", "configmap"],
        about: "configmaps",
        make: || Box::new(ResourceView::new(config::ConfigMapsKind)),
    },
    Cmd {
        names: &["secrets", "secret"],
        about: "secrets (values hidden)",
        make: || Box::new(ResourceView::new(config::SecretsKind)),
    },
    Cmd {
        names: &["pvc", "persistentvolumeclaims"],
        about: "persistent volume claims",
        make: || Box::new(ResourceView::new(config::PvcsKind)),
    },
    Cmd {
        names: &["events", "ev", "event"],
        about: "events, newest first",
        make: || Box::new(ResourceView::new(events::EventsKind)),
    },
];

pub fn find(name: &str) -> Option<&'static Cmd> {
    COMMANDS.iter().find(|c| c.names.contains(&name))
}
