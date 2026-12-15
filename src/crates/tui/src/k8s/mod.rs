//! Kubernetes plumbing: connecting, watching, and typed helpers that turn
//! API objects into the numbers the views show.

pub mod format;
pub mod gpu;
pub mod kitty;
pub mod logs;
pub mod pod;
pub mod quantity;
pub mod watch;

use anyhow::{Context as _, Result};
use kube::config::{KubeConfigOptions, Kubeconfig};
use kube::{Client, Config};

pub struct Cluster {
    pub client: Client,
    pub context: String,
    /// Namespace pinned on the kubeconfig context, if any.
    pub namespace: Option<String>,
}

/// Connect using kubeconfig (`$KUBECONFIG` or `~/.kube/config`).
pub async fn connect(context: Option<String>) -> Result<Cluster> {
    let kc = Kubeconfig::read().context("reading kubeconfig")?;
    let name = context
        .or_else(|| kc.current_context.clone())
        .context("kubeconfig has no current-context; pass --context")?;
    let namespace = kc
        .contexts
        .iter()
        .find(|c| c.name == name)
        .with_context(|| format!("context {name:?} not found in kubeconfig"))?
        .context
        .as_ref()
        .and_then(|c| c.namespace.clone());
    let opts = KubeConfigOptions {
        context: Some(name.clone()),
        ..Default::default()
    };
    let config = Config::from_custom_kubeconfig(kc, &opts)
        .await
        .with_context(|| format!("loading context {name:?}"))?;
    let client = Client::try_from(config)?;
    Ok(Cluster {
        client,
        context: name,
        namespace,
    })
}

/// All context names in kubeconfig, plus the current one.
pub fn contexts() -> Result<(Vec<String>, Option<String>)> {
    let kc = Kubeconfig::read()?;
    let mut names: Vec<String> = kc.contexts.into_iter().map(|c| c.name).collect();
    names.sort();
    Ok((names, kc.current_context))
}
