//! Read-only YAML of any object, with light syntax colouring.

use crossterm::event::KeyEvent;
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::text::{Line, Span};

use crate::theme;
use crate::view::{Action, Ctx, Hint, View};
use crate::widgets::pager::Pager;

pub struct YamlView {
    title: String,
    pager: Pager,
}

impl YamlView {
    pub fn new(title: String, value: serde_json::Value) -> Self {
        let text = serde_yaml_ng::to_string(&value)
            .unwrap_or_else(|e| format!("# failed to render yaml: {e}"));
        Self {
            title,
            pager: Pager::new(text.lines().map(highlight).collect()),
        }
    }
}

/// Keys pink, values by type, comments faint. Good enough for k8s YAML,
/// which never uses the exotic parts of the spec.
pub fn highlight(line: &str) -> Line<'static> {
    let indent = line.len() - line.trim_start().len();
    let body = &line[indent..];
    let mut spans = vec![Span::raw(line[..indent].to_string())];
    let (dash, rest) = match body.strip_prefix("- ") {
        Some(r) => ("- ", r),
        None => ("", body),
    };
    if !dash.is_empty() {
        spans.push(Span::styled(dash, theme::faint()));
    }
    if rest.starts_with('#') {
        spans.push(Span::styled(rest.to_string(), theme::faint()));
        return Line::from(spans);
    }
    // A key is `word:` followed by end or space, and not inside quotes.
    let key_end = (!rest.starts_with(['"', '\''])).then(|| {
        rest.find(": ")
            .or_else(|| rest.strip_suffix(':').map(str::len))
    });
    match key_end.flatten() {
        Some(k) => {
            spans.push(Span::styled(
                rest[..k].to_string(),
                theme::fg(theme::ACCENT),
            ));
            spans.push(Span::styled(":", theme::faint()));
            let v = rest[k + 1..].to_string();
            let style = value_style(v.trim());
            spans.push(Span::styled(v, style));
        }
        None => {
            let style = value_style(rest.trim());
            spans.push(Span::styled(rest.to_string(), style));
        }
    }
    Line::from(spans)
}

fn value_style(v: &str) -> ratatui::style::Style {
    match v {
        "true" | "false" | "null" | "~" => theme::fg(theme::CPU),
        _ if v.parse::<f64>().is_ok() => theme::fg(theme::GPU),
        _ if v.starts_with(['"', '\'']) => theme::fg(theme::OK),
        "|" | "|-" | ">" | ">-" => theme::faint(),
        _ => theme::fg(theme::FG),
    }
}

impl View for YamlView {
    fn title(&self) -> String {
        "yaml".into()
    }

    fn hints(&self) -> Vec<Hint> {
        vec![
            ("/", "search"),
            ("n/N", "next/prev"),
            ("w", "wrap"),
            ("#", "line numbers"),
            ("h/l", "pan"),
        ]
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
        let title = Line::from(vec![
            Span::styled(" yaml ", theme::bold(theme::FG)),
            Span::styled(self.title.clone(), theme::fg(theme::ACCENT)),
        ]);
        self.pager.render(f, area, title);
    }

    fn captures_input(&self) -> bool {
        self.pager.editing()
    }

    fn namespaced(&self) -> bool {
        false
    }
}
