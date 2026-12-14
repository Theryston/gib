use gib_core::SnapshotSummary;
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::widgets::{Paragraph, Wrap};
use time::{OffsetDateTime, UtcOffset};

use super::super::components::{message, panel};
use super::super::theme::Theme;
use crate::terminal::{size, visible_text};

const MISSING: &str = "—";

pub(super) fn render(
    frame: &mut Frame<'_>,
    area: Rect,
    theme: Theme,
    snapshot: Option<&SnapshotSummary>,
    scroll: u16,
    focused: bool,
) -> u16 {
    let border = panel(" Snapshot details ", theme, focused);
    let body = border.inner(area);
    frame.render_widget(border, area);
    let Some(snapshot) = snapshot else {
        message(frame, body, "Select a snapshot to see its details.", theme);
        return 0;
    };
    let author = visible_text(snapshot.author.as_deref().unwrap_or(MISSING));
    let comment = visible_text(snapshot.comment.as_deref().unwrap_or(MISSING));
    let date = snapshot
        .created_at
        .and_then(local_date)
        .unwrap_or_else(|| MISSING.to_owned());
    let logical_size = snapshot
        .logical_bytes
        .map(size)
        .unwrap_or_else(|| MISSING.to_owned());
    let details = Paragraph::new(format!(
        "ID {}\nAuthor {author}\nDate {date}\nSize {logical_size}\nComment {comment}",
        snapshot.id,
    ))
    .wrap(Wrap { trim: false });
    let limit = details
        .line_count(body.width)
        .saturating_sub(usize::from(body.height))
        .min(u16::MAX as usize) as u16;
    let scroll = scroll.min(limit);
    frame.render_widget(details.scroll((scroll, 0)), body);
    scroll
}

fn local_date(timestamp: OffsetDateTime) -> Option<String> {
    let local = UtcOffset::local_offset_at(timestamp)
        .ok()
        .and_then(|offset| timestamp.checked_to_offset(offset));
    let (date, zone) = match local {
        Some(local) => {
            let offset = local.offset().to_string();
            let zone = offset.strip_suffix(":00").unwrap_or(&offset).to_owned();
            (local, zone)
        }
        None => (
            timestamp.checked_to_offset(UtcOffset::UTC)?,
            "UTC".to_owned(),
        ),
    };
    Some(format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02} {zone}",
        date.year(),
        u8::from(date.month()),
        date.day(),
        date.hour(),
        date.minute(),
        date.second(),
    ))
}
