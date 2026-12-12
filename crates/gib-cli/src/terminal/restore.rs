use std::cell::Cell;
use std::future::Future;
use std::io::{self, Write};
use std::path::PathBuf;

use crossterm::style::{Color, Stylize};
use gib_core::{RestoreOutcome, RestorePhase, RestorePlan, RestoreProgress};

use crate::mode::{Mode, no_color};

use super::operation::{
    ActivityRate, columns, drive, duration, emphasized, field, files, metrics, progress_row, size,
};
use super::{display_path, interactive_output, visible_text};

const REVIEW_PREVIEW_LIMIT: usize = 5;

#[derive(Clone, Copy)]
pub(crate) struct Activity {
    phase: RestorePhase,
    files_checked: usize,
    files_total: usize,
    bytes_checked: u64,
    bytes_total: u64,
    restored_bytes: u64,
}

impl From<RestoreProgress<'_>> for Activity {
    fn from(event: RestoreProgress<'_>) -> Self {
        Self {
            phase: event.phase,
            files_checked: event.files_checked,
            files_total: event.files_total,
            bytes_checked: event.bytes_checked,
            bytes_total: event.bytes_total,
            restored_bytes: event.logical_bytes,
        }
    }
}

pub(crate) async fn progress<T>(
    mode: Mode,
    latest: &Cell<Option<Activity>>,
    work: impl Future<Output = T>,
) -> T {
    let interactive = mode == Mode::Interactive && interactive_output();
    let mut checked_rate = ActivityRate::default();
    let mut restored_rate = ActivityRate::default();
    drive(
        interactive,
        interactive && !no_color(),
        work,
        |elapsed, frame, width, color| {
            let mut metrics = Vec::new();
            let mut fraction = None;
            let label = match latest.get() {
                Some(activity) => match activity.phase {
                    RestorePhase::Directory => "Preparing folders",
                    RestorePhase::File if activity.files_total > 0 => {
                        let percent = activity.files_checked as f64 / activity.files_total as f64;
                        fraction = Some(percent);
                        metrics.push(format!("{:>3.0}%", (percent * 100.).floor()));
                        metrics.push(format!(
                            "{}/{} files",
                            activity.files_checked, activity.files_total
                        ));
                        if let Some(speed) =
                            restored_rate.sample(activity.phase, elapsed, activity.restored_bytes)
                        {
                            metrics.push(format!("{}/s", size(speed as u64)));
                        }
                        if let Some(speed) =
                            checked_rate.sample(activity.phase, elapsed, activity.bytes_checked)
                        {
                            let seconds =
                                activity.bytes_total.saturating_sub(activity.bytes_checked) as f64
                                    / speed;
                            if seconds > 0. && seconds <= 86_400. {
                                metrics.push(format!(
                                    "~{} left",
                                    duration(std::time::Duration::from_secs(seconds.ceil() as u64))
                                ));
                            }
                        }
                        if activity.restored_bytes > 0 {
                            metrics.push(format!("{} restored", size(activity.restored_bytes)));
                        }
                        "Restoring files"
                    }
                    RestorePhase::SymbolicLink => "Restoring links",
                    RestorePhase::DirectoryMetadata => "Applying folder metadata",
                    _ => "Preparing restore",
                },
                None => "Opening snapshot",
            };
            metrics.push(format!("{} elapsed", duration(elapsed)));
            progress_row(label, metrics, fraction, frame, width, color)
        },
    )
    .await
}

pub(crate) fn review(mut output: impl Write, plan: &RestorePlan) -> io::Result<()> {
    let width = columns();
    let color = interactive_output() && !no_color();
    writeln!(output, "\n{}", emphasized("Restore review", color))?;
    field(
        &mut output,
        "Snapshot",
        &plan.snapshot_id().to_string(),
        width,
        color,
    )?;
    if let Some(comment) = plan
        .comment()
        .map(str::trim)
        .filter(|comment| !comment.is_empty())
    {
        field(&mut output, "Comment", &visible_text(comment), width, color)?;
    }
    field(
        &mut output,
        "Target",
        &display_path(plan.target()),
        width,
        color,
    )?;
    match plan.selected_paths() {
        None => field(&mut output, "Selection", "Entire snapshot", width, color)?,
        Some(paths) => {
            field(
                &mut output,
                "Selection",
                &format!("{} selected paths", paths.len()),
                width,
                color,
            )?;
            review_paths(&mut output, paths)?;
        }
    }
    if !plan.collisions().is_empty() {
        let collisions = if plan.collisions().len() == 1 {
            "1 existing entry differs".to_owned()
        } else {
            format!("{} existing entries differ", plan.collisions().len())
        };
        field(&mut output, "Collisions", &collisions, width, color)?;
        review_paths(&mut output, plan.collisions())?;
    }
    writeln!(output)
}

fn review_paths(mut output: impl Write, paths: &[PathBuf]) -> io::Result<()> {
    for path in paths.iter().take(REVIEW_PREVIEW_LIMIT) {
        writeln!(output, "    {}", display_path(path))?;
    }
    let remaining = paths.len().saturating_sub(REVIEW_PREVIEW_LIMIT);
    if remaining > 0 {
        let noun = if remaining == 1 { "item" } else { "items" };
        writeln!(output, "    … and {remaining} more {noun}")?;
    }
    Ok(())
}

pub(crate) fn summary(mut output: impl Write, outcome: &RestoreOutcome) -> io::Result<()> {
    let interactive = interactive_output();
    let color = interactive && !no_color();
    let width = if interactive { columns() } else { 96 };
    let (marker, tint, title) = if outcome.canceled {
        ("!", Color::Yellow, "Restore canceled")
    } else if !outcome.failures.is_empty() {
        ("!", Color::Yellow, "Restore incomplete")
    } else {
        ("✓", Color::Green, "Restore complete")
    };
    if interactive {
        let marker = if color {
            marker.with(tint).to_string()
        } else {
            marker.to_owned()
        };
        write!(output, "{marker} ")?;
    }
    writeln!(output, "{title}  ·  {}", duration(outcome.elapsed))?;
    let mut counts = vec![
        format!("{} restored", files(outcome.file_count)),
        format!("{} in restored files", size(outcome.logical_bytes)),
    ];
    match (outcome.restored_paths.len() as u64).saturating_sub(outcome.file_count) {
        0 => {}
        1 => counts.push("1 other entry restored".to_owned()),
        count => counts.push(format!("{count} other entries restored")),
    }
    if !outcome.unchanged_paths.is_empty() {
        counts.push(format!("{} already matched", outcome.unchanged_paths.len()));
    }
    match outcome.created_directories.len() {
        0 => {}
        1 => counts.push("1 folder created".to_owned()),
        count => counts.push(format!("{count} folders created")),
    }
    if !outcome.failures.is_empty() {
        counts.push(format!("{} failed", outcome.failures.len()));
    }
    metrics(&mut output, &counts, width, false)?;
    writeln!(output)?;
    field(
        &mut output,
        "Snapshot",
        &outcome.snapshot_id.to_string(),
        width,
        color,
    )?;
    field(
        &mut output,
        "Repository",
        &outcome.repository_id.to_string(),
        width,
        color,
    )?;
    for failure in &outcome.failures {
        field(
            &mut output,
            "Failed",
            &format!(
                "{} · {}",
                display_path(&failure.path),
                visible_text(&failure.error.to_string())
            ),
            width,
            color,
        )?;
    }
    Ok(())
}
