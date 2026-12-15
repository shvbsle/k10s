//! Streaming container logs: one pod (switch containers, previous logs) or
//! many pods interleaved, each line tagged with a coloured pod suffix.
//!
//! Streams run in background tasks (`k8s::logs::follow`) and send batches
//! of raw lines. The view keeps them in a bounded ring, classifies each line
//! once on arrival, and styles only the visible window when rendering.

use std::collections::VecDeque;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::Write as _;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use jiff::Timestamp;
use kube::api::Api;
use ratatui::Frame;
use ratatui::layout::{Margin, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{
    Block, BorderType, Paragraph, Scrollbar, ScrollbarOrientation, ScrollbarState,
};

use crate::k8s::logs::{self, Ev, LogMsg, Spec, StreamState, split_ts};
use crate::theme;
use crate::view::{Action, Ctx, Hint, Level, Payload, Tasks, View, ViewTx};

/// Lines kept in memory; older ones are dropped with a visible marker.
const CAP: usize = 50_000;
/// Longer lines are cut, so one giant JSON blob can't eat the memory budget.
const MAX_LINE: usize = 16 * 1024;
/// Streams followed at once in multi mode.
const MAX_STREAMS: usize = 20;
const MAX_TAG: usize = 20;

/// One stream to follow. `container: None` means the pod's default.
#[derive(Clone, Debug)]
pub struct LogTarget {
    pub namespace: String,
    pub pod: String,
    pub container: Option<String>,
    /// Prefix shown in multi mode (e.g. `rank-3`); defaults to the
    /// shortest unique suffix of the pod name.
    pub tag: Option<String>,
}

pub struct LogsView {
    title: String,
    multi: bool,
    targets: Vec<LogTarget>,
    /// Targets asked for, before the `MAX_STREAMS` cap.
    requested: usize,
    /// Single mode: the pod's containers, for `c`.
    containers: Vec<String>,
    /// Per stream: padded `tag │ ` prefix and its colour (multi mode only).
    tags: Vec<(String, Color)>,
    states: Vec<StreamState>,
    /// Per stream: lines arrived since the last "stream ended" separator,
    /// so a stream that keeps failing to connect adds just one.
    fresh: Vec<bool>,
    /// Per stream: the last error written into the log, so a stream that
    /// keeps failing the same way (image pull, pending pod) says why once
    /// instead of only ever showing "reconnecting".
    errors: Vec<Option<String>>,
    previous: bool,

    ring: Ring,
    filter: String,
    editing: bool,
    /// Absolute indices of lines matching `filter`; `None` when no filter.
    hits: Option<VecDeque<usize>>,

    top: usize,
    left: usize,
    height: usize,
    follow: bool,
    wrap: bool,
    timestamps: bool,

    generation: u64,
    tx: Option<ViewTx>,
    tasks: Tasks,
}

impl LogsView {
    /// Logs of one container. `containers` lists the pod's containers so
    /// the view can switch between them.
    pub fn new(
        namespace: String,
        pod: String,
        container: Option<String>,
        containers: Vec<String>,
    ) -> Self {
        let target = LogTarget {
            tag: None,
            namespace,
            pod: pod.clone(),
            container,
        };
        let mut v = Self::build(pod, vec![target], false);
        v.containers = containers;
        v
    }

    /// Interleaved logs of many pods (e.g. every rank of a training job),
    /// each line prefixed with a coloured pod tag.
    pub fn multi(title: String, targets: Vec<LogTarget>) -> Self {
        Self::build(title, targets, true)
    }

    fn build(title: String, mut targets: Vec<LogTarget>, multi: bool) -> Self {
        let requested = targets.len();
        targets.truncate(MAX_STREAMS);
        let tags = if multi {
            tag_cells(&targets)
        } else {
            Vec::new()
        };
        Self {
            title,
            multi,
            states: vec![StreamState::Connecting; targets.len()],
            fresh: vec![false; targets.len()],
            errors: vec![None; targets.len()],
            targets,
            requested,
            containers: Vec::new(),
            tags,
            previous: false,
            ring: Ring::new(CAP),
            filter: String::new(),
            editing: false,
            hits: None,
            top: 0,
            left: 0,
            height: 1,
            follow: true,
            wrap: false,
            timestamps: true,
            generation: 0,
            tx: None,
            tasks: Tasks::default(),
        }
    }

    /// (Re)start every stream from scratch, e.g. after a container switch.
    fn restart(&mut self, client: &kube::Client) {
        let Some(tx) = self.tx.clone() else { return };
        self.tasks = Tasks::default(); // aborts the old streams
        self.generation += 1;
        self.ring = Ring::new(CAP);
        self.hits = None;
        self.refilter();
        self.top = 0;
        self.follow = true;
        self.states = vec![StreamState::Connecting; self.targets.len()];
        self.fresh = vec![false; self.targets.len()];
        self.errors = vec![None; self.targets.len()];
        for (i, t) in self.targets.iter().enumerate() {
            let spec = Spec {
                pod: t.pod.clone(),
                container: t.container.clone(),
                previous: self.previous,
            };
            let api = Api::namespaced(client.clone(), &t.namespace);
            self.tasks
                .spawn(logs::follow(api, spec, tx.clone(), self.generation, i));
        }
    }

    // ------------------------------------------------------------ rows

    /// 1 when the "older lines dropped" marker occupies row 0.
    fn marker(&self) -> usize {
        usize::from(self.ring.dropped > 0)
    }

    fn rows(&self) -> usize {
        self.marker()
            + self
                .hits
                .as_ref()
                .map_or(self.ring.lines.len(), VecDeque::len)
    }

    fn max_top(&self) -> usize {
        self.rows().saturating_sub(self.height)
    }

    /// Absolute line index shown at `row`, if it's a line (not the marker).
    fn abs_at(&self, row: usize) -> Option<usize> {
        let i = row.checked_sub(self.marker())?;
        match &self.hits {
            Some(h) => h.get(i).copied(),
            None => (i < self.ring.lines.len()).then_some(self.ring.dropped + i),
        }
    }

    /// Row of the first visible line at or after absolute index `abs`.
    fn row_of(&self, abs: usize) -> usize {
        self.marker()
            + match &self.hits {
                Some(h) => h.partition_point(|&a| a < abs),
                None => abs.saturating_sub(self.ring.dropped),
            }
    }

    /// Keep the view pinned: to the bottom when following, otherwise to the
    /// line that was at the top before `f` changed the buffer.
    fn keep_anchor(&mut self, f: impl FnOnce(&mut Self)) {
        let anchor = self.abs_at(self.top);
        f(self);
        self.top = match anchor {
            _ if self.follow => self.max_top(),
            Some(a) => self.row_of(a),
            None => self.top,
        }
        .min(self.max_top());
    }

    fn push(&mut self, e: Entry) {
        let keep =
            !self.filter.is_empty() && e.sev != Sev::Marker && matches(e.msg(), &self.filter);
        let abs = self.ring.end();
        self.ring.push(e);
        if let Some(h) = &mut self.hits {
            while h.front().is_some_and(|&a| a < self.ring.dropped) {
                h.pop_front();
            }
            if keep {
                h.push_back(abs);
            }
        }
    }

    fn refilter(&mut self) {
        self.keep_anchor(|v| {
            v.hits = (!v.filter.is_empty()).then(|| {
                let base = v.ring.dropped;
                v.ring
                    .lines
                    .iter()
                    .enumerate()
                    .filter(|(_, e)| e.sev != Sev::Marker && matches(e.msg(), &v.filter))
                    .map(|(i, _)| base + i)
                    .collect()
            });
        });
    }

    fn scroll(&mut self, delta: isize) {
        if delta < 0 {
            self.follow = false;
        }
        self.top = self.top.saturating_add_signed(delta).min(self.max_top());
    }

    fn save(&self, ctx: &Ctx) {
        let name: String = self
            .title
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        let path =
            std::env::temp_dir().join(format!("k10s-{name}-{}.log", Timestamp::now().as_second()));
        let mut out = String::new();
        for e in &self.ring.lines {
            if let Some((tag, _)) = self.tags.get(e.stream) {
                out.push_str(tag);
            }
            out.push_str(&e.raw);
            out.push('\n');
        }
        // create_new: never follow a symlink someone planted in /tmp.
        let res = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .and_then(|mut f| f.write_all(out.as_bytes()));
        match res {
            Ok(()) => ctx.toast(
                Level::Info,
                format!(
                    "saved {} lines to {}",
                    self.ring.lines.len(),
                    path.display()
                ),
            ),
            Err(e) => ctx.toast(Level::Error, format!("save {}: {e}", path.display())),
        }
    }

    // ---------------------------------------------------------- render

    fn line(&self, row: usize) -> Line<'_> {
        let Some(e) = self.abs_at(row).and_then(|a| self.ring.get(a)) else {
            return Line::styled(
                format!("… {} older lines dropped", self.ring.dropped),
                theme::dim(),
            );
        };
        let mut spans = Vec::new();
        if let Some((tag, color)) = self.tags.get(e.stream) {
            spans.push(Span::styled(tag.as_str(), theme::fg(*color)));
        }
        if e.sev == Sev::Marker {
            spans.push(Span::styled(e.msg(), theme::faint()));
            return Line::from(spans);
        }
        if self.timestamps && e.msg_at > 0 {
            spans.push(Span::styled(short_ts(&e.raw[..e.msg_at]), theme::faint()));
            spans.push(Span::raw(" "));
        }
        let base = match e.sev {
            Sev::Error => theme::fg(theme::BAD),
            Sev::Warn => theme::fg(theme::WARN),
            _ => theme::fg(theme::FG),
        };
        let hl = Style::new()
            .bg(theme::SEL_BG)
            .fg(theme::ACCENT)
            .add_modifier(Modifier::BOLD);
        let msg = e.msg();
        let mut at = 0;
        if !self.filter.is_empty() {
            while let Some(i) = find(msg, &self.filter, at) {
                let end = i + self.filter.len();
                spans.push(Span::styled(&msg[at..i], base));
                spans.push(Span::styled(&msg[i..end], hl));
                at = end;
            }
        }
        spans.push(Span::styled(&msg[at..], base));
        Line::from(spans)
    }

    /// The rows that fit in `height`: from `top` down, or bottom-up when
    /// following so wrapped lines never push the newest line off screen.
    fn window(&self, width: usize, height: usize) -> Vec<Line<'_>> {
        let expand = |row| {
            let l = self.line(row);
            if self.wrap {
                wrap_line(l, width)
            } else {
                vec![l]
            }
        };
        if self.follow {
            let mut out = Vec::new();
            for row in (0..self.rows()).rev() {
                if out.len() >= height {
                    break;
                }
                out.extend(expand(row).into_iter().rev());
            }
            out.truncate(height);
            out.reverse();
            out
        } else {
            let mut out = Vec::new();
            for row in self.top..self.rows() {
                if out.len() >= height {
                    break;
                }
                out.extend(expand(row));
            }
            out.truncate(height);
            out
        }
    }

    fn state_spans(&self) -> Vec<Span<'static>> {
        let count = |f: fn(&StreamState) -> bool| self.states.iter().filter(|s| f(s)).count();
        let live = count(|s| *s == StreamState::Live);
        let retry = count(|s| matches!(s, StreamState::Reconnecting(_)));
        let failed = count(|s| matches!(s, StreamState::Error(_)));
        let mut out = Vec::new();
        if !self.multi {
            let (text, style) = match self.states.first() {
                _ if !self.follow => ("○ paused".to_string(), theme::dim()),
                Some(StreamState::Live) => ("● live".into(), theme::fg(theme::OK)),
                Some(StreamState::Reconnecting(d)) => (
                    format!("◌ reconnecting in {}s", d.as_secs()),
                    theme::fg(theme::WARN),
                ),
                // The full message is in the body (or was, before lines came).
                Some(StreamState::Error(_)) => ("✕ error".into(), theme::fg(theme::BAD)),
                Some(StreamState::Done) => ("■ end of log".into(), theme::dim()),
                _ => ("◌ connecting".into(), theme::dim()),
            };
            out.push(Span::styled(text, style));
            return out;
        }
        let n = self.states.len();
        let (text, style) = if self.follow {
            (format!("● {live}/{n} live"), theme::fg(theme::OK))
        } else {
            (format!("○ paused · {live}/{n} live"), theme::dim())
        };
        out.push(Span::styled(text, style));
        if retry > 0 {
            out.push(Span::styled(
                format!(" · ◌ {retry} reconnecting"),
                theme::fg(theme::WARN),
            ));
        }
        if failed > 0 {
            out.push(Span::styled(
                format!(" · ✕ {failed} error"),
                theme::fg(theme::BAD),
            ));
        }
        out
    }

    fn block_title(&self) -> Line<'static> {
        let mut spans = vec![Span::styled(
            format!(" {}", self.title),
            theme::bold(theme::FG),
        )];
        if let Some(c) = self.targets.first().and_then(|t| t.container.as_ref())
            && !self.multi
        {
            spans.push(Span::styled(format!(" › {c}"), theme::fg(theme::ACCENT)));
        }
        if self.multi {
            let n = if self.requested > self.targets.len() {
                format!(" {} of {} pods", self.targets.len(), self.requested)
            } else {
                format!(" {} pods", self.targets.len())
            };
            spans.push(Span::styled(n, theme::dim()));
        }
        spans.push(Span::raw("  "));
        spans.extend(self.state_spans());
        for (on, label) in [(self.previous, "previous"), (self.wrap, "wrap")] {
            if on {
                spans.push(Span::styled(format!("  [{label}]"), theme::dim()));
            }
        }
        if self.editing || !self.filter.is_empty() {
            spans.push(Span::styled("  /", theme::key()));
            spans.push(Span::styled(self.filter.clone(), theme::bold(theme::FG)));
            if self.editing {
                spans.push(Span::styled("▏", theme::fg(theme::ACCENT)));
            }
            let n = self.hits.as_ref().map_or(0, VecDeque::len);
            spans.push(Span::styled(format!(" ({n} matches)"), theme::dim()));
        }
        spans.push(Span::raw(" "));
        Line::from(spans)
    }

    /// What to show while the buffer is empty.
    fn placeholder(&self) -> Line<'static> {
        let text = match self.states.first() {
            None => "no pods to follow".to_string(),
            Some(StreamState::Error(e)) if !self.multi => e.clone(),
            Some(StreamState::Done) => "no output".into(),
            _ if !self.filter.is_empty() && !self.ring.lines.is_empty() => {
                "no matching lines".into()
            }
            _ => "waiting for output…".into(),
        };
        Line::styled(format!(" {text}"), theme::dim())
    }
}

