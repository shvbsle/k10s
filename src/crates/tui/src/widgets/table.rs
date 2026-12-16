//! A typed, sortable, filterable table. Rows are structs implementing
//! [`Row`]; there are no positional string arrays anywhere.

use std::cmp::Ordering;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::Frame;
use ratatui::layout::{Constraint, Rect};
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::{
    Block, BorderType, Cell, HighlightSpacing, Paragraph, Row as TRow, Scrollbar,
    ScrollbarOrientation, ScrollbarState, Table as TTable, TableState,
};

use crate::theme;

pub struct Column {
    pub name: &'static str,
    pub width: Constraint,
    /// Hidden when the view is scoped to one namespace.
    pub namespace_col: bool,
}

pub const fn col(name: &'static str, width: Constraint) -> Column {
    Column {
        name,
        width,
        namespace_col: false,
    }
}

impl Column {
    /// The declared width, widened so the header fits with a sort arrow.
    fn constraint(&self) -> Constraint {
        let head = self.name.chars().count() as u16 + 1;
        match self.width {
            Constraint::Length(n) => Constraint::Length(n.max(head)),
            w => w,
        }
    }
}

pub const fn ns_col() -> Column {
    Column {
        name: "NAMESPACE",
        width: Constraint::Max(20),
        namespace_col: true,
    }
}

/// A value to sort a column by.
pub enum SortKey<'a> {
    Str(&'a str),
    Num(f64),
}

impl SortKey<'_> {
    fn cmp(&self, other: &Self) -> Ordering {
        match (self, other) {
            (SortKey::Num(a), SortKey::Num(b)) => a.total_cmp(b),
            (SortKey::Str(a), SortKey::Str(b)) => natural_cmp(a, b),
            (SortKey::Num(_), SortKey::Str(_)) => Ordering::Less,
            (SortKey::Str(_), SortKey::Num(_)) => Ordering::Greater,
        }
    }
}

/// `node-2` before `node-10`.
fn natural_cmp(a: &str, b: &str) -> Ordering {
    let (mut a, mut b) = (a.as_bytes(), b.as_bytes());
    loop {
        match (a.first(), b.first()) {
            (None, None) => return Ordering::Equal,
            (None, _) => return Ordering::Less,
            (_, None) => return Ordering::Greater,
            (Some(x), Some(y)) if x.is_ascii_digit() && y.is_ascii_digit() => {
                let na = a.iter().take_while(|c| c.is_ascii_digit()).count();
                let nb = b.iter().take_while(|c| c.is_ascii_digit()).count();
                let (da, db) = (trim_zeros(&a[..na]), trim_zeros(&b[..nb]));
                let o = da.len().cmp(&db.len()).then_with(|| da.cmp(db));
                if o != Ordering::Equal {
                    return o;
                }
                a = &a[na..];
                b = &b[nb..];
            }
            (Some(x), Some(y)) => {
                let o = x.to_ascii_lowercase().cmp(&y.to_ascii_lowercase());
                if o != Ordering::Equal {
                    return o;
                }
                a = &a[1..];
                b = &b[1..];
            }
        }
    }
}

fn trim_zeros(d: &[u8]) -> &[u8] {
    let i = d.iter().position(|&c| c != b'0').unwrap_or(d.len());
    &d[i..]
}

pub trait Row {
    fn columns() -> &'static [Column]
    where
        Self: Sized;

    /// Stable identity (usually the uid) so selection survives updates.
    fn id(&self) -> &str;

    fn cell(&self, col: usize) -> Line<'_>;

    fn sort_key(&self, col: usize) -> SortKey<'_>;

    /// Column indices to hide first, in order, when the table is too
    /// narrow. Columns not listed are dropped right to left after these,
    /// except the first and `Fill` columns.
    fn drop_order() -> &'static [usize]
    where
        Self: Sized,
    {
        &[]
    }

    /// Whole-row style, e.g. dim a terminating pod.
    fn style(&self) -> Style {
        Style::default()
    }

    /// Filter match. Default: any visible cell contains the needle.
    fn matches(&self, needle: &str) -> bool
    where
        Self: Sized,
    {
        (0..Self::columns().len()).any(|i| contains_ci(&self.cell(i).to_string(), needle))
    }
}

