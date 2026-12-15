//! The main loop: owns the navigation stack, routes messages to views,
//! and draws the chrome (header, footer, command palette, modals).

use std::time::{Duration, Instant};

use anyhow::Result;
use crossterm::event::{Event, EventStream, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use futures::StreamExt;
use k8s_openapi::api::core::v1::Namespace;
use kube::ResourceExt;
use kube::runtime::reflector::Store;
use kube::runtime::watcher;
use ratatui::DefaultTerminal;
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Clear, Paragraph, Wrap};
use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};

use crate::k8s::{self, Cluster, watch};
use crate::theme;
use crate::view::{Action, Confirm, Ctx, Level, Msg, Tasks, View, ViewId, ViewTx};
use crate::views::{self, cluster::ContextsView, fleet};

const TOAST_TTL: Duration = Duration::from_secs(5);
const HEALTH_EVERY: Duration = Duration::from_secs(15);

struct Entry {
    id: ViewId,
    view: Box<dyn View>,
}

enum Mode {
    Normal,
    Command(String),
    /// Help modal, scrolled down this many lines.
    Help(u16),
    Confirm(Confirm),
}

pub struct App {
    ctx: Ctx,
    rx: UnboundedReceiver<Msg>,
    stack: Vec<Entry>,
    next_id: ViewId,
    mode: Mode,
    toast: Option<(Level, String, Instant)>,
    /// API server version, or the last probe error.
    server: Result<String, String>,
    history: Vec<String>,
    history_pos: usize,
    /// Tab cycling: the typed prefix and the index of the candidate shown.
    tab: Option<(String, usize)>,
    /// Namespaces, for `:ns <tab>` completion.
    namespaces: Option<Store<Namespace>>,
    app_tasks: Tasks,
    body: Rect,
    quit: bool,
}

impl App {
    pub fn new(cluster: Cluster, namespace: Option<String>) -> Self {
        let (tx, rx) = unbounded_channel();
        let ctx = Ctx {
            client: cluster.client,
            namespace,
            context: cluster.context,
            tx,
        };
        let mut app = Self {
            ctx,
            rx,
            stack: Vec::new(),
            next_id: 0,
            mode: Mode::Normal,
            toast: None,
            server: Err("connecting…".into()),
            history: Vec::new(),
            history_pos: 0,
            tab: None,
            namespaces: None,
            app_tasks: Tasks::default(),
            body: Rect::default(),
            quit: false,
        };
        app.start_app_tasks();
        app.push(Box::new(fleet::new()));
        app
    }

    fn start_app_tasks(&mut self) {
        self.app_tasks = Tasks::default();
        let client = self.ctx.client.clone();
        let tx = self.ctx.tx.clone();
        self.app_tasks.spawn(async move {
            loop {
                let r = client
                    .apiserver_version()
                    .await
                    .map(|v| v.git_version)
                    .map_err(|e| e.to_string());
                if tx.send(Msg::Health(r)).is_err() {
                    break;
                }
                tokio::time::sleep(HEALTH_EVERY).await;
            }
        });
        // Completion only; the view router ignores id 0.
        let api = kube::Api::<Namespace>::all(self.ctx.client.clone());
        self.namespaces = Some(watch::reflect(
            api,
            watcher::Config::default(),
            ViewTx::new(0, self.ctx.tx.clone()),
            &mut self.app_tasks,
        ));
    }

    fn alloc_id(&mut self) -> ViewId {
        self.next_id += 1;
        self.next_id
    }

    fn push(&mut self, mut view: Box<dyn View>) {
        let id = self.alloc_id();
        view.start(&self.ctx, ViewTx::new(id, self.ctx.tx.clone()));
        view.set_area(self.body);
        self.stack.push(Entry { id, view });
    }

    /// Restart namespaced views with fresh ids, so nothing from the old
    /// namespace can arrive after the switch.
    fn restart_namespaced(&mut self) {
        for i in 0..self.stack.len() {
            if self.stack[i].view.namespaced() {
                let id = self.alloc_id();
                let e = &mut self.stack[i];
                e.id = id;
                e.view
                    .start(&self.ctx, ViewTx::new(id, self.ctx.tx.clone()));
            }
        }
    }

