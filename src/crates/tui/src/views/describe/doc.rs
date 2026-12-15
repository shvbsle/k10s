//! A tiny layout builder for describe output: section headings, aligned
//! key/value rows and padded tables, flattened into styled lines.

use ratatui::text::{Line, Span};

use crate::theme;

enum Item {
    Line(Line<'static>),
    Kv {
        indent: usize,
        key: String,
        val: Vec<Span<'static>>,
    },
}

/// Collects rows, then [`Doc::finish`] aligns the key column of every run
/// of consecutive key/value rows at the same indent.
#[derive(Default)]
pub struct Doc {
    items: Vec<Item>,
    indent: usize,
}

impl Doc {
    /// Bold accent heading at column 0; following rows indent by 2.
    pub fn section(&mut self, title: &str) {
        if !self.items.is_empty() {
            self.items.push(Item::Line(Line::default()));
        }
        self.items.push(Item::Line(Line::styled(
            title.to_string(),
            theme::bold(theme::ACCENT),
        )));
        self.indent = 2;
    }

    /// Bold sub-heading (a container) inside a section; rows indent by 4.
    pub fn sub(&mut self, spans: Vec<Span<'static>>) {
        let mut line = vec![Span::raw("  ")];
        line.extend(spans);
        self.items.push(Item::Line(Line::from(line)));
        self.indent = 4;
    }

    pub fn kv(&mut self, key: &str, val: Span<'static>) {
        self.kvs(key, vec![val]);
    }

    pub fn kvs(&mut self, key: &str, val: Vec<Span<'static>>) {
        self.items.push(Item::Kv {
            indent: self.indent,
            key: key.to_string(),
            val,
        });
    }

    /// One key with many values: the first on the key row, the rest on
    /// continuation rows under it. Empty lists render `—`.
    pub fn kv_list(&mut self, key: &str, vals: Vec<Span<'static>>) {
        if vals.is_empty() {
            return self.kv(key, none());
        }
        for (i, v) in vals.into_iter().enumerate() {
            self.kv(if i == 0 { key } else { "" }, v);
        }
    }

    /// Plain line at the current indent.
    pub fn line(&mut self, spans: Vec<Span<'static>>) {
        let mut line = vec![Span::raw(" ".repeat(self.indent))];
        line.extend(spans);
        self.items.push(Item::Line(Line::from(line)));
    }

    /// Dim header row plus rows, each column padded to its widest cell.
    /// The last column is not padded, so long messages don't push width.
    pub fn table(&mut self, headers: &[&str], rows: Vec<Vec<Span<'static>>>) {
        let cols = headers.len();
        let mut widths: Vec<usize> = headers.iter().map(|h| h.len()).collect();
        for row in &rows {
            for (w, cell) in widths.iter_mut().zip(row) {
                *w = (*w).max(cell.width());
            }
        }
        let pad = |i: usize, cell: Span<'static>| -> Vec<Span<'static>> {
            let gap = if i + 1 < cols {
                widths[i].saturating_sub(cell.width()) + 2
            } else {
                0
            };
            vec![cell, Span::raw(" ".repeat(gap))]
        };
        let head = headers
            .iter()
            .enumerate()
            .flat_map(|(i, h)| pad(i, Span::styled(h.to_string(), theme::header())))
            .collect();
        self.line(head);
        for row in rows {
            let spans = row
                .into_iter()
                .enumerate()
                .flat_map(|(i, c)| pad(i, c))
                .collect();
            self.line(spans);
        }
    }

    pub fn finish(self) -> Vec<Line<'static>> {
        // Key width per item: the widest key in its run.
        let mut widths = vec![0; self.items.len()];
        let mut start = 0;
        for i in 0..=self.items.len() {
            let same_run = match (self.items.get(start), self.items.get(i)) {
                (Some(Item::Kv { indent: a, .. }), Some(Item::Kv { indent: b, .. })) => a == b,
                _ => false,
            };
            if !same_run {
                let w = self.items[start..i]
                    .iter()
                    .map(|it| match it {
                        Item::Kv { key, .. } => key.chars().count(),
                        Item::Line(_) => 0,
                    })
                    .max()
                    .unwrap_or(0);
                widths[start..i].fill(w);
                start = i;
            }
        }
        self.items
            .into_iter()
            .zip(widths)
            .map(|(it, w)| match it {
                Item::Line(l) => l,
                Item::Kv { indent, key, val } => {
                    let mut spans = vec![Span::styled(
                        format!("{:indent$}{key:<w$}  ", ""),
                        theme::dim(),
                    )];
                    spans.extend(val);
                    Line::from(spans)
                }
            })
            .collect()
    }
}

pub fn v(s: impl Into<String>) -> Span<'static> {
    Span::styled(s.into(), theme::fg(theme::FG))
}

pub fn bad(s: impl Into<String>) -> Span<'static> {
    Span::styled(s.into(), theme::bold(theme::BAD))
}

pub fn warn(s: impl Into<String>) -> Span<'static> {
    Span::styled(s.into(), theme::fg(theme::WARN))
}

pub fn ok(s: impl Into<String>) -> Span<'static> {
    Span::styled(s.into(), theme::fg(theme::OK))
}

pub fn gpu(s: impl Into<String>) -> Span<'static> {
    Span::styled(s.into(), theme::bold(theme::GPU))
}

pub fn dim(s: impl Into<String>) -> Span<'static> {
    Span::styled(s.into(), theme::dim())
}

pub fn none() -> Span<'static> {
    Span::styled("—", theme::faint())
}

/// The value, or `—` when missing or empty.
pub fn opt(s: Option<impl Into<String>>) -> Span<'static> {
    match s.map(Into::into) {
        Some(s) if !s.is_empty() => v(s),
        _ => none(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aligns_runs_and_tables() {
        let mut d = Doc::default();
        d.kv("Name", v("x"));
        d.kv("Namespace", v("ml"));
        d.section("Sec");
        d.kv("A", v("1"));
        d.table(&["TYPE", "STATUS"], vec![vec![v("Ready"), v("True")]]);
        let text: Vec<String> = d.finish().iter().map(|l| l.to_string()).collect();
        assert_eq!(
            text,
            [
                "Name       x",
                "Namespace  ml",
                "",
                "Sec",
                "  A  1",
                "  TYPE   STATUS",
                "  Ready  True",
            ]
        );
    }
}
