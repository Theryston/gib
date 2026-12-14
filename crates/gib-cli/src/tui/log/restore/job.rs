use std::ops::ControlFlow;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use gib_core::{RestoreOutcome, RestorePhase, RestorePlan, RestoreProgress, SnapshotError};

use crate::snapshot_command::runtime;
use crate::terminal::{display_path, size};

use super::Worker;

pub(super) struct RunningRestore {
    pub(super) worker: Worker<Result<RestoreOutcome, SnapshotError>>,
    latest: Arc<Mutex<Option<Activity>>>,
    activity: Option<Activity>,
    pub(super) canceling: bool,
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
        })
    }

    pub(super) fn label(&self) -> String {
        self.activity
            .as_ref()
            .map_or_else(|| "Opening snapshot…".into(), Activity::label)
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
    fn label(&self) -> String {
        let action = match self.phase {
            RestorePhase::Directory => "Preparing folders",
            RestorePhase::File => "Restoring files",
            RestorePhase::SymbolicLink => "Restoring links",
            RestorePhase::DirectoryMetadata => "Applying folder metadata",
            _ => "Preparing restore",
        };
        let mut text = format!(
            "{action}\n{}/{} files checked · {} restored",
            self.checked,
            self.total,
            size(self.bytes),
        );
        if let Some(path) = &self.path {
            text.push('\n');
            text.push_str(&display_path(path));
        }
        text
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