    pub async fn run(mut self, terminal: &mut DefaultTerminal) -> Result<()> {
        let mut events = EventStream::new();
        let mut tick = tokio::time::interval(Duration::from_secs(1));
        while !self.quit {
            terminal.draw(|f| self.draw(f))?;
            let mut suspend = None;
            tokio::select! {
                ev = events.next() => match ev {
                    Some(Ok(Event::Key(k))) if k.kind != KeyEventKind::Release => suspend = self.on_key(k),
                    Some(Ok(Event::Resize(..))) => {}
                    Some(Ok(_)) => continue,
                    Some(Err(e)) => return Err(e.into()),
                    None => break,
                },
                Some(msg) = self.rx.recv() => {
                    self.on_msg(msg);
                    // Drain everything queued so one frame covers a burst.
                    while let Ok(msg) = self.rx.try_recv() {
                        self.on_msg(msg);
                    }
                }
                _ = tick.tick() => {
                    if self.toast.as_ref().is_some_and(|t| t.2.elapsed() > TOAST_TTL) {
                        self.toast = None;
                    }
                }
            }
            if let Some(mut cmd) = suspend {
                // Give the terminal to the child; our event reader must not
                // compete with it for stdin.
                drop(events);
                ratatui::restore();
                let status = cmd.status();
                *terminal = ratatui::init();
                // Not `terminal.clear()`: it queries the cursor position,
                // which times out and killed the app after every exec/edit.
                ratatui::backend::Backend::clear(terminal.backend_mut())?;
                events = EventStream::new();
                match status {
                    Ok(s) if s.success() => {}
                    Ok(s) => self.toast(Level::Warn, format!("{} exited: {s}", program(&cmd))),
                    Err(e) => self.toast(Level::Error, format!("{}: {e}", program(&cmd))),
                }
            }
        }
        Ok(())
    }

    fn toast(&mut self, level: Level, text: String) {
        self.toast = Some((level, text, Instant::now()));
    }

    fn on_msg(&mut self, msg: Msg) {
        match msg {
            Msg::View(id, payload) => {
                if let Some(e) = self.stack.iter_mut().find(|e| e.id == id) {
                    e.view.on_msg(payload);
                }
            }
            Msg::Toast(level, text) => self.toast(level, text),
            Msg::Health(r) => self.server = r,
            Msg::Connected(r) => match *r {
                Ok(cluster) => {
                    self.ctx.client = cluster.client;
                    self.ctx.context = cluster.context;
                    self.ctx.namespace = cluster.namespace;
                    self.server = Err("connecting…".into());
                    self.stack.clear();
                    self.start_app_tasks();
                    self.push(Box::new(fleet::new()));
                    self.toast(Level::Info, format!("switched to {}", self.ctx.context));
                }
                Err(e) => self.toast(Level::Error, e),
            },
        }
    }

    /// Returns a command to run with the terminal suspended, if any.
    fn on_key(&mut self, key: KeyEvent) -> Option<std::process::Command> {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if ctrl && key.code == KeyCode::Char('c') {
            self.quit = true;
            return None;
        }
        match std::mem::replace(&mut self.mode, Mode::Normal) {
            Mode::Help(top) => {
                // j/k scroll when it doesn't fit; any other key closes.
                match key.code {
                    KeyCode::Char('j') | KeyCode::Down => self.mode = Mode::Help(top + 1),
                    KeyCode::Char('k') | KeyCode::Up => {
                        self.mode = Mode::Help(top.saturating_sub(1))
                    }
                    _ => {}
                }
                return None;
            }
            Mode::Confirm(c) => {
                if matches!(key.code, KeyCode::Char('y' | 'Y')) {
                    (c.on_yes)(&self.ctx);
                }
                return None;
            }
            Mode::Command(input) => {
                self.on_command_key(input, key);
                return None;
            }
            Mode::Normal => {}
        }

        let captured = self.stack.last().is_some_and(|e| e.view.captures_input());
        if !captured {
            match key.code {
                KeyCode::Char(':') => {
                    self.mode = Mode::Command(String::new());
                    self.history_pos = self.history.len();
                    return None;
                }
                KeyCode::Char('?') => {
                    self.mode = Mode::Help(0);
                    return None;
                }
                KeyCode::Char('q') => {
                    self.pop_or_quit();
                    return None;
                }
                _ => {}
            }
        }

        let action = match self.stack.last_mut() {
            Some(e) => e.view.on_key(key, &self.ctx),
            None => Action::Unhandled,
        };
        if matches!(action, Action::Unhandled) && key.code == KeyCode::Esc && self.stack.len() > 1 {
            self.stack.pop();
            return None;
        }
        self.apply(action)
    }

