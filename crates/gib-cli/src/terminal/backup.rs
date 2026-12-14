use std::cell::Cell;
use std::future::Future;
use std::io::{self, Write};
use std::path::Path;
use std::time::Duration;

use crossterm::style::{Color, Stylize};
use gib_core::{BackupOutcome, BackupPhase, BackupProgress, RepositoryKey};
#[cfg(test)]
use unicode_width::UnicodeWidthStr;

use crate::mode::{Mode, no_color};

use super::operation::{
    ActivityRate, columns, drive, duration, emphasized, field, files, fit, metrics, progress_row,
    size,
};
use super::{display_path, interactive_output};

pub(crate) struct BackupDisplay {
    interactive: bool,
    color: bool,
    source: Option<String>,
    destination: String,
    resuming: bool,
}

impl BackupDisplay {
    pub(crate) fn new(
        mode: Mode,
        source: Option<&Path>,
        storage: &str,
        key: &RepositoryKey,
        resuming: bool,
    ) -> Self {
        let interactive = mode == Mode::Interactive && interactive_output();
        Self {
            interactive,
            color: interactive && !no_color(),
            source: source.map(display_path),
            destination: format!("{storage}:{}", key.as_str()),
            resuming,
        }
    }

    pub(crate) async fn drive<T>(
        self,
        latest: &Cell<Option<BackupProgress>>,
        work: impl Future<Output = T>,
    ) -> T {
        if self.interactive {
            self.header();
        }
        let mut rate = ActivityRate::default();
        drive(
            self.interactive,
            self.color,
            work,
            |elapsed, frame, width, color| {
                live_line(
                    latest.get().map(Into::into),
                    elapsed,
                    frame,
                    &mut rate,
                    width,
                    color,
                )
            },
        )
        .await
    }

    fn header(&self) {
        let mut output = io::stderr().lock();
        let title = if self.resuming {
            "gib backup · resume"
        } else {
            "gib backup"
        };
        let width = columns();
        let title = fit(title, width);
        let _ = writeln!(output, "\n{}", emphasized(&title, self.color));
        if let Some(source) = &self.source {
            let _ = field(&mut output, "Source", source, width, self.color);
        }
        let _ = field(
            &mut output,
            "Destination",
            &self.destination,
            width,
            self.color,
        );
        let _ = writeln!(output);
    }
}

#[derive(Clone, Copy)]
struct Activity {
    phase: BackupPhase,
    files: u64,
    source_bytes_read: u64,
    uploaded_bytes: u64,
    stored_work_bytes: u64,
    total_work_bytes: u64,
}

impl From<BackupProgress> for Activity {
    fn from(event: BackupProgress) -> Self {
        Self {
            phase: event.phase,
            files: event.file_count,
            source_bytes_read: event.source_bytes_read,
            uploaded_bytes: event.uploaded_bytes,
            stored_work_bytes: event.stored_work_bytes,
            total_work_bytes: event.total_work_bytes,
        }
    }
}

fn live_line(
    progress: Option<Activity>,
    elapsed: Duration,
    frame: usize,
    rate: &mut ActivityRate<BackupPhase>,
    width: usize,
    color: bool,
) -> String {
    let phase = progress.map_or(BackupPhase::Preparing, |event| event.phase);
    let label = match phase {
        BackupPhase::Preparing => "Opening repository",
        BackupPhase::Scanning => "Scanning source",
        BackupPhase::Storing => "Storing data",
        BackupPhase::Publishing => "Publishing snapshot",
    };
    let phase_bytes = progress.map_or(0, |event| match phase {
        BackupPhase::Scanning => event.source_bytes_read,
        BackupPhase::Storing => event.stored_work_bytes,
        _ => 0,
    });
    let speed = rate.sample(phase, elapsed, phase_bytes);
    let mut metrics = Vec::new();
    let mut fraction = None;
    if let Some(event) = progress {
        match phase {
            BackupPhase::Scanning => {
                metrics.push(format!("{} checked", files(event.files)));
                if event.source_bytes_read > 0 {
                    metrics.push(format!("{} read", size(event.source_bytes_read)));
                }
                if event.uploaded_bytes > 0 {
                    metrics.push(format!("{} written", size(event.uploaded_bytes)));
                }
            }
            BackupPhase::Storing if event.total_work_bytes > 0 => {
                let ratio =
                    (event.stored_work_bytes as f64 / event.total_work_bytes as f64).min(1.);
                fraction = Some(ratio);
                metrics.push(format!("{:>3.0}%", (ratio * 100.).floor()));
                if let Some(speed) = speed {
                    metrics.push(format!("{}/s", size(speed as u64)));
                }
                if let Some(speed) = speed
                    && event.stored_work_bytes < event.total_work_bytes
                {
                    let remaining =
                        (event.total_work_bytes - event.stored_work_bytes) as f64 / speed;
                    if remaining <= 24. * 3600. {
                        let estimate = Duration::from_secs(remaining.ceil().max(1.) as u64);
                        metrics.push(format!("~{} left", duration(estimate)));
                    }
                }
                metrics.push(format!("{} written", size(event.uploaded_bytes)));
            }
            BackupPhase::Storing => metrics.push("No new file data".into()),
            BackupPhase::Publishing => metrics.push(files(event.files)),
            BackupPhase::Preparing => {}
        }
    }
    if let Some(speed) = speed
        && phase == BackupPhase::Scanning
    {
        metrics.push(format!("{}/s", size(speed as u64)));
    }
    metrics.push(format!("{} elapsed", duration(elapsed)));
    progress_row(label, metrics, fraction, frame, width, color)
}

