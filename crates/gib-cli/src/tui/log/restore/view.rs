use std::fmt::Write;

use gib_core::{RestoreOutcome, RestorePlan};
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::widgets::{Paragraph, Wrap};

use super::super::super::components::{Shortcut, overlay, shortcut_rows, toolbar};
use super::super::super::theme::Theme;
use super::super::browse::snapshot_panel;
use super::{DashboardRestore, Phase, Target};
use crate::terminal::{display_path, size, visible_text};

impl DashboardRestore {
    pub(in crate::tui::log) fn draw_selection(
        &mut self,
        frame: &mut Frame<'_>,
        content: Rect,
        footer: Rect,
        theme: Theme,
    ) {
        let Phase::Selecting(selection) = &mut self.phase else {
            return;
        };
        let rows = snapshot_panel(
            frame,
            content,
            theme,
            self.snapshot,
            selection.selector.directory(),
        );
        let loading = selection.read.is_some();
        selection.selector.draw_listing(frame, rows, theme, loading);
        selection
            .selector
            .draw_footer(frame, footer, theme, loading);
    }

    pub(in crate::tui::log) fn draw(&mut self, frame: &mut Frame<'_>, theme: Theme) {
        self.pointer.clear_targets();
        if self.is_selecting() {
            return;
        }

        let (title, text, actions, height): (&str, String, &[Shortcut<Target>], u16) =
            match &self.phase {
                Phase::Planning(_) => (
                    "Preparing restore",
                    "Checking the target for conflicts…".into(),
                    &[("Esc", "Back", Target::Back)],
                    6,
                ),
                Phase::Review(plan) => {
                    let actions: &[Shortcut<Target>] = if plan.collisions().is_empty() {
                        &[
                            ("Enter", "Restore", Target::Approve),
                            ("Esc", "Cancel", Target::Back),
                        ]
                    } else {
                        &[
                            ("Y", "Approve overwrite", Target::Approve),
                            ("Esc", "Cancel", Target::Back),
                        ]
                    };
                    let preview = review_text(plan);
                    let width = frame.area().width.min(78).saturating_sub(4).max(1);
                    let height = (Paragraph::new(preview.as_str())
                        .wrap(Wrap { trim: false })
                        .line_count(width)
                        + 4)
                    .clamp(8, 17) as u16;
                    ("Confirm restore", preview, actions, height)
                }
                Phase::Running(job) => (
                    "Restoring snapshot",
                    String::new(),
                    if job.canceling {
                        &[]
                    } else {
                        &[("Esc / Ctrl+C", "Cancel", Target::Back)]
                    },
                    11,
                ),
                Phase::Result(result) => (
                    result.title,
                    result.details.clone(),
                    &[("Enter / Esc", "Back", Target::Back)],
                    14,
                ),
                Phase::Selecting(_) => unreachable!("the selector draws its own view"),
            };
        let popup = overlay(frame, theme, title, 78, height);
        let [body, controls] = Layout::vertical([
            Constraint::Min(0),
            Constraint::Length(shortcut_rows(popup.inner.width, actions)),
        ])
        .areas(popup.inner);
        if let Phase::Running(job) = &self.phase {
            job.draw(frame, body, theme);
        } else {
            self.page_size = body.height.max(1);
            draw_body(frame, body, &text, &mut self.scroll);
            self.pointer.add(body, Target::Body);
        }
        toolbar(frame, controls, theme, actions, &mut self.pointer);
    }
}

fn review_text(plan: &RestorePlan) -> String {
    let mut text = format!(
        "{}\nTarget {}\nSnapshot {}\n",
        match plan.selected_paths() {
            Some(paths) => format!("{} selected paths", paths.len()),
            None => "Entire snapshot".to_owned(),
        },
        display_path(plan.target()),
        plan.snapshot_id(),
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
