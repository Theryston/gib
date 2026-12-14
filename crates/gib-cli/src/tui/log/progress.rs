use std::time::Duration;

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Paragraph, Wrap};

use super::super::theme::Theme;

pub(super) fn draw(
    frame: &mut Frame<'_>,
    area: Rect,
    theme: Theme,
    phase: &str,
    fraction: Option<f64>,
    elapsed: Duration,
    details: Vec<Line<'static>>,
) {
    let [heading, meter, stats] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(2),
        Constraint::Min(0),
    ])
    .areas(area);
    let seconds = elapsed.as_secs();
    let time = format!("{:02}:{:02}", seconds / 60, seconds % 60);
    frame.render_widget(
        Paragraph::new(phase).style(Style::new().fg(theme.accent).add_modifier(Modifier::BOLD)),
        heading,
    );

    let number = fraction.map(|value| format!("{:>3.0}%", value * 100.0));
    let suffix = number.map_or_else(|| time.clone(), |number| format!("{number}  {time}"));
    let width = usize::from(meter.width).saturating_sub(suffix.len() + 2);
    let (left, filled) = if let Some(value) = fraction {
        (0, (value.clamp(0.0, 1.0) * width as f64).floor() as usize)
    } else {
        let filled = width.div_ceil(5);
        let travel = width - filled;
        let period = (travel * 2).max(1);
        let position = (elapsed.as_millis() / 90 % period as u128) as usize;
        (position.min(travel * 2 - position), filled)
    };
    let track = Style::new().fg(theme.muted);
    let active = Style::new().fg(theme.accent).add_modifier(Modifier::BOLD);
    let bar = Line::from(vec![
        Span::styled("─".repeat(left), track),
        Span::styled("━".repeat(filled), active),
        Span::styled("─".repeat(width.saturating_sub(left + filled)), track),
        Span::styled(format!("  {suffix}"), track),
    ]);
    frame.render_widget(Paragraph::new(bar), meter);
    frame.render_widget(Paragraph::new(details).wrap(Wrap { trim: false }), stats);
}