impl View for LogsView {
    fn title(&self) -> String {
        format!("logs {}", self.title)
    }

    fn hints(&self) -> Vec<Hint> {
        let mut h = vec![
            ("f", "follow"),
            ("w", "wrap"),
            ("t", "time"),
            ("/", "filter"),
        ];
        if !self.multi {
            if self.containers.len() > 1 {
                h.push(("c", "container"));
            }
            h.push(("p", "previous"));
        }
        h.push(("^s", "save"));
        h.push(("h/l", "pan"));
        h
    }

    fn start(&mut self, ctx: &Ctx, tx: ViewTx) {
        self.tx = Some(tx);
        self.restart(&ctx.client);
    }

    fn on_msg(&mut self, payload: Payload) {
        let Ok(msg) = payload.downcast::<LogMsg>() else {
            return;
        };
        if msg.generation != self.generation || msg.stream >= self.states.len() {
            return;
        }
        let stream = msg.stream;
        match msg.ev {
            Ev::Lines(lines) => self.keep_anchor(|v| {
                v.fresh[stream] = true;
                v.errors[stream] = None;
                for raw in lines {
                    v.push(Entry::new(stream, raw));
                }
            }),
            Ev::State(state) => {
                if let StreamState::Error(e) = &state
                    && self.errors[stream].as_ref() != Some(e)
                {
                    self.errors[stream] = Some(e.clone());
                    let text = format!("──── {e} ────");
                    self.keep_anchor(|v| v.push(Entry::marker(stream, &text)));
                }
                if matches!(state, StreamState::Reconnecting(_)) && self.fresh[stream] {
                    self.fresh[stream] = false;
                    self.keep_anchor(|v| {
                        v.push(Entry::marker(
                            stream,
                            "──── stream ended, reconnecting ────",
                        ))
                    });
                }
                self.states[stream] = state;
            }
        }
    }

