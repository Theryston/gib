use std::sync::{Arc, Mutex};
use std::time::Instant;

use gib_core::{
    BackupCancellation, BackupOperationId, BackupOutcome, BackupPhase, BackupProgress,
    RepositoryAccess, SnapshotError, Storage,
};
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::text::Line;
use tokio::runtime::Runtime;

use super::super::{super::theme::Theme, progress, worker::Worker};
use super::recovery::Outcome;
use crate::snapshot_command::runtime;
use crate::terminal::size;

pub(super) struct Running {
    worker: Worker<Result<BackupOutcome, Outcome>>,
    updates: Arc<Mutex<Option<BackupProgress>>>,
    progress: Option<BackupProgress>,
    cancel_requested: bool,
    started: Instant,
}

impl Running {
    pub(super) fn start(
        storage: Storage,
        access: RepositoryAccess,
        mut operation: Option<BackupOperationId>,
        task: impl FnOnce(
            &Runtime,
            Storage,
            RepositoryAccess,
            BackupCancellation,
            &mut dyn FnMut(BackupProgress),
        ) -> Result<BackupOutcome, Failure>
        + Send
        + 'static,
    ) -> std::io::Result<Self> {
        let updates = Arc::new(Mutex::new(None));
        let writer = Arc::clone(&updates);
        let cancellation = BackupCancellation::default();
        let worker_token = cancellation.clone();
        let worker = Worker::spawn(
            move || {
                let runtime = runtime().map_err(Outcome::failed)?;
                let result = task(
                    &runtime,
                    storage.clone(),
                    access.clone(),
                    worker_token,
                    &mut |progress| {
                        operation = Some(progress.operation_id);
                        *writer.lock().expect("backup progress lock") = Some(progress);
                    },
                );
                result.map_err(|failure| {
                    runtime.block_on(Outcome::resolve(failure, operation, storage, &access))
                })
            },
            move || cancellation.cancel(),
        )?;
        Ok(Self {
            worker,
            updates,
            progress: None,
            cancel_requested: false,
            started: Instant::now(),
        })
    }

    pub(super) fn poll(&mut self) -> Option<Result<BackupOutcome, Outcome>> {
        self.worker.poll().map(|result| {
            result.unwrap_or_else(|_| Err(Outcome::failed("The background worker failed.")))
        })
    }

    pub(super) fn read_progress(&mut self) -> bool {
        let update = self.updates.lock().expect("backup progress lock").take();
        if let Some(progress) = update {
            self.progress = Some(progress);
            true
        } else {
            false
        }
    }

    pub(super) fn cancel_requested(&self) -> bool {
        self.cancel_requested
    }

    pub(super) fn cancel(&mut self) {
        self.cancel_requested = true;
        self.worker.cancel();
    }

    pub(super) fn draw(&self, frame: &mut Frame<'_>, body: Rect, theme: Theme) {
        let phase = if self.cancel_requested {
            "Canceling backup…"
        } else {
            match self.progress.map(|progress| progress.phase) {
                Some(BackupPhase::Scanning) => "Scanning source",
                Some(BackupPhase::Storing) => "Storing data",
                Some(BackupPhase::Publishing) => "Publishing snapshot",
                Some(BackupPhase::Preparing) | None => "Opening repository",
            }
        };
        let mut lines = Vec::<Line<'static>>::new();
        let mut fraction = None;
        if let Some(state) = self.progress {
            if state.phase == BackupPhase::Storing && state.total_work_bytes > 0 {
                fraction = Some(state.stored_work_bytes as f64 / state.total_work_bytes as f64);
            }
            lines.push(
                format!(
                    "Files checked {}  ·  Data read {}  ·  Data written {}",
                    state.file_count,
                    size(state.source_bytes_read),
                    size(state.uploaded_bytes)
                )
                .into(),
            );
            if state.phase == BackupPhase::Storing && state.total_work_bytes > 0 {
                lines.push(
                    format!(
                        "{} of {} processed in this phase",
                        size(state.stored_work_bytes),
                        size(state.total_work_bytes)
                    )
                    .into(),
                );
            }
        }
        if self.cancel_requested {
            lines.push("Waiting for the operation to finish…".into());
        }
        progress::draw(
            frame,
            body,
            theme,
            phase,
            fraction,
            self.started.elapsed(),
            lines,
        );
    }
}

#[derive(Debug)]
pub(super) enum Failure {
    Snapshot(SnapshotError),
    Other(String),
}

impl From<SnapshotError> for Failure {
    fn from(error: SnapshotError) -> Self {
        Self::Snapshot(error)
    }
}

impl Failure {
    pub(super) fn setup(error: impl std::fmt::Display) -> Self {
        Self::Other(error.to_string())
    }
}
