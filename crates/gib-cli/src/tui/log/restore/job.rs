use std::ops::ControlFlow;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use gib_core::{RestoreOutcome, RestorePhase, RestorePlan, RestoreProgress, SnapshotError};
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::text::Line;

use crate::snapshot_command::runtime;
use crate::terminal::{display_path, size};

use super::super::{super::theme::Theme, progress};
use super::Worker;

pub(super) struct RunningRestore {
    pub(super) worker: Worker<Result<RestoreOutcome, SnapshotError>>,
    latest: Arc<Mutex<Option<Activity>>>,
    activity: Option<Activity>,
    pub(super) canceling: bool,
    started: Instant,
}

impl RunningRestore {
    pub(super) fn start(plan: RestorePlan) -> std::io::Result<Self> {
        let latest = Arc::new(Mutex::new(None));
        let progress_slot = Arc::clone(&latest);
        let canceled = Arc::new(AtomicBool::new(false));
        let stop = Arc::clone(&canceled);
        let worker = Worker::spawn(
            move || {
                runtime()?.block_on(plan.execute_with_progress(|progress| {
                    if canceled.load(Ordering::Relaxed) {
                        return ControlFlow::Break(());
                    }
                    *progress_slot.lock().expect("restore progress") = Some(progress.into());
                    ControlFlow::Continue(())
                }))
            },
            move || stop.store(true, Ordering::Relaxed),
        )?;
        Ok(Self {
            worker,
            latest,
            activity: None,
            canceling: false,
            started: Instant::now(),
        })
    }

    pub(super) fn draw(&self, frame: &mut Frame<'_>, body: Rect, theme: Theme) {
        let action = if self.canceling {
            "Canceling restore…"
        } else {
            self.activity
                .as_ref()
                .map_or("Opening snapshot…", Activity::label)
        };
        let mut lines = Vec::<Line<'static>>::new();
        let mut fraction = None;
        if let Some(state) = &self.activity {
            if state.total > 0 {
                fraction = Some(state.checked as f64 / state.total as f64);
            }
            lines.push(
                format!(
                    "{}/{} files checked  ·  {} restored",
                    state.checked,
                    state.total,
                    size(state.bytes)
                )
                .into(),
            );
            if let Some(path) = &state.path {
                lines.push(display_path(path).into());
            }
        }
        progress::draw(
            frame,
            body,
            theme,
            action,
            fraction,
            self.started.elapsed(),
            lines,
        );
    }

    pub(super) fn poll_activity(&mut self) -> bool {
        let Some(progress) = self.latest.lock().expect("restore progress").take() else {
            return false;
        };
        self.activity = Some(progress);
        true
    }
}

struct Activity {
    phase: RestorePhase,
    path: Option<PathBuf>,
    checked: usize,
    total: usize,
    bytes: u64,
}

impl Activity {
    fn label(&self) -> &'static str {
        match self.phase {
            RestorePhase::Directory => "Preparing folders",
            RestorePhase::File => "Restoring files",
            RestorePhase::SymbolicLink => "Restoring links",
            RestorePhase::DirectoryMetadata => "Applying folder metadata",
            _ => "Preparing restore",
        }
    }
}

impl From<RestoreProgress<'_>> for Activity {
    fn from(progress: RestoreProgress<'_>) -> Self {
        Self {
            phase: progress.phase,
            path: progress.path.map(ToOwned::to_owned),
            checked: progress.files_checked,
            total: progress.files_total,
            bytes: progress.logical_bytes,
        }
    }
}
