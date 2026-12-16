pub mod pager;
pub mod table;

use ratatui::style::Color;
use ratatui::text::{Line, Span};

use crate::theme;

/// A fixed-width horizontal gauge: `━━━━━━╌╌╌╌`. `ratio` is clamped to 0..=1.
pub fn bar(ratio: f64, width: usize, color: Color) -> Line<'static> {
    let r = if ratio.is_finite() {
        ratio.clamp(0.0, 1.0)
    } else {
        0.0
    };
    let filled = (r * width as f64).round() as usize;
    Line::from(vec![
        Span::styled("━".repeat(filled), theme::fg(color)),
        Span::styled("╌".repeat(width - filled), theme::faint()),
    ])
}
