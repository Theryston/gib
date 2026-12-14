use std::fmt::Write;
use std::path::PathBuf;

use gib_core::{RestoreOutcome, RestorePlan};
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::widgets::{Block, Paragraph, Wrap};

use super::super::super::components::{Shortcut, panel, shortcut_rows, toolbar};
use super::super::super::theme::Theme;
use super::{DashboardRestore, Phase, Target};
use crate::terminal::{display_path, size, visible_text};

impl DashboardRestore {
    pub(in crate::tui::log) fn draw(&mut self, frame: &mut Frame<'_>, theme: Theme) {
        self.pointer.clear_targets();
        let area = frame.area();
        frame.render_widget(Block::default().style(Style::new().bg(theme.canvas)), area);
        let actions = self.actions();
        let [header, content, controls] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Min(0),
            Constraint::Length(shortcut_rows(area.width, &actions)),
        ])
        .areas(area);
        frame.render_widget(
            Paragraph::new("Backup dashboard")
                .style(Style::new().fg(theme.accent).add_modifier(Modifier::BOLD)),
            header,
        );
        if let Phase::Selecting(selection) = &mut self.phase {
            selection
                .selector
                .draw(frame, content, theme, selection.read.is_some());
            return;
        }

        let title = match &self.phase {
            Phase::Form => " Restore target ",
            Phase::OpeningPaths(_) => " Select restore paths ",
            Phase::Selecting(_) => unreachable!("the selector draws its own view"),
            Phase::Planning(_) => " Preparing restore review ",
            Phase::Review(_) => " Restore review ",
            Phase::Running(job) if job.canceling => " Canceling restore… ",
            Phase::Running(_) => " Restoring snapshot ",
            Phase::Result(result) => result.title,
        };
        let border = panel(title, theme, true);
        let body = border.inner(content);
        frame.render_widget(border, content);

        if matches!(self.phase, Phase::Form) {
            self.draw_form(frame, body, theme);
        } else {
            let progress;
            let text = match &self.phase {
                Phase::OpeningPaths(_) => "Reading snapshot paths…",
                Phase::Planning(_) => "Checking the target for conflicts…",
                Phase::Review(review) => &review.preview,
                Phase::Running(job) => {
                    progress = job.label();
                    &progress
                }
                Phase::Result(result) => &result.details,
                Phase::Form | Phase::Selecting(_) => unreachable!("a separate view was drawn"),
            };
            self.page_size = body.height.max(1);
            draw_body(frame, body, text, &mut self.scroll);
            self.pointer.add(body, Target::Body);
        }
        toolbar(frame, controls, theme, &actions, &mut self.pointer);
    }

    fn draw_form(&mut self, frame: &mut Frame<'_>, area: Rect, theme: Theme) {
        let snapshot = format!("Snapshot {}", self.snapshot);
        let details = Paragraph::new(snapshot).wrap(Wrap { trim: false });
        let detail_rows = details.line_count(area.width).min(u16::MAX as usize) as u16;
        let [info, label, input, selection, error] = Layout::vertical([
            Constraint::Length(detail_rows),
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Min(0),
        ])
        .areas(area);
        frame.render_widget(details, info);
        frame.render_widget(Paragraph::new("Target directory"), label);
        self.target_area = input;
        self.target
            .render(frame, input, theme, true, "Restore target");
        self.pointer.add(input, Target::Input);
        frame.render_widget(
            Paragraph::new(selection_text(self.paths.as_deref())),
            selection,
        );
        if let Some(message) = &self.error {
            frame.render_widget(
                Paragraph::new(visible_text(message))
                    .style(Style::new().fg(theme.danger))
                    .wrap(Wrap { trim: false }),
                error,
            );
        }
    }

    fn actions(&self) -> Vec<Shortcut<Target>> {
        match &self.phase {
            Phase::Form => {
                let mut actions = vec![
                    ("Enter", "Review", Target::Review),
                    ("Tab", "Select paths", Target::SelectPaths),
                ];
                if self.paths.is_some() {
                    actions.push(("Shift+Tab", "Entire snapshot", Target::AllPaths));
                }
                actions.push(("Esc", "Back", Target::Back));
                actions
            }
            Phase::Selecting(_) => Vec::new(),
            Phase::OpeningPaths(_) | Phase::Planning(_) | Phase::Result(_) => {
                vec![("Esc", "Back", Target::Back)]
            }
            Phase::Review(review) => {
                let label = if review.plan.collisions().is_empty() {
                    "Restore"
                } else {
                    "Approve overwrite"
                };
                let confirm = if self.confirmation.accepts() {
                    "Enter"
                } else {
                    "Y"
                };
                let back = if self.confirmation.accepts() {
                    "Esc"
                } else {
                    "Enter / Esc"
                };
                vec![
                    (confirm, label, Target::Approve),
                    (back, "Back", Target::Back),
                ]
            }
            Phase::Running(job) if job.canceling => Vec::new(),
            Phase::Running(_) => vec![("Esc", "Cancel", Target::Cancel)],
        }
    }
}