    fn pop_or_quit(&mut self) {
        if self.stack.len() > 1 {
            self.stack.pop();
        } else {
            self.quit = true;
        }
    }

    fn apply(&mut self, action: Action) -> Option<std::process::Command> {
        match action {
            Action::None => {}
            Action::Unhandled => {}
            Action::Push(v) => self.push(v),
            Action::Command(c) => self.run_command(&c),
            Action::Confirm(c) => self.mode = Mode::Confirm(c),
            Action::Suspend(c) => return Some(c),
        }
        None
    }

    fn on_command_key(&mut self, mut input: String, key: KeyEvent) {
        if !matches!(key.code, KeyCode::Tab | KeyCode::Right) {
            self.tab = None;
        }
        match key.code {
            KeyCode::Esc => return,
            KeyCode::Enter => {
                let line = input.trim().to_string();
                if !line.is_empty() {
                    self.history.retain(|h| h != &line);
                    self.history.push(line.clone());
                    self.run_command(&line);
                }
                return;
            }
            KeyCode::Tab | KeyCode::Right => {
                // Repeated Tab cycles through every candidate for what was
                // typed, e.g. `:ns k` -> k10s, kube-node-lease, kube-public...
                let (prefix, i) = match self.tab.take() {
                    Some((p, i)) if self.candidates(&p).get(i) == Some(&input) => (p, i + 1),
                    _ => (input.clone(), 0),
                };
                let c = self.candidates(&prefix);
                if !c.is_empty() {
                    input = c[i % c.len()].clone();
                    self.tab = Some((prefix, i % c.len()));
                }
                self.mode = Mode::Command(input);
                return;
            }
            KeyCode::Up if self.history_pos > 0 => {
                self.history_pos -= 1;
                input = self.history[self.history_pos].clone();
            }
            KeyCode::Down if self.history_pos < self.history.len() => {
                self.history_pos += 1;
                input = self
                    .history
                    .get(self.history_pos)
                    .cloned()
                    .unwrap_or_default();
            }
            KeyCode::Backspace => {
                if input.pop().is_none() {
                    return;
                }
            }
            KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => input.clear(),
            KeyCode::Char(c) => input.push(c),
            _ => {}
        }
        self.mode = Mode::Command(input);
    }

    /// Completion candidates for the current input.
    fn candidates(&self, input: &str) -> Vec<String> {
        let (head, arg) = match input.split_once(' ') {
            Some((h, a)) => (h, Some(a)),
            None => (input, None),
        };
        match arg {
            None => {
                let mut names: Vec<&str> = views::COMMANDS
                    .iter()
                    .flat_map(|c| c.names.iter().copied())
                    .chain(["ns", "ctx", "contexts", "quit"])
                    .filter(|n| n.starts_with(head))
                    .collect();
                names.sort_by_key(|n| n.len());
                names.into_iter().map(String::from).collect()
            }
            Some(a) => {
                let pool: Vec<String> = if head == "ctx" {
                    k8s::contexts().map(|(n, _)| n).unwrap_or_default()
                } else if head == "ns"
                    || views::find(head).is_some_and(|c| c.names[0] != "namespaces")
                {
                    let mut v: Vec<String> = self
                        .namespaces
                        .iter()
                        .flat_map(|s| s.state())
                        .map(|n| n.name_any())
                        .collect();
                    v.push("all".into());
                    v.sort();
                    v
                } else {
                    Vec::new()
                };
                pool.into_iter()
                    .filter(|p| p.starts_with(a))
                    .map(|p| format!("{head} {p}"))
                    .collect()
            }
        }
    }

    fn complete(&self, input: &str) -> Option<String> {
        self.candidates(input).into_iter().next()
    }

    pub fn run_command(&mut self, line: &str) {
        for part in line.split(';') {
            self.run_one(part.trim());
        }
    }

