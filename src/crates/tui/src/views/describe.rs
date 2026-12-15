//! STUB: replaced by the describe implementation.

use crossterm::event::KeyEvent;
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::text::Line;

use crate::view::{Action, Ctx, View};
use crate::views::yaml::highlight;
use crate::widgets::pager::Pager;

pub struct DescribeView {
    kind: String,
    pager: Pager,
}

impl DescribeView {
    pub fn new(kind: String, value: serde_json::Value) -> Self {
        let text = serde_yaml_ng::to_string(&value).unwrap_or_default();
        Self {
            kind,
            pager: Pager::new(text.lines().map(highlight).collect()),
        }
    }
}

impl View for DescribeView {
    fn title(&self) -> String {
        format!("describe {}", self.kind.to_lowercase())
    }

    fn on_key(&mut self, key: KeyEvent, _ctx: &Ctx) -> Action {
        if self.pager.on_key(key) {
            Action::None
        } else {
            Action::Unhandled
        }
    }

    fn set_area(&mut self, area: Rect) {
        self.pager.set_area(area);
    }

    fn render(&self, f: &mut Frame, area: Rect, _ctx: &Ctx) {
        self.pager.render(f, area, Line::from(" describe "));
    }

    fn namespaced(&self) -> bool {
        false
    }
}