/// Hide columns until the shown ones fit in `width` (outer, with borders):
/// first `drop` in order, then the rest right to left, never the first
/// column or a `Fill` one. `Fill` columns count as `min_fill` wide.
pub fn fit(cols: &[Column], mut show: Vec<bool>, drop: &[usize], width: u16) -> Vec<bool> {
    const MIN_FILL: u16 = 24;
    let w = |c: &Column| match c.constraint() {
        Constraint::Length(n) | Constraint::Max(n) | Constraint::Min(n) => n,
        _ => MIN_FILL,
    };
    let need = |show: &[bool]| {
        let (n, sum) = cols
            .iter()
            .zip(show)
            .filter(|(_, s)| **s)
            .fold((0u16, 0u16), |(n, s), (c, _)| (n + 1, s + w(c)));
        // borders + highlight symbol + 2-col spacing
        sum + 3 + 2 * n.saturating_sub(1)
    };
    let rest = (1..cols.len())
        .rev()
        .filter(|&i| !matches!(cols[i].width, Constraint::Fill(_)));
    for i in drop.iter().copied().chain(rest) {
        if need(&show) <= width {
            break;
        }
        show[i] = false;
    }
    show
}

pub fn contains_ci(hay: &str, needle_lower: &str) -> bool {
    hay.to_lowercase().contains(needle_lower)
}

pub struct Table<R: Row> {
    rows: Vec<R>,
    /// Indices into `rows` after filter + sort.
    view: Vec<usize>,
    sel: usize,
    offset: usize,
    height: usize,
    sort_col: usize,
    sort_desc: bool,
    filter: String,
    editing: bool,
    /// Outer width from the last `set_area`, for column fitting.
    width: u16,
    /// Hide NAMESPACE columns (the view is scoped to one namespace).
    pub hide_ns: bool,
    /// Columns the owner never wants shown here, by name.
    pub hide: &'static [&'static str],
    pub loading: bool,
    pub error: Option<String>,
}

impl<R: Row> Table<R> {
    pub fn new(sort_col: usize, sort_desc: bool) -> Self {
        Self {
            rows: Vec::new(),
            view: Vec::new(),
            sel: 0,
            offset: 0,
            height: 1,
            sort_col,
            sort_desc,
            filter: String::new(),
            editing: false,
            width: u16::MAX,
            hide_ns: false,
            hide: &[],
            loading: true,
            error: None,
        }
    }

    pub fn set_rows(&mut self, rows: Vec<R>) {
        let keep = self.selected().map(|r| r.id().to_owned());
        self.rows = rows;
        self.loading = false;
        self.error = None;
        self.refresh();
        if let Some(id) = keep
            && let Some(i) = self.view.iter().position(|&i| self.rows[i].id() == id)
        {
            self.sel = i;
        }
        self.clamp();
    }

    /// Forget all rows and show "loading…", e.g. when the watch restarts
    /// for another namespace, so old rows never show under the new title.
    pub fn reset(&mut self) {
        self.rows.clear();
        self.view.clear();
        self.loading = true;
        self.error = None;
        self.clamp();
    }

    pub fn selected(&self) -> Option<&R> {
        self.view.get(self.sel).map(|&i| &self.rows[i])
    }

    pub fn editing(&self) -> bool {
        self.editing
    }

    /// The body area this table will render into (including borders).
    pub fn set_area(&mut self, area: Rect) {
        self.height = area.height.saturating_sub(3).max(1) as usize;
        self.width = area.width;
        self.clamp();
    }

    fn refresh(&mut self) {
        let needle = self.filter.to_lowercase();
        self.view = (0..self.rows.len())
            .filter(|&i| needle.is_empty() || self.rows[i].matches(&needle))
            .collect();
        let (col, desc, rows) = (self.sort_col, self.sort_desc, &self.rows);
        let ncols = R::columns().len();
        self.view.sort_by(|&a, &b| {
            let o = rows[a].sort_key(col).cmp(&rows[b].sort_key(col));
            let o = if desc { o.reverse() } else { o };
            // Ties fall through the other columns left to right, so equal
            // namespaces still list their pods by name.
            (0..ncols)
                .filter(|&c| c != col)
                .fold(o, |o, c| {
                    o.then_with(|| rows[a].sort_key(c).cmp(&rows[b].sort_key(c)))
                })
                .then_with(|| natural_cmp(rows[a].id(), rows[b].id()))
        });
    }