pub(crate) fn summary(mut output: impl Write, outcome: &BackupOutcome) -> io::Result<()> {
    let interactive = interactive_output();
    let color = interactive && !no_color();
    let width = if interactive { columns() } else { 96 };
    let status = if interactive {
        format!(
            "{} Committed snapshot",
            if color {
                "✓".with(Color::Green).to_string()
            } else {
                "✓".into()
            }
        )
    } else {
        "Committed snapshot".into()
    };
    let summary = Summary::from(outcome);
    writeln!(output, "{status}  ·  {}", summary.elapsed)?;
    metrics(&mut output, &summary.snapshot, width, false)?;
    metrics(&mut output, &summary.transfer, width, color)?;
    writeln!(output)?;
    for (label, id) in summary.ids {
        field(&mut output, label, &id, width, color)?;
    }
    Ok(())
}

pub(crate) struct Summary {
    pub(crate) elapsed: String,
    pub(crate) snapshot: [String; 2],
    pub(crate) transfer: Vec<String>,
    pub(crate) ids: [(&'static str, String); 3],
}

impl From<&BackupOutcome> for Summary {
    fn from(outcome: &BackupOutcome) -> Self {
        let mut transfer = if outcome.data_pack_bytes_uploaded == 0 {
            vec![
                "No new file data".into(),
                format!("{} metadata written", size(outcome.uploaded_bytes)),
            ]
        } else {
            vec![
                format!("{} written", size(outcome.uploaded_bytes)),
                format!("{} in data packs", size(outcome.data_pack_bytes_uploaded)),
            ]
        };
        if outcome.reused_logical_bytes > 0 {
            transfer.push(format!(
                "{} reused from source cache",
                size(outcome.reused_logical_bytes)
            ));
        }
        Self {
            elapsed: duration(outcome.elapsed),
            snapshot: [
                files(outcome.file_count),
                format!("{} in snapshot", size(outcome.logical_bytes)),
            ],
            transfer,
            ids: [
                ("Snapshot", outcome.snapshot_id.to_string()),
                ("Repository", outcome.repository_id.to_string()),
                ("Operation", outcome.operation_id.to_string()),
            ],
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn storing_estimate_uses_measured_work_and_fits_a_normal_terminal() {
        let mut rate = ActivityRate::default();
        let mib = 1024 * 1024;
        let mut activity = Activity {
            phase: BackupPhase::Storing,
            files: 12,
            source_bytes_read: 8 * mib,
            uploaded_bytes: 0,
            stored_work_bytes: 0,
            total_work_bytes: 8 * mib,
        };
        live_line(Some(activity), Duration::ZERO, 0, &mut rate, 79, false);
        activity.stored_work_bytes = 2 * mib;
        activity.uploaded_bytes = mib;
        let row = live_line(
            Some(activity),
            Duration::from_secs(1),
            1,
            &mut rate,
            79,
            false,
        );
        assert!(row.contains("25%") && row.contains("2.0 MiB/s"), "{row}");
        assert!(row.contains("~3.0 s left") && row.contains('━'), "{row}");
        assert!(row.width() <= 79, "{row}");

        let stalled = live_line(
            Some(activity),
            Duration::from_secs(5),
            2,
            &mut rate,
            79,
            false,
        );
        assert!(
            !stalled.contains("/s") && !stalled.contains(" left"),
            "{stalled}"
        );
    }

    #[test]
    fn scanning_shows_counts_without_an_invented_total() {
        let activity = Activity {
            phase: BackupPhase::Scanning,
            files: 1234,
            source_bytes_read: 1024,
            uploaded_bytes: 0,
            stored_work_bytes: 0,
            total_work_bytes: 0,
        };
        let row = live_line(
            Some(activity),
            Duration::ZERO,
            0,
            &mut ActivityRate::default(),
            79,
            false,
        );
        assert!(
            row.contains("1,234 files checked") && row.contains("1.0 KiB read"),
            "{row}"
        );
        assert!(!row.contains('%') && !row.contains(" left"), "{row}");

        for width in 1..60 {
            let row = live_line(
                Some(activity),
                Duration::ZERO,
                0,
                &mut ActivityRate::default(),
                width,
                false,
            );
            assert!(row.width() <= width, "{width}: {row}");
        }
    }
}
