//! STUB: replaced by the streaming logs implementation.

use crossterm::event::KeyEvent;
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::widgets::Paragraph;

use crate::view::{Action, Ctx, View};

/// One stream to follow. `container: None` means the pod's default.
#[derive(Clone, Debug)]
pub struct LogTarget {
    pub namespace: String,
    pub pod: String,
    pub container: Option<String>,
}

pub struct LogsView {
    namespace: String,
    pod: String,
    container: Option<String>,
}

impl LogsView {
    /// Logs of one container. `containers` lists the pod's containers so
    /// the view can switch between them.
    pub fn new(
        namespace: String,
        pod: String,
        container: Option<String>,
        _containers: Vec<String>,
    ) -> Self {
        Self {
            namespace,
            pod,
            container,
        }
    }

    /// Interleaved logs of many pods (e.g. every rank of a training job),
    /// each line prefixed with a coloured pod tag.
    pub fn multi(title: String, targets: Vec<LogTarget>) -> Self {
        let first = targets.into_iter().next();
        Self {
            namespace: first
                .as_ref()
                .map(|t| t.namespace.clone())
                .unwrap_or_default(),
            pod: title,
            container: first.and_then(|t| t.container),
        }
    }
}

impl View for LogsView {
    fn title(&self) -> String {
        format!("logs {}", self.pod)
    }

    fn on_key(&mut self, _key: KeyEvent, _ctx: &Ctx) -> Action {
        Action::Unhandled
    }

    fn render(&self, f: &mut Frame, area: Rect, _ctx: &Ctx) {
        let t = format!(
            "logs for {}/{} {:?} (todo)",
            self.namespace, self.pod, self.container
        );
        f.render_widget(Paragraph::new(t), area);
    }

    fn namespaced(&self) -> bool {
        false
    }
}