    fn clamp(&mut self) {
        self.sel = self.sel.min(self.view.len().saturating_sub(1));
        if self.sel < self.offset {
            self.offset = self.sel;
        } else if self.sel >= self.offset + self.height {
            self.offset = self.sel + 1 - self.height;
        }
        self.offset = self.offset.min(self.view.len().saturating_sub(self.height));
    }

    fn move_by(&mut self, delta: isize) {
        self.sel = self.sel.saturating_add_signed(delta);
        self.clamp();
    }

    /// Handles navigation, sorting and filtering. Returns false for keys the
    /// owning view should handle.
    pub fn on_key(&mut self, key: KeyEvent) -> bool {
        if self.editing {
            match key.code {
                KeyCode::Esc => {
                    self.editing = false;
                    self.filter.clear();
                }
                KeyCode::Enter => self.editing = false,
                KeyCode::Backspace => {
                    self.filter.pop();
                }
                KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    self.filter.clear()
                }
                KeyCode::Char(c) => self.filter.push(c),
                _ => return true,
            }
            self.refresh();
            self.sel = 0;
            self.clamp();
            return true;
        }
        let page = self.height as isize;
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Down | KeyCode::Char('j') => self.move_by(1),
            KeyCode::Up | KeyCode::Char('k') => self.move_by(-1),
            KeyCode::PageDown | KeyCode::Char(' ') => self.move_by(page),
            KeyCode::Char('f') if ctrl => self.move_by(page),
            KeyCode::PageUp => self.move_by(-page),
            KeyCode::Char('b') if ctrl => self.move_by(-page),
            KeyCode::Home | KeyCode::Char('g') => {
                self.sel = 0;
                self.clamp();
            }
            KeyCode::End | KeyCode::Char('G') => {
                self.sel = self.view.len().saturating_sub(1);
                self.clamp();
            }
            KeyCode::Char('/') => {
                self.editing = true;
            }
            // Clear an applied filter before Esc means "go back".
            KeyCode::Esc if !self.filter.is_empty() => {
                self.filter.clear();
                self.refresh();
                self.clamp();
            }
            // Cycle through visible columns only: sorting by a hidden one
            // would reorder rows with no arrow to say why.
            KeyCode::Char('>') => self.cycle_sort(1),
            KeyCode::Char('<') => self.cycle_sort(-1),
            KeyCode::Char('!') => self.set_sort(self.sort_col, !self.sort_desc),
            _ => return false,
        }
        true
    }

    /// Which columns show at `width`: owner/namespace hiding, then fitting.
    fn shown(&self, width: u16) -> Vec<bool> {
        let cols = R::columns();
        let base = cols
            .iter()
            .map(|c| !(self.hide_ns && c.namespace_col) && !self.hide.contains(&c.name))
            .collect();
        fit(cols, base, R::drop_order(), width)
    }

    fn cycle_sort(&mut self, step: isize) {
        let shown = self.shown(self.width);
        let n = shown.len() as isize;
        let next = (1..=n)
            .map(|i| (self.sort_col as isize + step * i).rem_euclid(n) as usize)
            .find(|&c| shown[c]);
        if let Some(c) = next {
            self.set_sort(c, self.sort_desc);
        }
    }

    fn set_sort(&mut self, col: usize, desc: bool) {
        let keep = self.selected().map(|r| r.id().to_owned());
        self.sort_col = col;
        self.sort_desc = desc;
        self.refresh();
        if let Some(i) = keep.and_then(|id| self.view.iter().position(|&i| self.rows[i].id() == id))
        {
            self.sel = i;
        }
        self.clamp();
    }

    /// Render with a rounded border titled `title`, showing the columns
    /// that aren't hidden and fit.
    pub fn render(&self, f: &mut Frame, area: Rect, title: Line<'_>) {
        let all = R::columns();
        let shown = self.shown(area.width);
        let cols: Vec<(usize, &Column)> =
            all.iter().enumerate().filter(|(i, _)| shown[*i]).collect();

        let mut title_spans = title.spans;
        title_spans.push(Span::styled(
            format!(" [{}]", self.view.len()),
            theme::dim(),
        ));
        if self.editing || !self.filter.is_empty() {
            title_spans.push(Span::styled(" /", theme::key()));
            title_spans.push(Span::styled(self.filter.clone(), theme::bold(theme::FG)));
            if self.editing {
                title_spans.push(Span::styled("▏", theme::fg(theme::ACCENT)));
            }
        }
        title_spans.push(Span::raw(" "));
        let block = Block::bordered()
            .border_type(BorderType::Rounded)
            .border_style(theme::faint())
            .title(Line::from(title_spans));

        let header = TRow::new(cols.iter().map(|(i, c)| {
            let mut label = c.name.to_string();
            if *i == self.sort_col {
                label.push(if self.sort_desc { '↓' } else { '↑' });
                Cell::from(Span::styled(label, theme::bold(theme::ACCENT)))
            } else {
                Cell::from(Span::styled(label, theme::header()))
            }
        }));

        let end = (self.offset + self.height).min(self.view.len());
        let body = self.view[self.offset..end].iter().map(|&i| {
            let r = &self.rows[i];
            TRow::new(cols.iter().map(|(ci, _)| Cell::from(r.cell(*ci)))).style(r.style())
        });

        let widths: Vec<Constraint> = cols.iter().map(|(_, c)| c.constraint()).collect();
        let table = TTable::new(body, widths)
            .header(header)
            .block(block)
            .column_spacing(2)
            .row_highlight_style(theme::selected())
            .highlight_symbol(Span::styled("▌", theme::fg(theme::ACCENT)))
            // Reserve the symbol column even when empty, so the header
            // doesn't shift when the first row arrives.
            .highlight_spacing(HighlightSpacing::Always);
        let mut state = TableState::new()
            .with_selected((!self.view.is_empty()).then(|| self.sel - self.offset));
        f.render_stateful_widget(table, area, &mut state);

        let inner = area.inner(ratatui::layout::Margin::new(1, 1));
        if self.view.is_empty() && inner.height > 2 {
            let (msg, style) = match (&self.error, self.loading) {
                (Some(e), _) => (format!("⚠ {e}"), theme::fg(theme::BAD)),
                (None, true) => ("loading…".to_string(), theme::dim()),
                (None, false) if !self.filter.is_empty() => {
                    (format!("nothing matches /{}", self.filter), theme::dim())
                }
                _ => ("nothing here".to_string(), theme::dim()),
            };
            let r = Rect::new(inner.x, inner.y + inner.height / 2, inner.width, 1);
            f.render_widget(Paragraph::new(msg).style(style).centered(), r);
        } else if let Some(e) = &self.error {
            // Data is stale: say so on the bottom border.
            let r = Rect::new(
                area.x + 2,
                area.bottom() - 1,
                area.width.saturating_sub(4),
                1,
            );
            f.render_widget(Span::styled(format!(" ⚠ {e} "), theme::fg(theme::BAD)), r);
        }

        if self.view.len() > self.height {
            let mut sb = ScrollbarState::new(self.view.len().saturating_sub(self.height))
                .position(self.offset);
            f.render_stateful_widget(
                Scrollbar::new(ScrollbarOrientation::VerticalRight)
                    .begin_symbol(None)
                    .end_symbol(None)
                    .thumb_style(theme::fg(theme::DIM))
                    .track_style(theme::faint()),
                area.inner(ratatui::layout::Margin::new(0, 1)),
                &mut sb,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn natural_order() {
        let mut v = vec!["node-10", "node-2", "Node-1", "node-02a"];
        v.sort_by(|a, b| natural_cmp(a, b));
        assert_eq!(v, vec!["Node-1", "node-2", "node-02a", "node-10"]);
    }
}