    fn run_one(&mut self, line: &str) {
        let mut words = line.split_whitespace();
        let Some(head) = words.next() else { return };
        let arg = words.next();
        match head {
            "q" | "quit" | "exit" | "q!" => self.quit = true,
            "ns" | "namespace" if arg.is_some() => self.set_namespace(arg.unwrap_or_default()),
            "ns" => self.open_root(Box::new(views::cluster::namespaces())),
            "ctx" | "context" | "contexts" => match arg {
                Some(name) => {
                    let name = name.to_string();
                    let tx = self.ctx.tx.clone();
                    self.toast(Level::Info, format!("connecting to {name}…"));
                    tokio::spawn(async move {
                        let r = k8s::connect(Some(name)).await.map_err(|e| format!("{e:#}"));
                        let _ = tx.send(Msg::Connected(Box::new(r)));
                    });
                }
                None => {
                    let v = ContextsView::new(&self.ctx.context);
                    self.open_root(Box::new(v));
                }
            },
            _ => match views::find(head) {
                Some(cmd) => {
                    if let Some(ns) = arg {
                        self.set_namespace(ns);
                    }
                    if cmd.names[0] == "fleet" {
                        self.stack.truncate(1);
                    } else {
                        self.open_root((cmd.make)());
                    }
                }
                // Anything else is looked up as an API resource (CRDs too).
                None => {
                    if let Some(ns) = arg {
                        self.set_namespace(ns);
                    }
                    self.open_root(Box::new(views::generic::GenericView::new(head)));
                }
            },
        }
    }

    /// Commands jump: the fleet stays as the root (keeping its history
    /// warm), and the new view sits directly on top of it.
    fn open_root(&mut self, view: Box<dyn View>) {
        self.stack.truncate(1);
        self.push(view);
    }

    fn set_namespace(&mut self, ns: &str) {
        let ns = match ns {
            "all" | "*" | "-A" | "--all" => None,
            n => Some(n.to_string()),
        };
        if ns != self.ctx.namespace {
            self.ctx.namespace = ns;
            self.restart_namespaced();
        }
    }

    // ---------------------------------------------------------------- draw

