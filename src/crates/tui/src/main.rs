//! k10s: a GPU-aware Kubernetes TUI.

mod app;
mod k8s;
mod theme;
mod view;
mod views;
mod widgets;

use anyhow::Result;
use clap::Parser;

#[derive(Parser)]
#[command(name = "k10s", version, about = "GPU-aware Kubernetes TUI")]
struct Args {
    /// Kubeconfig context to use (default: current-context).
    #[arg(long)]
    context: Option<String>,
    /// Start in this namespace.
    #[arg(short, long, conflicts_with = "all_namespaces")]
    namespace: Option<String>,
    /// Start in all namespaces (the default unless the context pins one).
    #[arg(short = 'A', long)]
    all_namespaces: bool,
    /// Run a `:` command on startup, e.g. `-c pods` or `-c "ns ml; pods"`.
    #[arg(short, long)]
    command: Option<String>,
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = Args::parse();
    // Connect before taking over the terminal so errors print normally.
    let cluster = k8s::connect(args.context).await?;
    let namespace = match (args.all_namespaces, args.namespace) {
        (true, _) => None,
        (false, Some(ns)) => Some(ns),
        (false, None) => cluster.namespace.clone(),
    };
    let mut app = app::App::new(cluster, namespace);
    if let Some(c) = args.command {
        app.run_command(&c);
    }
    let mut terminal = ratatui::init();
    let result = app.run(&mut terminal).await;
    ratatui::restore();
    result
}
