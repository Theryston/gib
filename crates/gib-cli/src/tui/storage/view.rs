use gib_core::storage::{StorageRegistration, StorageSettings};
use ratatui::Frame;
use ratatui::layout::{Alignment, Constraint, Layout, Margin, Rect};
use ratatui::style::{Modifier, Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, ListItem, Paragraph, Wrap};

use crate::terminal::StorageRow;

use super::super::components::{
    Shortcut, button, message, overlay, panel, popup, shortcut_rows, shortcuts, toolbar,
};
use super::super::theme::Theme;
use super::Target::Action as Click;
use super::{Action, App, Change, Dialog, Notice, Target};

pub(super) fn draw(app: &mut App, frame: &mut Frame<'_>) {
    let theme = app.theme;
    let area = frame.area();
    app.pointer.clear_targets();
    frame.render_widget(
        Block::default().style(Style::new().fg(theme.text).bg(theme.canvas)),
        area,
    );
    if area.width < 22 || area.height < 8 {
        message(frame, area, "Resize terminal to continue", theme);
        if area.height > 1 {
            let footer = Rect::new(area.x, area.bottom() - 1, area.width, 1);
            toolbar(
                frame,
                footer,
                theme,
                &[("Q", "Quit", Click(Action::Quit))],
                &mut app.pointer,
            );
        }
        return;
    }
    let area = area.inner(Margin::new(1, 0));
    let actions = footer_actions(app, area.width);
    let footer_rows = shortcut_rows(area.width, actions);
    let status_rows = if app.notice.is_some() || app.pending.is_some() {
        2
    } else {
        0
    };
    let [header, body, status, footer] = Layout::vertical([
        Constraint::Length(2),
        Constraint::Min(3),
        Constraint::Length(status_rows),
        Constraint::Length(footer_rows),
    ])
    .areas(area);
    header_bar(app, frame, header);
    toolbar(frame, footer, theme, actions, &mut app.pointer);
    if let Some(editor) = &mut app.editor {
        editor.render(
            frame,
            body,
            theme,
            app.pending.is_some() || app.dialog.is_some(),
            &mut app.pointer,
        );
    } else {
        dashboard(app, frame, body);
    }
    status_bar(app, frame, status);
    render_dialog(app, frame);
}

fn footer_actions(app: &App, width: u16) -> &'static [Shortcut<Target>] {
    if app.pending.is_some() {
        &[("Ctrl+C", "Quit", Click(Action::Quit))]
    } else if app.editor.is_some() {
        &[
            ("Tab", "Next field", Click(Action::NextField)),
            ("Ctrl+U", "Clear field", Click(Action::ClearField)),
            ("Ctrl+S", "Save", Click(Action::Save)),
            ("Esc", "Back", Click(Action::Back)),
        ]
    } else if app.searching {
        &[
            ("↵", "Apply filter", Click(Action::ApplyFilter)),
            ("↑", "Up", Click(Action::MoveUp)),
            ("↓", "Down", Click(Action::MoveDown)),
            ("Esc", "Clear", Click(Action::ClearFilter)),
        ]
    } else if app.visible.is_empty() {
        &[
            ("N", "New", Click(Action::New)),
            ("/", "Filter", Click(Action::Filter)),
            ("R", "Reload", Click(Action::Reload)),
            ("?", "Help", Click(Action::Help)),
            ("Q", "Quit", Click(Action::Quit)),
        ]
    } else if width < 48 {
        &[
            ("N", "New", Click(Action::New)),
            ("E", "Edit", Click(Action::Edit)),
            ("Del", "Remove", Click(Action::Remove)),
            ("/", "Filter", Click(Action::Filter)),
            ("?", "Help", Click(Action::Help)),
            ("Q", "Quit", Click(Action::Quit)),
        ]
    } else {
        &[
            ("↑", "Up", Click(Action::MoveUp)),
            ("↓", "Down", Click(Action::MoveDown)),
            ("N", "New", Click(Action::New)),
            ("E", "Edit", Click(Action::Edit)),
            ("Del", "Remove", Click(Action::Remove)),
            ("↵", "Details", Click(Action::Details)),
            ("/", "Filter", Click(Action::Filter)),
            ("?", "Help", Click(Action::Help)),
            ("Q", "Quit", Click(Action::Quit)),
        ]
    }
}

