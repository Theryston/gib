use gib_core::BackupWarning;
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::widgets::{Block, ListItem, Paragraph, Wrap};

use super::super::components::{Shortcut, message, panel, shortcut_rows, toolbar};
use super::{App, Target, View, details};
use crate::terminal::{backup::Summary, display_path, visible_text};

pub(super) fn draw(app: &mut App, frame: &mut Frame<'_>) {
    app.pointer.clear_targets();
    let area = frame.area();
    let theme = app.theme;
    frame.render_widget(Block::default().style(Style::new().bg(theme.canvas)), area);
    if let Some(unlock) = &app.unlock {
        let actions = [
            ("Enter", "Unlock", Target::Unlock),
            ("Esc", "Back", Target::Back),
        ];
        let [content, controls] = Layout::vertical([
            Constraint::Min(0),
            Constraint::Length(shortcut_rows(area.width, &actions)),
        ])
        .areas(area);
        let border = panel(format!(" {} ", unlock.prompt.label()), theme, true);
        let body = border.inner(content);
        frame.render_widget(border, content);
        unlock.prompt.draw(frame, body, theme);
        toolbar(frame, controls, theme, &actions, &mut app.pointer);
        return;
    }
    let actions = if app.backup.is_open() || app.restore.is_some() {
        Vec::new()
    } else {
        actions(app)
    };
    let selecting = app
        .restore
        .as_ref()
        .is_some_and(super::restore::DashboardRestore::is_selecting);
    let status = if selecting { None } else { status(app) };
    let status_rows = status
        .as_ref()
        .map_or(0, |(_, error)| if *error { 3 } else { 1 });
    let show_filter =
        app.screen == View::Inventory && (app.filtering || !app.filter.value().is_empty());
    let [title, destination, filter, content, status_area, controls] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(2),
        Constraint::Length(u16::from(show_filter)),
        Constraint::Min(0),
        Constraint::Length(status_rows),
        Constraint::Length(if selecting {
            3
        } else {
            shortcut_rows(area.width, &actions)
        }),
    ])
    .areas(area);
    frame.render_widget(
        Paragraph::new("Backup dashboard")
            .style(Style::new().fg(theme.accent).add_modifier(Modifier::BOLD)),
        title,
    );
    frame.render_widget(
        Paragraph::new(vec![
            format!("Storage {}", visible_text(&app.name)).into(),
            format!("Repository {}", app.key.as_str()).into(),
        ])
        .style(Style::new().fg(theme.muted)),
        destination,
    );
    if show_filter {
        let [label, input] =
            Layout::horizontal([Constraint::Length(2), Constraint::Min(0)]).areas(filter);
        message(frame, label, "/", theme);
        app.filter_area = input;
        app.filter.render(
            frame,
            input,
            theme,
            app.filtering,
            "Filter by snapshot ID or comment",
        );
        app.pointer.add(input, Target::FilterInput);
    }

    match app.screen {
        View::Inventory if content.width >= 92 => {
            let [list, details] =
                Layout::horizontal([Constraint::Percentage(50), Constraint::Percentage(50)])
                    .areas(content);
            draw_list(app, frame, list);
            draw_details(app, frame, details, false);
        }
        View::Inventory if content.height >= 14 => {
            let [list, details] =
                Layout::vertical([Constraint::Min(6), Constraint::Length(8)]).areas(content);
            draw_list(app, frame, list);
            draw_details(app, frame, details, true);
        }
        View::Inventory => draw_list(app, frame, content),
        View::BackupResult => draw_backup_result(app, frame, content),
        View::Browse if selecting => {
            if let Some(restore) = app.restore.as_mut() {
                restore.draw_selection(frame, content, controls, theme);
            }
        }
        View::Browse => {
            if let Some(browser) = app.browser.as_mut() {
                browser.draw(frame, content, theme, &mut app.pointer);
            }
        }
    }
    if let Some((status, error)) = status {
        let color = if error { theme.danger } else { theme.muted };
        frame.render_widget(
            Paragraph::new(visible_text(&status))
                .style(Style::new().fg(color))
                .wrap(Wrap { trim: false }),
            status_area,
        );
    }
    toolbar(frame, controls, theme, &actions, &mut app.pointer);
    app.backup.draw(frame, theme);
}

fn status(app: &App) -> Option<(String, bool)> {
    if let Some(browser) = &app.browser {
        if let Some(error) = &browser.error {
            return Some((error.clone(), true));
        }
        return browser.is_loading().then(|| (browser.status(), false));
    }
    if let Some(error) = &app.error {
        return Some((error.clone(), true));
    }
    if app.job.is_some() {
        let text = if app.repository.is_some() {
            "Refreshing snapshots…"
        } else {
            "Loading snapshots…"
        };
        return Some((text.to_owned(), false));
    }
    app.backup_outcome.as_ref().map(|outcome| {
        let warnings = outcome.warnings.len() + outcome.cleanup_warnings.len();
        let status = match warnings {
            0 => "Committed snapshot".into(),
            1 => "Committed snapshot · 1 warning".into(),
            _ => format!("Committed snapshot · {warnings} warnings"),
        };
        (status, false)
    })
}

