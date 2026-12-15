//! The contract every screen implements, and the messages that flow between
//! background tasks and the main loop.
//!
//! Rules (see STEERING.md):
//! - A view owns its data. Background tasks never touch it; they send
//!   messages tagged with the view's [`ViewId`].
//! - `render` takes `&self`. Anything that changes lives in `on_key`/`on_msg`.
//! - A view's tasks die with the view ([`Tasks`] aborts on drop), and every
//!   (re)start gets a fresh id, so late messages from old tasks are dropped
//!   by the router instead of leaking stale data into the new view.

use std::any::Any;
use std::process::Command;

use crossterm::event::KeyEvent;
use ratatui::Frame;
use ratatui::layout::Rect;
use tokio::sync::mpsc::UnboundedSender;
use tokio::task::{AbortHandle, JoinHandle};

/// Unique per view *instance and start*. Never reused.
pub type ViewId = u64;

pub type Payload = Box<dyn Any + Send>;

/// Everything that can wake the main loop besides a key press.
pub enum Msg {
    /// Data for one view. Unknown ids (popped or restarted views) are ignored.
    View(ViewId, Payload),
    Toast(Level, String),
    /// Result of a context switch started with `:ctx <name>`.
    Connected(Box<Result<crate::k8s::Cluster, String>>),
    /// Periodic API server probe: version string or error.
    Health(Result<String, String>),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Level {
    Info,
    Warn,
    Error,
}

/// Read-only context shared by all views.
pub struct Ctx {
    pub client: kube::Client,
    /// `None` means all namespaces.
    pub namespace: Option<String>,
    pub context: String,
    pub tx: UnboundedSender<Msg>,
}

impl Ctx {
    pub fn toast(&self, level: Level, text: impl Into<String>) {
        let _ = self.tx.send(Msg::Toast(level, text.into()));
    }

    pub fn ns_label(&self) -> &str {
        self.namespace.as_deref().unwrap_or("all")
    }
}

/// A view's handle for sending itself messages from background tasks.
#[derive(Clone)]
pub struct ViewTx {
    id: ViewId,
    tx: UnboundedSender<Msg>,
}

impl ViewTx {
    pub fn new(id: ViewId, tx: UnboundedSender<Msg>) -> Self {
        Self { id, tx }
    }

    /// Returns false once the main loop is gone, so tasks can stop.
    pub fn send<T: Any + Send>(&self, payload: T) -> bool {
        self.tx.send(Msg::View(self.id, Box::new(payload))).is_ok()
    }

    pub fn toast(&self, level: Level, text: impl Into<String>) {
        let _ = self.tx.send(Msg::Toast(level, text.into()));
    }
}

/// Background tasks owned by a view. Dropping this aborts them all.
#[derive(Default)]
pub struct Tasks(Vec<AbortHandle>);

impl Tasks {
    pub fn add<T>(&mut self, handle: JoinHandle<T>) {
        self.0.push(handle.abort_handle());
    }

    pub fn spawn<F>(&mut self, fut: F)
    where
        F: std::future::Future<Output = ()> + Send + 'static,
    {
        self.add(tokio::spawn(fut));
    }
}

impl Drop for Tasks {
    fn drop(&mut self) {
        for h in &self.0 {
            h.abort();
        }
    }
}

/// What a view asks the app to do after handling a key.
pub enum Action {
    /// Key was handled.
    None,
    /// Key was not handled; the app applies defaults (Esc pops).
    Unhandled,
    Push(Box<dyn View>),
    Pop,
    Quit,
    /// Run a `:` command as if the user typed it (e.g. `ns kube-system`).
    Command(String),
    /// Leave the TUI, run an interactive process (exec, edit), come back.
    Suspend(Command),
    Confirm(Confirm),
}

/// A yes/no modal. `on_yes` runs on the main loop and usually spawns a task.
pub struct Confirm {
    pub prompt: String,
    pub on_yes: Box<dyn FnOnce(&Ctx) + Send>,
}

pub type Hint = (&'static str, &'static str);

pub trait View: Send {
    /// Breadcrumb label, e.g. `pods` or `logs nginx-7c9`.
    fn title(&self) -> String;

    /// Key hints shown in the footer and the help modal.
    fn hints(&self) -> Vec<Hint> {
        Vec::new()
    }

    /// Spawn background work. Called on push and again whenever the
    /// namespace changes; each call gets a new `tx` id.
    fn start(&mut self, _ctx: &Ctx, _tx: ViewTx) {}

    fn on_msg(&mut self, _payload: Payload) {}

    fn on_key(&mut self, key: KeyEvent, ctx: &Ctx) -> Action;

    /// Called before `render` whenever the body area changes, so views can
    /// keep their scroll math in `on_key` instead of mutating during render.
    fn set_area(&mut self, _area: Rect) {}

    fn render(&self, f: &mut Frame, area: Rect, ctx: &Ctx);

    /// True while the view is editing text (filter box), so global keys
    /// like `q`, `:` and `?` go to the view instead.
    fn captures_input(&self) -> bool {
        false
    }

    /// Whether this view wants to be restarted on namespace switch.
    fn namespaced(&self) -> bool {
        true
    }
}