fn header_bar(app: &App, frame: &mut Frame<'_>, area: Rect) {
    let theme = app.theme;
    let title = Line::from(vec![
        Span::styled(
            "gib",
            Style::new().fg(theme.accent).add_modifier(Modifier::BOLD),
        ),
        Span::styled("  /  ", Style::new().fg(theme.muted)),
        Span::styled(
            "Storage",
            Style::new().fg(theme.text).add_modifier(Modifier::BOLD),
        ),
    ]);
    if area.width >= 38 {
        let [left, right] =
            Layout::horizontal([Constraint::Min(10), Constraint::Length(25)]).areas(area);
        frame.render_widget(title, left);
        let count = if app.visible.len() == app.storages.len() {
            format!("{} registered", app.storages.len())
        } else {
            format!("{} of {} registered", app.visible.len(), app.storages.len())
        };
        frame.render_widget(
            Line::styled(count, Style::new().fg(theme.muted)).alignment(Alignment::Right),
            right,
        );
    } else {
        frame.render_widget(title, area);
    }
}

fn dashboard(app: &mut App, frame: &mut Frame<'_>, area: Rect) {
    if app.visible.is_empty() {
        destination_list(app, frame, area);
        return;
    }
    let (list, details) = if area.width >= 76 {
        let [list, details] =
            Layout::horizontal([Constraint::Percentage(56), Constraint::Percentage(44)])
                .spacing(1)
                .areas(area);
        (list, Some(details))
    } else if area.height >= 14 {
        let [list, details] = Layout::vertical([Constraint::Min(6), Constraint::Length(7)])
            .spacing(1)
            .areas(area);
        (list, Some(details))
    } else {
        (area, None)
    };
    destination_list(app, frame, list);
    if let Some(area) = details {
        let block = panel(" Destination ", app.theme, app.pointer.hovered(area));
        let inner = block.inner(area);
        frame.render_widget(block, area);
        if let Some(storage) = app.selected() {
            destination_details(frame, inner, storage, app.theme);
            app.pointer.add(area, Target::DetailPane);
        }
    }
}

fn destination_list(app: &mut App, frame: &mut Frame<'_>, area: Rect) {
    let theme = app.theme;
    let block = panel(" Destinations ", theme, true);
    let mut inner = block.inner(area);
    frame.render_widget(block, area);
    app.pointer.add(area, Target::Destinations);
    if (app.searching || !app.search.value().is_empty()) && inner.height > 1 {
        let search = Rect::new(inner.x, inner.y, inner.width, 1);
        frame.render_widget(Line::styled("/ ", Style::new().fg(theme.accent)), search);
        let search = Rect::new(
            inner.x.saturating_add(2),
            inner.y,
            inner.width.saturating_sub(2),
            1,
        );
        app.search.render(
            frame,
            search,
            theme,
            app.searching && app.dialog.is_none(),
            "Filter by name, type or address",
        );
        app.pointer.add(search, Target::Search(search));
        inner.y += 1;
        inner.height -= 1;
    }
    app.page = usize::from(inner.height).max(1);
    if app.visible.is_empty() {
        let (label, key, action, target) = if app.load_failed && app.storages.is_empty() {
            (
                "Storage configuration unavailable",
                "R",
                "Reload",
                Action::Reload,
            )
        } else if app.storages.is_empty() {
            ("No destinations yet", "N", "New destination", Action::New)
        } else {
            (
                "No matching destinations",
                "Esc",
                "Clear filter",
                Action::ClearFilter,
            )
        };
        let label_y = inner.y + inner.height.saturating_sub(2) / 2;
        let label_area = Rect::new(inner.x, label_y, inner.width, inner.height.min(1));
        frame.render_widget(
            Line::from(label).bold().alignment(Alignment::Center),
            label_area,
        );
        if label_y + 1 < inner.bottom() {
            let width = (key.len() + action.len() + 3) as u16;
            let action_area = Rect::new(
                inner.x + inner.width.saturating_sub(width) / 2,
                label_y + 1,
                width.min(inner.width),
                1,
            );
            toolbar(
                frame,
                action_area,
                theme,
                &[(key, action, Click(target))],
                &mut app.pointer,
            );
        }
        return;
    }

    let items = app
        .visible
        .iter()
        .map(|index| {
            let row = StorageRow::from(&app.storages[*index]);
            let width = usize::from(inner.width.saturating_sub(2));
            let kind = row.backend.label();
            let name_width = width.saturating_sub(kind.len() + 2);
            if name_width < 4 {
                return ListItem::new(row.name.to_owned());
            }
            let name = if row.name.len() > name_width {
                format!("{}…", &row.name[..name_width - 1])
            } else {
                row.name.to_owned()
            };
            let padding = name_width.saturating_sub(name.chars().count()) + 2;
            ListItem::new(Line::from(vec![
                Span::raw(name),
                Span::raw(" ".repeat(padding)),
                Span::styled(kind, Style::new().fg(theme.muted)),
            ]))
        })
        .collect();
    app.list.render(frame, inner, items, theme);
    app.list.target_rows(
        frame,
        inner,
        app.visible.len(),
        theme,
        &mut app.pointer,
        Target::Destination,
    );
}

