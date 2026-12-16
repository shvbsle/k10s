//! Scrollable, searchable read-only text: YAML, describe output.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::Frame;
use ratatui::layout::{Margin, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{
    Block, BorderType, Paragraph, Scrollbar, ScrollbarOrientation, ScrollbarState, Wrap,
};

use crate::theme;

#[derive(Default)]
pub struct Pager {
    lines: Vec<Line<'static>>,
    /// Lowercased plain text per line, for search.
    plain: Vec<String>,
    top: usize,
    left: usize,
    height: usize,
    pub wrap: bool,
    pub line_numbers: bool,
    query: String,
    editing: bool,
    matches: Vec<usize>,
}

impl Pager {
    pub fn new(lines: Vec<Line<'static>>) -> Self {
        let mut p = Self {
            height: 1,
            ..Default::default()
        };
        p.set_lines(lines);
        p
    }

    pub fn set_lines(&mut self, lines: Vec<Line<'static>>) {
        self.plain = lines.iter().map(|l| l.to_string().to_lowercase()).collect();
        self.lines = lines;
        self.research();
        self.clamp();
    }

    pub fn editing(&self) -> bool {
        self.editing
    }

    pub fn set_area(&mut self, area: Rect) {
        self.height = area.height.saturating_sub(2).max(1) as usize;
        self.clamp();
    }

    fn max_top(&self) -> usize {
        self.lines.len().saturating_sub(self.height)
    }

    fn clamp(&mut self) {
        self.top = self.top.min(self.max_top());
    }

    fn research(&mut self) {
        self.matches = if self.query.is_empty() {
            Vec::new()
        } else {
            let q = self.query.to_lowercase();
            (0..self.plain.len())
                .filter(|&i| self.plain[i].contains(&q))
                .collect()
        };
    }

    fn jump(&mut self, forward: bool) {
        let target = if forward {
            self.matches
                .iter()
                .find(|&&i| i > self.top)
                .or(self.matches.first())
        } else {
            self.matches
                .iter()
                .rev()
                .find(|&&i| i < self.top)
                .or(self.matches.last())
        };
        if let Some(&i) = target {
            self.top = i;
            self.clamp();
        }
    }

    pub fn on_key(&mut self, key: KeyEvent) -> bool {
        if self.editing {
            match key.code {
                KeyCode::Esc => {
                    self.editing = false;
                    self.query.clear();
                }
                KeyCode::Enter => {
                    self.editing = false;
                    self.jump(true);
                }
                KeyCode::Backspace => {
                    self.query.pop();
                }
                KeyCode::Char(c) => self.query.push(c),
                _ => {}
            }
            self.research();
            return true;
        }
        let page = self.height;
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Down | KeyCode::Char('j') => self.top += 1,
            KeyCode::Up | KeyCode::Char('k') => self.top = self.top.saturating_sub(1),
            KeyCode::PageDown | KeyCode::Char(' ') => self.top += page,
            KeyCode::Char('f') if ctrl => self.top += page,
            KeyCode::PageUp => self.top = self.top.saturating_sub(page),
            KeyCode::Char('b') if ctrl => self.top = self.top.saturating_sub(page),
            KeyCode::Home | KeyCode::Char('g') => self.top = 0,
            KeyCode::End | KeyCode::Char('G') => self.top = usize::MAX,
            KeyCode::Left | KeyCode::Char('h') => self.left = self.left.saturating_sub(8),
            KeyCode::Right | KeyCode::Char('l') => self.left += 8,
            KeyCode::Char('w') => self.wrap = !self.wrap,
            KeyCode::Char('#') => self.line_numbers = !self.line_numbers,
            KeyCode::Char('/') => {
                self.editing = true;
                self.query.clear();
            }
            KeyCode::Char('n') => self.jump(true),
            KeyCode::Char('N') => self.jump(false),
            KeyCode::Esc if !self.query.is_empty() => {
                self.query.clear();
                self.research();
            }
            _ => return false,
        }
        self.clamp();
        true
    }

    pub fn render(&self, f: &mut Frame, area: Rect, title: Line<'_>) {
        let mut spans = title.spans;
        if self.editing || !self.query.is_empty() {
            spans.push(Span::styled(" /", theme::key()));
            spans.push(Span::styled(self.query.clone(), theme::bold(theme::FG)));
            if self.editing {
                spans.push(Span::styled("▏", theme::fg(theme::ACCENT)));
            } else {
                spans.push(Span::styled(
                    format!(" ({} matches)", self.matches.len()),
                    theme::dim(),
                ));
            }
        }
        spans.push(Span::raw(" "));
        let block = Block::bordered()
            .border_type(BorderType::Rounded)
            .border_style(theme::faint())
            .title(Line::from(spans))
            .title_bottom(
                Line::from(Span::styled(
                    format!(
                        " {}/{} ",
                        (self.top + self.height).min(self.lines.len()),
                        self.lines.len()
                    ),
                    theme::dim(),
                ))
                .right_aligned(),
            );

        let end = (self.top + self.height).min(self.lines.len());
        let width = self.lines.len().to_string().len();
        let hl = Style::new().bg(theme::SEL_BG).add_modifier(Modifier::BOLD);
        let visible: Vec<Line> = (self.top..end)
            .map(|i| {
                let mut line = self.lines[i].clone();
                if self.matches.binary_search(&i).is_ok() {
                    line = line.patch_style(hl);
                }
                if self.line_numbers {
                    line.spans.insert(
                        0,
                        Span::styled(format!("{:>width$} ", i + 1), theme::faint()),
                    );
                }
                line
            })
            .collect();
        let mut p = Paragraph::new(visible).block(block);
        if self.wrap {
            p = p.wrap(Wrap { trim: false });
        } else {
            p = p.scroll((0, self.left as u16));
        }
        f.render_widget(p, area);

        if self.lines.len() > self.height {
            let mut sb = ScrollbarState::new(self.max_top()).position(self.top);
            f.render_stateful_widget(
                Scrollbar::new(ScrollbarOrientation::VerticalRight)
                    .begin_symbol(None)
                    .end_symbol(None)
                    .thumb_style(theme::fg(theme::DIM))
                    .track_style(theme::faint()),
                area.inner(Margin::new(0, 1)),
                &mut sb,
            );
        }
    }
}