    fn draw(&mut self, f: &mut Frame) {
        let [header, body, footer] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Min(1),
            Constraint::Length(1),
        ])
        .areas(f.area());
        if body != self.body {
            self.body = body;
            for e in &mut self.stack {
                e.view.set_area(body);
            }
        }
        self.draw_header(f, header);
        if let Some(e) = self.stack.last() {
            e.view.render(f, body, &self.ctx);
        }
        self.draw_footer(f, footer);
        match &self.mode {
            Mode::Help(top) => self.draw_help(f, body, *top),
            Mode::Confirm(c) => draw_confirm(f, body, &c.prompt),
            _ => {}
        }
    }

    fn draw_header(&self, f: &mut Frame, area: Rect) {
        let sep = Span::styled("  ", Style::new());
        let mut left = vec![
            Span::styled(
                " =^.^= k10s ",
                Style::new().bg(theme::ACCENT).fg(theme::PANEL_BG).bold(),
            ),
            sep.clone(),
            Span::styled("⎈ ", theme::fg(theme::CPU)),
            Span::styled(self.ctx.context.clone(), theme::bold(theme::FG)),
            sep.clone(),
            Span::styled("ns ", theme::dim()),
            Span::styled(self.ctx.ns_label().to_string(), theme::bold(theme::ACCENT)),
        ];
        let right = match &self.server {
            Ok(v) => vec![
                Span::styled(v.clone(), theme::dim()),
                Span::styled("  ● ", theme::fg(theme::OK)),
            ],
            Err(e) if e == "connecting…" => {
                vec![Span::styled("connecting… ● ", theme::fg(theme::WARN))]
            }
            Err(_) => vec![Span::styled("unreachable ● ", theme::bold(theme::BAD))],
        };
        let right = Line::from(right);
        let rw = right.width() as u16;
        left.push(sep);
        f.render_widget(Line::from(left), area);
        if area.width > rw {
            f.render_widget(right.right_aligned(), area);
        }
    }

    fn draw_footer(&self, f: &mut Frame, area: Rect) {
        if let Mode::Command(input) = &self.mode {
            let ghost = self
                .complete(input)
                .filter(|_| !input.is_empty())
                .and_then(|c| c.strip_prefix(input.as_str()).map(String::from))
                .unwrap_or_default();
            let line = Line::from(vec![
                Span::styled(":", theme::key()),
                Span::styled(input.clone(), theme::bold(theme::FG)),
                Span::styled(ghost, theme::faint()),
                Span::styled("  ⇥ complete  ⏎ run  esc cancel", theme::faint()),
            ]);
            f.render_widget(line, area);
            f.set_cursor_position((area.x + 1 + input.len() as u16, area.y));
            return;
        }

        // Breadcrumbs; when they would crowd out `? help`, the oldest
        // ones after the root collapse into `…`.
        let all: Vec<String> = self.stack.iter().map(|e| e.view.title()).collect();
        let crumbs = |from: usize| -> Vec<String> {
            if from <= 1 {
                return all.clone();
            }
            let mut t = vec![all[0].clone(), "…".into()];
            t.extend_from_slice(&all[from..]);
            t
        };
        let width = |t: &[String]| t.iter().map(|t| t.chars().count() + 3).sum::<usize>();
        let max = (area.width as usize).saturating_sub(10);
        let mut from = 1;
        while from + 1 < all.len() && width(&crumbs(from)) > max {
            from += 1;
        }
        let titles = crumbs(from);
        let mut spans = Vec::new();
        let n = titles.len();
        for (i, t) in titles.into_iter().enumerate() {
            if i > 0 {
                spans.push(Span::styled(" › ", theme::faint()));
            }
            let style = if i + 1 == n {
                theme::bold(theme::ACCENT)
            } else {
                theme::dim()
            };
            spans.push(Span::styled(t, style));
        }
        spans.push(Span::raw("   "));
        if let Some(e) = self.stack.last() {
            // Hints that don't fit are dropped whole, keeping `? help`
            // visible; the help modal lists them all.
            let mut room =
                (area.width as usize).saturating_sub(Line::from(spans.clone()).width() + 6);
            for (k, what) in e.view.hints() {
                let hint = format!(" {what}  ");
                let w = Span::raw(k).width() + Span::raw(&hint).width();
                if w > room {
                    break;
                }
                room -= w;
                spans.push(Span::styled(k, theme::key()));
                spans.push(Span::styled(hint, theme::dim()));
            }
        }
        spans.push(Span::styled("?", theme::key()));
        spans.push(Span::styled(" help", theme::dim()));
        f.render_widget(Line::from(spans), area);

        if let Some((level, text, _)) = &self.toast {
            let color = match level {
                Level::Info => theme::OK,
                Level::Warn => theme::WARN,
                Level::Error => theme::BAD,
            };
            let t = Line::from(Span::styled(
                format!(" {text} "),
                Style::new().bg(color).fg(theme::PANEL_BG).bold(),
            ));
            let w = (t.width() as u16).min(area.width);
            let r = Rect::new(area.right() - w, area.y, w, 1);
            f.render_widget(Clear, r);
            f.render_widget(t, r);
        }
    }

    fn draw_help(&self, f: &mut Frame, area: Rect, top: u16) {
        let mut lines = vec![section("global")];
        let global: &[(&str, &str)] = &[
            (":", "command palette (⇥ completes)"),
            ("?", "this help"),
            ("esc", "back / clear filter"),
            ("q", "back, quit at root"),
            ("ctrl-c", "quit"),
            ("j k ↑ ↓", "move"),
            ("g G", "top / bottom"),
            ("space ^f ^b", "page down / up"),
            ("/", "filter or search"),
            ("< > !", "sort column / reverse"),
        ];
        lines.extend(global.iter().map(|(k, v)| keyline(k, v)));
        if let Some(e) = self.stack.last() {
            let hints = e.view.hints();
            if !hints.is_empty() {
                lines.push(Line::default());
                lines.push(section(&e.view.title()));
                lines.extend(hints.iter().map(|(k, v)| keyline(k, v)));
            }
        }
        // Commands go in a second column when one column won't fit.
        let left = lines;
        let mut lines = vec![section("commands")];
        for c in views::COMMANDS {
            lines.push(keyline(&alias_key(c.names), c.about));
        }
        lines.push(keyline(
            ":ns [name|all]",
            "switch namespace / list namespaces",
        ));
        lines.push(keyline(":ctx [name]", "switch context / list contexts"));
        lines.push(keyline(":<view> <ns>", "open a view in a namespace"));
        lines.push(keyline(":<resource>", "any resource or CRD (:nodepools)"));
        lines.push(keyline(":quit", "quit"));

        let width = |c: &[Line]| c.iter().map(Line::width).max().unwrap_or(0) as u16 + 2;
        let (wl, wr) = (width(&left), width(&lines));
        let two_col =
            wl + wr <= area.width && left.len().max(lines.len()) + 2 <= area.height as usize;
        let (columns, w) = if two_col {
            (vec![left, lines], wl + wr)
        } else {
            let mut all = left;
            all.push(Line::default());
            all.extend(lines);
            (vec![all], wl.max(wr))
        };
        let tallest = columns.iter().map(Vec::len).max().unwrap_or(0) as u16;
        let r = centered(area, w, tallest + 2);
        // When it still doesn't fit, j/k scroll (clamped here, not stored).
        let top = top.min((tallest + 2).saturating_sub(r.height));
        let mut title = vec![Span::styled(" help ", theme::bold(theme::ACCENT))];
        if tallest + 2 > r.height {
            title.push(Span::styled("j/k scroll ", theme::dim()));
        }
        f.render_widget(Clear, r);
        let block = Block::bordered()
            .border_type(BorderType::Rounded)
            .border_style(theme::fg(theme::ACCENT))
            .title(Line::from(title))
            .style(Style::new().bg(theme::PANEL_BG));
        let inner = block.inner(r);
        f.render_widget(block, r);
        let cells = if two_col {
            Layout::horizontal([Constraint::Length(wl), Constraint::Fill(1)])
                .split(inner)
                .to_vec()
        } else {
            vec![inner]
        };
        for (col, cell) in columns.into_iter().zip(cells) {
            f.render_widget(Paragraph::new(col).scroll((top, 0)), cell);
        }
    }
}