fn destination_details(
    frame: &mut Frame<'_>,
    area: Rect,
    storage: &StorageRegistration,
    theme: Theme,
) {
    let row = StorageRow::from(storage);
    let mut lines = vec![
        Line::styled(
            row.backend.label(),
            Style::new().fg(theme.accent).add_modifier(Modifier::BOLD),
        ),
        Line::styled(
            row.name,
            Style::new().fg(theme.text).add_modifier(Modifier::BOLD),
        ),
        Line::default(),
        Line::styled("Destination", Style::new().fg(theme.muted)),
        Line::from(row.destination.as_str()),
    ];
    if let StorageSettings::S3(settings) = storage.settings() {
        lines.extend([
            Line::default(),
            Line::styled("Region", Style::new().fg(theme.muted)),
            Line::from(settings.region()),
            Line::default(),
            Line::styled("Endpoint", Style::new().fg(theme.muted)),
            Line::from(settings.endpoint().unwrap_or("AWS default")),
        ]);
    }
    frame.render_widget(
        Paragraph::new(lines)
            .style(Style::new().fg(theme.text))
            .wrap(Wrap { trim: false }),
        area,
    );
}

fn status_bar(app: &App, frame: &mut Frame<'_>, area: Rect) {
    let theme = app.theme;
    let line = if let Some(pending) = &app.pending {
        let frames = ['◐', '◓', '◑', '◒'];
        let frame = frames[pending.step % frames.len()];
        Line::styled(
            format!("{frame} Checking destination access…"),
            Style::new().fg(theme.accent),
        )
    } else {
        match &app.notice {
            Some(Notice::Success(text)) => {
                Line::styled(format!("✓ {text}"), Style::new().fg(theme.success))
            }
            Some(Notice::Error(text)) => {
                Line::styled(format!("! {text}"), Style::new().fg(theme.danger))
            }
            None => return,
        }
    };
    frame.render_widget(Paragraph::new(line).wrap(Wrap { trim: false }), area);
}