fn actions(app: &App) -> Vec<Shortcut<Target>> {
    if app.filtering {
        return vec![
            ("Enter", "Done", Target::Filter),
            ("Esc", "Clear filter", Target::ClearFilter),
        ];
    }
    let mut actions = Vec::new();
    match app.screen {
        View::Inventory => {
            actions.push(("/", "Filter", Target::Filter));
            actions.push(("R", "Refresh", Target::Refresh));
            if app.backup_outcome.is_some() {
                actions.push(("O", "Backup result", Target::BackupResult));
            }
            if app.can_start_backup() {
                actions.push(("N", "New backup", Target::NewBackup));
                if app.can_initialize {
                    actions.push(("E", "New encrypted backup", Target::NewEncryptedBackup));
                }
            }
            if app.selected().is_some() && app.job.is_none() {
                actions.push(("Enter / →", "Browse files", Target::Browse));
                actions.push(("S", "Restore", Target::Restore));
            }
        }
        View::BackupResult => actions.push(("Esc", "Back", Target::Back)),
        View::Browse => {
            actions.push(("Esc", "Back", Target::Back));
            if let Some(browser) = &app.browser
                && !browser.is_loading()
            {
                if browser.has_directory() {
                    actions.push(("S", "Restore selected paths", Target::Restore));
                }
                if browser.can_open() {
                    actions.push(("Enter", "Open", Target::OpenEntry));
                }
                if browser.has_more() {
                    actions.push(("M", "More entries", Target::MoreEntries));
                }
                if browser.error.is_some() {
                    actions.push(("R", "Retry directory", Target::RetryDirectory));
                }
            }
        }
    }
    actions.push(("Q", "Quit", Target::Quit));
    actions
}

fn draw_backup_result(app: &mut App, frame: &mut Frame<'_>, area: Rect) {
    let Some(outcome) = &app.backup_outcome else {
        return;
    };
    let border = panel(" Backup result ", app.theme, true);
    let body = border.inner(area);
    frame.render_widget(border, area);
    let summary = Summary::from(outcome);
    let mut lines = vec![
        format!("Committed snapshot · {}", summary.elapsed).into(),
        summary.snapshot.join(" · ").into(),
        summary.transfer.join(" · ").into(),
        "".into(),
    ];
    lines.extend(
        summary
            .ids
            .into_iter()
            .map(|(label, id)| format!("{label} {id}").into()),
    );
    for warning in &outcome.warnings {
        if let BackupWarning::UnsupportedEntry { path, entry_type } = warning {
            lines.push(format!("Skipped unsupported {entry_type} {}", display_path(path)).into());
        }
    }
    lines.extend(
        outcome
            .cleanup_warnings
            .iter()
            .map(|warning| format!("Cleanup warning: {}", visible_text(warning)).into()),
    );

    let paragraph = Paragraph::new(lines).wrap(Wrap { trim: false });
    let max_scroll = paragraph
        .line_count(body.width)
        .saturating_sub(usize::from(body.height));
    app.page_size = usize::from(body.height).max(1);
    app.details_scroll = usize::from(app.details_scroll).min(max_scroll) as u16;
    frame.render_widget(paragraph.scroll((app.details_scroll, 0)), body);
    app.pointer.add(body, Target::DetailsBody);
}

fn draw_details(app: &mut App, frame: &mut Frame<'_>, area: Rect, focused: bool) {
    if focused {
        app.page_size = usize::from(area.height.saturating_sub(2)).max(1);
    }
    app.details_scroll = details::render(
        frame,
        area,
        app.theme,
        app.selected(),
        app.details_scroll,
        focused,
    );
    app.pointer.add(area, Target::DetailsBody);
}

fn draw_list(app: &mut App, frame: &mut Frame<'_>, area: Rect) {
    let theme = app.theme;
    let border = panel(" Snapshots ", theme, !app.filtering);
    let body = border.inner(area);
    app.page_size = usize::from(body.height).max(1);
    frame.render_widget(border, area);
    app.pointer.add(body, Target::List);
    if app.visible.is_empty() {
        let hint = match (app.repository.is_some(), app.snapshots.is_empty()) {
            (false, _) if app.job.is_some() => return,
            (false, _) if app.can_initialize && app.error.is_none() => {
                "Repository is uninitialized"
            }
            (false, _) => "Snapshot history unavailable",
            (true, true) => "No snapshots yet",
            (true, false) => "No matching snapshots",
        };
        message(frame, body, hint, theme);
        return;
    }
    let items = app
        .visible
        .iter()
        .map(|&index| {
            let snapshot = &app.snapshots[index];
            let id = snapshot.id.to_string();
            let comment = visible_text(snapshot.comment.as_deref().unwrap_or("—"));
            ListItem::new(format!("{}  {comment}", &id[..12]))
        })
        .collect();
    app.selection.render(frame, body, items, theme);
    app.selection.target_rows(
        frame,
        body,
        app.visible.len(),
        theme,
        &mut app.pointer,
        Target::Snapshot,
    );
}