fn selection_text(paths: Option<&[PathBuf]>) -> String {
    match paths {
        Some(paths) => format!("Selection: {} selected paths", paths.len()),
        None => "Selection: Entire snapshot".into(),
    }
}

pub(super) fn review_text(plan: &RestorePlan) -> String {
    let mut text = format!(
        "Snapshot {}\nTarget {}\n\n{}\n",
        plan.snapshot_id(),
        display_path(plan.target()),
        selection_text(plan.selected_paths()),
    );
    let collisions = plan.collisions();
    if collisions.is_empty() {
        text.push_str("No conflicts\n");
    } else {
        let label = if collisions.len() == 1 {
            "entry differs"
        } else {
            "entries differ"
        };
        let _ = writeln!(text, "{} existing {label}", collisions.len());
        for path in collisions {
            let _ = writeln!(text, "  {}", display_path(path));
        }
    }
    if let Some(paths) = plan.selected_paths() {
        text.push_str("\nSelected paths\n");
        for path in paths {
            let _ = writeln!(text, "  {}", display_path(path));
        }
    }
    text
}

fn draw_body(frame: &mut Frame<'_>, area: Rect, text: &str, scroll: &mut u16) {
    let paragraph = Paragraph::new(text).wrap(Wrap { trim: false });
    *scroll = (*scroll).min(
        paragraph
            .line_count(area.width)
            .saturating_sub(usize::from(area.height))
            .min(u16::MAX as usize) as u16,
    );
    frame.render_widget(paragraph.scroll((*scroll, 0)), area);
}

pub(super) struct ResultView {
    title: &'static str,
    details: String,
}

impl ResultView {
    pub(super) fn failed(error: String) -> Self {
        Self {
            title: " Restore failed ",
            details: visible_text(&error),
        }
    }

    pub(super) fn outcome(outcome: &RestoreOutcome) -> Self {
        let title = if outcome.canceled {
            " Restore canceled "
        } else if !outcome.failures.is_empty() {
            " Restore incomplete "
        } else {
            " Restore complete "
        };
        Self {
            title,
            details: outcome_text(outcome),
        }
    }
}

fn outcome_text(outcome: &RestoreOutcome) -> String {
    let noun = if outcome.file_count == 1 {
        "file"
    } else {
        "files"
    };
    let mut text = format!(
        "Snapshot {}\n\n{} {} restored ({})\n{} already matched\n{} folders created\n",
        outcome.snapshot_id,
        outcome.file_count,
        noun,
        size(outcome.logical_bytes),
        outcome.unchanged_paths.len(),
        outcome.created_directories.len(),
    );
    let other = (outcome.restored_paths.len() as u64).saturating_sub(outcome.file_count);
    if other > 0 {
        let _ = writeln!(text, "{other} other entries restored");
    }
    for failure in &outcome.failures {
        let _ = writeln!(
            text,
            "Failed {} · {}",
            display_path(&failure.path),
            visible_text(&failure.error.to_string()),
        );
    }
    for warning in &outcome.warnings {
        let _ = writeln!(
            text,
            "Warning {} · {}",
            display_path(&warning.path),
            warning.kind,
        );
    }
    text
}