fn render_dialog(app: &mut App, frame: &mut Frame<'_>) {
    let Some(dialog) = &mut app.dialog else {
        return;
    };
    let theme = app.theme;
    app.pointer.clear_targets();
    match dialog {
        Dialog::Help => {
            let popup = overlay(frame, theme, "Storage shortcuts", 58, 14);
            app.pointer.add(popup.area, Target::Popup);
            let lines = [
                ("↑/↓ · PgUp/PgDn", "Move through destinations", None),
                ("N", "Register a destination", Some(Action::New)),
                ("↵", "View destination details", Some(Action::Details)),
                ("E", "Edit the selected destination", Some(Action::Edit)),
                (
                    "Del",
                    "Remove the selected registration",
                    Some(Action::Remove),
                ),
                ("/", "Filter by name, type or address", Some(Action::Filter)),
                ("R", "Reload the saved registrations", Some(Action::Reload)),
                ("Q", "Quit the dashboard", Some(Action::Quit)),
                ("Esc", "Close this help", Some(Action::Close)),
            ];
            for (row, (key, description, action)) in lines
                .into_iter()
                .take(popup.inner.height.into())
                .enumerate()
            {
                let line = shortcuts(theme, &[(key, description)]);
                let area = Rect::new(
                    popup.inner.x,
                    popup.inner.y + row as u16,
                    popup.inner.width.min(line.width() as u16),
                    1,
                );
                if let Some(action) = action {
                    button(
                        frame,
                        area,
                        line,
                        theme,
                        false,
                        &mut app.pointer,
                        Click(action),
                    );
                } else {
                    frame.render_widget(line, area);
                }
            }
        }
        Dialog::Details(name) => {
            if let Some(storage) = app.storages.iter().find(|storage| storage.name() == name) {
                let popup = overlay(frame, theme, "Destination details", 76, 15);
                app.pointer.add(popup.area, Target::Popup);
                let [body, footer] = Layout::vertical([Constraint::Min(1), Constraint::Length(1)])
                    .areas(popup.inner);
                destination_details(frame, body, storage, theme);
                toolbar(
                    frame,
                    footer,
                    theme,
                    &[("Esc", "Close", Click(Action::Close))],
                    &mut app.pointer,
                );
            }
        }
        Dialog::Confirm { action, confirm } => {
            let (title, name, consequence, button) = match action {
                Change::Remove(name) => (
                    "Remove registration",
                    name.as_str(),
                    "This removes the saved registration and credentials. Repository data stays at its destination.",
                    "Remove",
                ),
                Change::Replace => (
                    "Replace registration",
                    app.editor.as_ref().map_or("", |form| form.name()),
                    "Commands using this name will use the new destination settings.",
                    "Replace",
                ),
            };
            let popup = overlay(frame, theme, title, 60, 11);
            app.pointer.add(popup.area, Target::Popup);
            let [body, buttons, footer] = Layout::vertical([
                Constraint::Min(1),
                Constraint::Length(1),
                Constraint::Length(1),
            ])
            .areas(popup.inner);
            let mut lines = vec![Line::styled(
                name,
                Style::new().fg(theme.warning).add_modifier(Modifier::BOLD),
            )];
            if let Some(storage) = app
                .storages
                .iter()
                .find(|storage| storage.name().eq_ignore_ascii_case(name))
            {
                lines.push(Line::styled(
                    StorageRow::from(storage).destination,
                    Style::new().fg(theme.muted),
                ));
            }
            lines.extend([Line::default(), Line::from(consequence)]);
            frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), body);
            let [cancel, accept, _] = Layout::horizontal([
                Constraint::Length(9),
                Constraint::Length((button.len() + 4) as u16),
                Constraint::Fill(1),
            ])
            .spacing(1)
            .areas(buttons);
            super::super::components::button(
                frame,
                cancel,
                Line::from(" Cancel "),
                theme,
                !confirm.accepts(),
                &mut app.pointer,
                Click(Action::Confirm(false)),
            );
            super::super::components::button(
                frame,
                accept,
                Line::from(format!(" {button} ")),
                theme,
                confirm.accepts(),
                &mut app.pointer,
                Click(Action::Confirm(true)),
            );
            toolbar(
                frame,
                footer,
                theme,
                &[("Esc", "Back", Click(Action::Close))],
                &mut app.pointer,
            );
        }
        Dialog::Context { at, items, menu } => {
            let popup = popup(
                frame,
                theme,
                "Actions",
                29,
                items.len() as u16 + 2,
                Some(*at),
            );
            app.pointer.add(popup.area, Target::Popup);
            menu.render(
                frame,
                popup.inner,
                items
                    .iter()
                    .map(|(label, _)| ListItem::new(*label))
                    .collect(),
                theme,
            );
            menu.target_rows(
                frame,
                popup.inner,
                items.len(),
                theme,
                &mut app.pointer,
                Target::Menu,
            );
        }
    }
}
