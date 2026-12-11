use std::collections::VecDeque;
use std::future::Future;
use std::io::{self, Write};
use std::time::{Duration, Instant};

use crossterm::style::Stylize;
use crossterm::terminal::{Clear, ClearType};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use super::{accent, destination_lines, muted};

const REFRESH: Duration = Duration::from_millis(125);
const RATE_WINDOW: Duration = Duration::from_secs(3);

pub(super) async fn drive<T>(
    interactive: bool,
    color: bool,
    work: impl Future<Output = T>,
    mut render: impl FnMut(Duration, usize, usize, bool) -> String,
) -> T {
    if !interactive {
        return work.await;
    }
    let start = Instant::now();
    let mut next = tokio::time::interval(REFRESH);
    next.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut frame = 0usize;
    let mut line = LiveLine::default();
    tokio::pin!(work);
    loop {
        tokio::select! {
            biased;
            result = &mut work => return result,
            _ = next.tick() => {
                line.draw(&render(start.elapsed(), frame, columns(), color));
                frame = frame.wrapping_add(1);
            }
        }
    }
}

#[derive(Default)]
struct LiveLine {
    drawn: bool,
}

impl LiveLine {
    fn draw(&mut self, text: &str) {
        let mut output = io::stderr().lock();
        self.drawn = true;
        let _ = write!(output, "\r");
        let _ = crossterm::queue!(output, Clear(ClearType::CurrentLine));
        let _ = write!(output, "{text}");
        let _ = output.flush();
    }
}

impl Drop for LiveLine {
    fn drop(&mut self) {
        if self.drawn {
            let mut output = io::stderr().lock();
            let _ = write!(output, "\r");
            let _ = crossterm::execute!(output, Clear(ClearType::CurrentLine));
        }
    }
}

pub(super) fn progress_row(
    label: &str,
    metrics: Vec<String>,
    fraction: Option<f64>,
    frame: usize,
    width: usize,
    color: bool,
) -> String {
    let marker = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"][frame % 10];
    let heading = format!("{marker} {label}");
    if heading.width() >= width {
        return emphasized(&fit(label, width), color);
    }
    let mut text = String::new();
    let mut used = heading.width();
    let bar_space = if fraction.is_some() && width >= 60 {
        12
    } else {
        0
    };
    for metric in metrics {
        if used + 3 + metric.width() <= width - bar_space {
            used += 3 + metric.width();
            text.push_str(" · ");
            text.push_str(&metric);
        }
    }
    let mut output = emphasized(&heading, color);
    if let Some(fraction) = fraction {
        let cells = width.saturating_sub(used + 2).min(20);
        if cells >= 6 {
            let filled = (cells as f64 * fraction) as usize;
            output.push_str("  ");
            output.push_str(&emphasized(&"━".repeat(filled), color));
            output.push_str(&muted(&"─".repeat(cells - filled), color));
        }
    }
    output.push_str(&text);
    output
}

pub(super) struct ActivityRate<P> {
    phase: Option<P>,
    points: VecDeque<(Duration, u64)>,
}

impl<P> Default for ActivityRate<P> {
    fn default() -> Self {
        Self {
            phase: None,
            points: VecDeque::new(),
        }
    }
}

impl<P: Copy + PartialEq> ActivityRate<P> {
    pub(super) fn sample(&mut self, phase: P, now: Duration, bytes: u64) -> Option<f64> {
        if self.phase != Some(phase) {
            self.phase = Some(phase);
            self.points.clear();
        }
        self.points.push_back((now, bytes));
        while self.points.len() > 1
            && self
                .points
                .front()
                .is_some_and(|(time, _)| now - *time > RATE_WINDOW)
        {
            self.points.pop_front();
        }
        let (then, old) = *self.points.front()?;
        let span = now - then;
        let delta = bytes.saturating_sub(old);
        (span >= Duration::from_millis(500) && delta > 0).then(|| delta as f64 / span.as_secs_f64())
    }
}

pub(super) fn metrics(
    mut output: impl Write,
    items: &[String],
    width: usize,
    dim: bool,
) -> io::Result<()> {
    let mut row = String::new();
    for item in items {
        if !row.is_empty() {
            if row.width() + 5 + item.width() > width.saturating_sub(2) {
                write!(output, "  ")?;
                destination_lines(&mut output, &row, 2, width, dim)?;
                row.clear();
            } else {
                row.push_str("  ·  ");
            }
        }
        row.push_str(item);
    }
    write!(output, "  ")?;
    destination_lines(&mut output, &row, 2, width, dim)
}

pub(super) fn field(
    mut output: impl Write,
    label: &str,
    value: &str,
    width: usize,
    color: bool,
) -> io::Result<()> {
    const INDENT: usize = 15;
    if width >= 52 {
        write!(output, "  {}  ", muted(&format!("{label:<11}"), color))?;
        destination_lines(&mut output, value, INDENT, width, false)
    } else {
        writeln!(output, "{}", muted(label, color))?;
        destination_lines(&mut output, value, 0, width, false)
    }
}

pub(super) fn emphasized(text: &str, color: bool) -> String {
    if color {
        text.with(accent()).bold().to_string()
    } else {
        text.to_owned()
    }
}

pub(super) fn columns() -> usize {
    let columns = crossterm::terminal::size()
        .ok()
        .map(|(columns, _)| usize::from(columns))
        .filter(|columns| *columns > 0)
        .unwrap_or(80);
    columns.saturating_sub(1).clamp(1, 100)
}

pub(super) fn fit(text: &str, width: usize) -> String {
    let mut cells = 0;
    text.chars()
        .take_while(|character| {
            cells += character.width().unwrap_or(0);
            cells <= width
        })
        .collect()
}

pub(super) fn files(count: u64) -> String {
    let number = count.to_string();
    let mut grouped = String::new();
    for (index, digit) in number.chars().enumerate() {
        if index > 0 && (number.len() - index).is_multiple_of(3) {
            grouped.push(',');
        }
        grouped.push(digit);
    }
    let noun = if count == 1 { "file" } else { "files" };
    format!("{grouped} {noun}")
}

pub(super) fn size(bytes: u64) -> String {
    const UNITS: [&str; 7] = ["B", "KiB", "MiB", "GiB", "TiB", "PiB", "EiB"];
    let unit = ((bytes.max(1).ilog2() / 10) as usize).min(UNITS.len() - 1);
    if unit == 0 {
        return format!("{bytes} B");
    }
    let scale = 1024_u64.pow(unit as u32);
    format!("{:.1} {}", bytes as f64 / scale as f64, UNITS[unit])
}

pub(super) fn duration(elapsed: Duration) -> String {
    match elapsed.as_secs() {
        0 => format!("{} ms", elapsed.as_millis()),
        1..=59 => format!("{:.1} s", elapsed.as_secs_f64()),
        seconds if seconds < 3600 => format!("{}m {:02}s", seconds / 60, seconds % 60),
        seconds => format!("{}h {:02}m", seconds / 3600, seconds / 60 % 60),
    }
}