    fn on_key(&mut self, key: KeyEvent, ctx: &Ctx) -> Action {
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
                KeyCode::Char(c) => self.filter.push(c),
                _ => return Action::None,
            }
            self.refilter();
            return Action::None;
        }
        let page = self.height as isize;
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Char('s') if ctrl => self.save(ctx),
            KeyCode::Char('f') if ctrl => self.scroll(page),
            KeyCode::Char('b') if ctrl => self.scroll(-page),
            KeyCode::Char('d') if ctrl => self.scroll(page / 2),
            KeyCode::Char('u') if ctrl => self.scroll(-page / 2),
            _ if ctrl => return Action::Unhandled,
            KeyCode::Char('f') => {
                self.follow = !self.follow;
                if self.follow {
                    self.top = self.max_top();
                }
            }
            KeyCode::Char('w') => self.wrap = !self.wrap,
            KeyCode::Char('t') => self.timestamps = !self.timestamps,
            KeyCode::Char('/') => {
                self.editing = true;
                self.filter.clear();
                self.refilter();
            }
            KeyCode::Esc if !self.filter.is_empty() => {
                self.filter.clear();
                self.refilter();
            }
            KeyCode::Char('c') if !self.multi && self.containers.len() > 1 => {
                let t = &mut self.targets[0];
                let i = t
                    .container
                    .as_ref()
                    .and_then(|c| self.containers.iter().position(|x| x == c))
                    .map_or(0, |i| (i + 1) % self.containers.len());
                t.container = Some(self.containers[i].clone());
                self.restart(&ctx.client);
            }
            KeyCode::Char('p') if !self.multi => {
                self.previous = !self.previous;
                self.restart(&ctx.client);
            }
            KeyCode::Down | KeyCode::Char('j') => self.scroll(1),
            KeyCode::Up | KeyCode::Char('k') => self.scroll(-1),
            KeyCode::PageDown | KeyCode::Char(' ') => self.scroll(page),
            KeyCode::PageUp => self.scroll(-page),
            KeyCode::Home | KeyCode::Char('g') => {
                self.follow = false;
                self.top = 0;
            }
            KeyCode::End | KeyCode::Char('G') => {
                self.follow = true;
                self.top = self.max_top();
            }
            KeyCode::Left | KeyCode::Char('h') => self.left = self.left.saturating_sub(8),
            KeyCode::Right | KeyCode::Char('l') => self.left += 8,
            _ => return Action::Unhandled,
        }
        Action::None
    }

    fn set_area(&mut self, area: Rect) {
        self.height = area.height.saturating_sub(2).max(1) as usize;
        self.top = if self.follow {
            self.max_top()
        } else {
            self.top.min(self.max_top())
        };
    }

    fn render(&self, f: &mut Frame, area: Rect, _ctx: &Ctx) {
        let bottom = if self.follow {
            self.rows()
        } else {
            (self.top + self.height).min(self.rows())
        };
        let block = Block::bordered()
            .border_type(BorderType::Rounded)
            .border_style(theme::faint())
            .title(self.block_title())
            .title_bottom(
                Line::styled(format!(" {bottom}/{} ", self.rows()), theme::dim()).right_aligned(),
            );
        let inner = block.inner(area);
        f.render_widget(block, area);

        if self.rows() == 0 {
            f.render_widget(self.placeholder(), inner);
            return;
        }
        let mut p = Paragraph::new(self.window(inner.width as usize, inner.height as usize));
        if !self.wrap {
            p = p.scroll((0, self.left.min(u16::MAX as usize) as u16));
        }
        f.render_widget(p, inner);

        if self.rows() > self.height {
            let pos = if self.follow {
                self.max_top()
            } else {
                self.top
            };
            let mut sb = ScrollbarState::new(self.max_top()).position(pos);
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

    fn captures_input(&self) -> bool {
        self.editing
    }

    fn namespaced(&self) -> bool {
        false
    }
}

// ------------------------------------------------------------- lines

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Sev {
    Plain,
    Warn,
    Error,
    /// Our own separator lines (stream ended, …).
    Marker,
}

struct Entry {
    stream: usize,
    /// The line as received, timestamp included (that's what gets saved).
    raw: String,
    /// Byte offset where the message starts, after the timestamp.
    msg_at: usize,
    sev: Sev,
}

impl Entry {
    fn new(stream: usize, mut raw: String) -> Self {
        if raw.len() > MAX_LINE {
            let mut cut = MAX_LINE;
            while !raw.is_char_boundary(cut) {
                cut -= 1;
            }
            raw.truncate(cut);
            raw.push('…');
        }
        raw.truncate(raw.trim_end_matches(['\n', '\r']).len());
        if raw.contains('\t') {
            raw = raw.replace('\t', "    ");
        }
        let msg_at = raw.len() - split_ts(&raw).1.len();
        let sev = classify(&raw[msg_at..]);
        Self {
            stream,
            raw,
            msg_at,
            sev,
        }
    }

    fn marker(stream: usize, text: &str) -> Self {
        Self {
            stream,
            raw: text.to_string(),
            msg_at: 0,
            sev: Sev::Marker,
        }
    }

    fn msg(&self) -> &str {
        &self.raw[self.msg_at..]
    }
}

/// Error/warning by the usual markers. Deliberately simple: a whole-line
/// tint, not a parser for every logging format.
fn classify(msg: &str) -> Sev {
    const ERROR: &[&str] = &[
        "ERROR",
        "FATAL",
        "CRITICAL",
        "PANIC",
        "panic:",
        "panicked",
        "Traceback",
        "level=error",
        "level=fatal",
        "\"level\":\"error\"",
        "\"level\":\"fatal\"",
    ];
    const WARN: &[&str] = &["WARN", "level=warn", "\"level\":\"warn"];
    if ERROR.iter().any(|k| msg.contains(k)) {
        Sev::Error
    } else if WARN.iter().any(|k| msg.contains(k)) {
        Sev::Warn
    } else {
        Sev::Plain
    }
}

/// `2026-12-15T02:40:34.300492326Z ` → `02:40:34.300 `. Kubelet always
/// writes UTC, so the date and zone are noise on screen (saved files keep it).
fn short_ts(ts: &str) -> &str {
    ts.get(11..23).unwrap_or(ts.trim_end())
}

/// Smart case: case-insensitive unless the query has an uppercase letter.
/// ASCII folding keeps byte offsets identical, so matches can be sliced.
fn find(hay: &str, q: &str, from: usize) -> Option<usize> {
    if q.is_empty() || from > hay.len() {
        return None;
    }
    if q.chars().any(|c| c.is_uppercase()) {
        return hay[from..].find(q).map(|i| i + from);
    }
    hay.as_bytes()[from..]
        .windows(q.len())
        .position(|w| w.eq_ignore_ascii_case(q.as_bytes()))
        .map(|i| i + from)
}

fn matches(hay: &str, q: &str) -> bool {
    find(hay, q, 0).is_some()
}

/// Hard-wraps a line every `width` chars, keeping span styles. Done by hand
/// (not `Paragraph::wrap`) so the row count is known for bottom anchoring.
/// ponytail: counts chars, not display width; wide CJK/emoji may overflow.
fn wrap_line(line: Line<'_>, width: usize) -> Vec<Line<'static>> {
    let width = width.max(1);
    let mut rows = vec![Line::default()];
    let mut col = 0;
    for span in &line.spans {
        let mut rest: &str = &span.content;
        while !rest.is_empty() {
            if col == width {
                rows.push(Line::default());
                col = 0;
            }
            let take = rest
                .char_indices()
                .nth(width - col)
                .map_or(rest.len(), |(i, _)| i);
            col += rest[..take].chars().count();
            let part = Span::styled(rest[..take].to_string(), span.style);
            rows.last_mut().expect("starts non-empty").spans.push(part);
            rest = &rest[take..];
        }
    }
    rows
}

/// Fixed-capacity line store. Indices are absolute: they keep counting
/// after old lines are dropped, so filter hits stay valid.
struct Ring {
    lines: VecDeque<Entry>,
    /// Lines dropped off the front so far.
    dropped: usize,
    cap: usize,
}

impl Ring {
    fn new(cap: usize) -> Self {
        Self {
            lines: VecDeque::new(),
            dropped: 0,
            cap,
        }
    }

    fn push(&mut self, e: Entry) {
        if self.lines.len() == self.cap {
            self.lines.pop_front();
            self.dropped += 1;
        }
        self.lines.push_back(e);
    }

    fn end(&self) -> usize {
        self.dropped + self.lines.len()
    }

    fn get(&self, abs: usize) -> Option<&Entry> {
        self.lines.get(abs.checked_sub(self.dropped)?)
    }
}

// -------------------------------------------------------------- tags

/// `tag │ ` prefix and stable colour per target, padded to one width.
fn tag_cells(targets: &[LogTarget]) -> Vec<(String, Color)> {
    let pods: Vec<&str> = targets.iter().map(|t| t.pod.as_str()).collect();
    let names: Vec<String> = short_names(&pods)
        .into_iter()
        .zip(targets)
        .map(|(tag, t)| {
            let shared = pods.iter().filter(|p| **p == t.pod).count() > 1;
            let tag = t.tag.clone().unwrap_or(tag);
            match &t.container {
                Some(c) if shared => format!("{tag}/{c}"),
                _ => tag,
            }
        })
        .collect();
    let w = names.iter().map(|n| n.chars().count()).max().unwrap_or(0);
    names
        .into_iter()
        .zip(&pods)
        .map(|(n, pod)| (format!("{n:>w$} │ "), pod_color(pod)))
        .collect()
}

/// Shortest dash-separated suffix that tells each pod apart from the others
/// (`job-rank-0` → `rank-0`). A bare number or 1–2 char suffix grows by one
/// more segment so the tag still says something.
fn short_names(pods: &[&str]) -> Vec<String> {
    pods.iter()
        .map(|&pod| {
            let segs: Vec<&str> = pod.split('-').collect();
            let tag = (1..=segs.len())
                .map(|k| segs[segs.len() - k..].join("-"))
                .find(|s| {
                    let terse = s.len() <= 2 || s.chars().all(|c| c.is_ascii_digit());
                    let unique = pods
                        .iter()
                        .filter(|&&o| o != pod)
                        .all(|o| o != s && !o.ends_with(&format!("-{s}")));
                    (!terse || s.len() == pod.len()) && unique
                })
                .unwrap_or_else(|| pod.to_string());
            let skip = tag.chars().count().saturating_sub(MAX_TAG);
            tag.chars().skip(skip).collect()
        })
        .collect()
}

fn pod_color(pod: &str) -> Color {
    let mut h = DefaultHasher::new();
    pod.hash(&mut h);
    theme::TAGS[(h.finish() % theme::TAGS.len() as u64) as usize]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(s: &str) -> Entry {
        Entry::new(0, s.to_string())
    }

    #[test]
    fn ring_drops_oldest_and_keeps_absolute_indices() {
        let mut r = Ring::new(3);
        for i in 0..5 {
            r.push(entry(&i.to_string()));
        }
        assert_eq!(r.dropped, 2);
        assert_eq!(r.end(), 5);
        assert!(r.get(1).is_none());
        assert_eq!(r.get(2).unwrap().raw, "2");
        assert_eq!(r.get(4).unwrap().raw, "4");
        assert!(r.get(5).is_none());
    }

    #[test]
    fn entry_splits_timestamp_and_classifies() {
        let e = entry("2026-12-15T02:40:34.300492326Z FATAL: s3 timeout\n");
        assert_eq!(e.msg(), "FATAL: s3 timeout");
        assert_eq!(e.sev, Sev::Error);
        assert_eq!(short_ts(&e.raw[..e.msg_at]), "02:40:34.300");
        let e = entry("no ts\there");
        assert_eq!((e.msg_at, e.msg()), (0, "no ts    here"));
    }

    #[test]
    fn classifies_severity() {
        assert_eq!(classify("thread 'main' panicked at src/x.rs"), Sev::Error);
        assert_eq!(classify("level=error msg=boom"), Sev::Error);
        assert_eq!(classify("WARNING: low disk"), Sev::Warn);
        assert_eq!(classify("step 415 loss=0.407 errors=0"), Sev::Plain);
    }

    #[test]
    fn smart_case_find() {
        assert_eq!(find("GET /v1 200", "get", 0), Some(0));
        assert_eq!(find("get /v1 200", "GET", 0), None);
        assert_eq!(find("a-b-a", "a", 1), Some(4));
        assert!(matches("Loss=0.4", "loss"));
        assert!(!matches("anything", ""));
    }

    #[test]
    fn wraps_by_chars_keeping_styles() {
        let line = Line::from(vec![Span::raw("abc"), Span::styled("defgh", theme::dim())]);
        let rows = wrap_line(line, 4);
        let text: Vec<String> = rows.iter().map(|l| l.to_string()).collect();
        assert_eq!(text, ["abcd", "efgh"]);
        assert_eq!(rows[1].spans[0].style, theme::dim());
    }

    #[test]
    fn tags_use_shortest_unique_suffix() {
        assert_eq!(
            short_names(&["job-rank-0", "job-rank-1"]),
            ["rank-0", "rank-1"]
        );
        assert_eq!(
            short_names(&["llama-pretrain-0-pv8sn", "llama-pretrain-1-4gnc7"]),
            ["pv8sn", "4gnc7"]
        );
        assert_eq!(short_names(&["a-x-web", "b-x-web"]), ["a-x-web", "b-x-web"]);
        assert_eq!(short_names(&["solo"]), ["solo"]);
    }

    #[test]
    fn same_pod_twice_gets_container_suffix() {
        let t = |c: &str| LogTarget {
            tag: None,
            namespace: "ml".into(),
            pod: "inference-54bf7dcd65-b2d2g".into(),
            container: Some(c.into()),
        };
        let cells = tag_cells(&[t("server"), t("metrics-sidecar")]);
        assert_eq!(cells[0].0, "         b2d2g/server │ ");
        assert_eq!(cells[1].0, "b2d2g/metrics-sidecar │ ");
        assert_eq!(cells[0].1, cells[1].1);
    }

    #[test]
    fn filter_hits_survive_ring_drops() {
        let mut v = LogsView::multi("t".into(), Vec::new());
        v.ring = Ring::new(4);
        v.filter = "x".into();
        v.refilter();
        for s in ["x1", "a", "x2", "b", "x3", "x4"] {
            v.push(entry(s));
        }
        // x1 was dropped; marker row + three hits.
        assert_eq!(v.hits.as_ref().unwrap(), &[2, 4, 5]);
        assert_eq!(v.rows(), 4);
        assert_eq!(v.abs_at(1), Some(2));
        assert_eq!(v.row_of(4), 2);
    }
}