fn program(cmd: &std::process::Command) -> String {
    cmd.get_program().to_string_lossy().into_owned()
}

fn section(title: &str) -> Line<'static> {
    Line::from(Span::styled(format!(" {title}"), theme::bold(theme::FG)))
}

/// `:name :alias ...`, as many aliases as fit the key column.
fn alias_key(names: &[&str]) -> String {
    let mut key = String::new();
    for n in names {
        if key.is_empty() || key.len() + n.len() + 2 <= 19 {
            if !key.is_empty() {
                key.push(' ');
            }
            key.push(':');
            key.push_str(n);
        }
    }
    key
}

fn keyline(k: &str, v: &str) -> Line<'static> {
    Line::from(vec![
        Span::styled(format!("  {k:<19} "), theme::key()),
        Span::styled(v.to_string(), theme::dim()),
    ])
}

fn draw_confirm(f: &mut Frame, area: Rect, prompt: &str) {
    let r = centered(area, (prompt.len() as u16 + 8).clamp(30, 80), 5);
    f.render_widget(Clear, r);
    let text = vec![
        Line::from(Span::styled(prompt.to_string(), theme::bold(theme::FG))),
        Line::default(),
        Line::from(vec![
            Span::styled("y", theme::bold(theme::BAD)),
            Span::styled(" yes   ", theme::dim()),
            Span::styled("any key", theme::key()),
            Span::styled(" cancel", theme::dim()),
        ]),
    ];
    f.render_widget(
        Paragraph::new(text)
            .centered()
            .wrap(Wrap { trim: true })
            .block(
                Block::bordered()
                    .border_type(BorderType::Rounded)
                    .border_style(theme::fg(theme::BAD))
                    .style(Style::new().bg(theme::PANEL_BG)),
            ),
        r,
    );
}

pub fn centered(area: Rect, w: u16, h: u16) -> Rect {
    let w = w.min(area.width);
    let h = h.min(area.height);
    Rect::new(
        area.x + (area.width - w) / 2,
        area.y + (area.height - h) / 2,
        w,
        h,
    )
}
