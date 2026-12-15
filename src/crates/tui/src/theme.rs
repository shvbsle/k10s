//! One palette for the whole app. Views pick semantic colors from here,
//! never raw RGB, so the look stays consistent.

use ratatui::style::{Color, Modifier, Style};

pub const ACCENT: Color = Color::Rgb(255, 121, 198); // kitten pink
pub const GPU: Color = Color::Rgb(255, 184, 108); // amber
pub const CPU: Color = Color::Rgb(98, 174, 255); // blue
pub const OK: Color = Color::Rgb(80, 250, 123);
pub const WARN: Color = Color::Rgb(241, 250, 140);
pub const BAD: Color = Color::Rgb(255, 85, 85);
pub const FG: Color = Color::Rgb(230, 230, 240);
pub const DIM: Color = Color::Rgb(128, 128, 150);
pub const FAINT: Color = Color::Rgb(70, 70, 90);
pub const SEL_BG: Color = Color::Rgb(55, 50, 80);
pub const PANEL_BG: Color = Color::Rgb(30, 30, 42);

pub fn fg(c: Color) -> Style {
    Style::new().fg(c)
}

pub fn bold(c: Color) -> Style {
    Style::new().fg(c).add_modifier(Modifier::BOLD)
}

pub fn dim() -> Style {
    Style::new().fg(DIM)
}

pub fn faint() -> Style {
    Style::new().fg(FAINT)
}

pub fn header() -> Style {
    Style::new().fg(DIM).add_modifier(Modifier::BOLD)
}

pub fn selected() -> Style {
    Style::new().bg(SEL_BG).add_modifier(Modifier::BOLD)
}

pub fn key() -> Style {
    bold(ACCENT)
}

/// Green when "all good", yellow mid, red bad. Used by status cells.
pub fn health(ok: bool, warn: bool) -> Style {
    match (ok, warn) {
        (true, _) => fg(OK),
        (false, true) => fg(WARN),
        (false, false) => fg(BAD),
    }
}

/// Utilisation colour: idle GPUs are the expensive problem, so low is red.
pub fn util(pct: f64) -> Color {
    if pct >= 60.0 {
        OK
    } else if pct >= 20.0 {
        WARN
    } else {
        BAD
    }
}

/// Temperature colour in Celsius.
pub fn temp(c: f64) -> Color {
    if c >= 85.0 {
        BAD
    } else if c >= 75.0 {
        WARN
    } else {
        FG
    }
}

/// Distinct, calm colours for per-pod tags in interleaved logs. Excludes
/// WARN/BAD so a tag never reads as a severity.
pub const TAGS: [Color; 6] = [
    CPU,
    GPU,
    ACCENT,
    OK,
    Color::Rgb(189, 147, 249), // purple
    Color::Rgb(139, 233, 253), // cyan
];
