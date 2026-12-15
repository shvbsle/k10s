//! Every screen in k10s, and the `:` command table that opens them.

pub mod cluster;
pub mod describe;
pub mod fleet;
pub mod logs;
pub mod node;
pub mod pods;
pub mod resource;
pub mod yaml;

use crate::view::View;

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
];

pub fn find(name: &str) -> Option<&'static Cmd> {
    COMMANDS.iter().find(|c| c.names.contains(&name))
}
