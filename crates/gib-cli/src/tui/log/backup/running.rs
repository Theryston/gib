use std::sync::{Arc, Mutex};

use gib_core::{BackupCancellation, BackupOutcome, BackupPhase, BackupProgress, SnapshotError};
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::widgets::{Paragraph, Wrap};

use super::super::worker::Worker;
use crate::terminal::size;

pub(super) struct Running {
    worker: Worker<Result<BackupOutcome, Failure>>,
    updates: Arc<Mutex<Option<BackupProgress>>>,
    progress: Option<BackupProgress>,
    cancel_requested: bool,
}

impl Running {
    pub(super) fn start(
        task: impl FnOnce(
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
                task(worker_token, &mut |progress| {
                    *writer.lock().expect("backup progress lock") = Some(progress);
                })
            },
            move || cancellation.cancel(),
        )?;
        Ok(Self {
            worker,
            updates,
            progress: None,
            cancel_requested: false,
        })
    }

    pub(super) fn poll(&mut self) -> Option<Result<BackupOutcome, Failure>> {
        self.worker.poll().map(|result| {
            result.unwrap_or_else(|_| Err(Failure::Other("The background worker failed.".into())))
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

    pub(super) fn draw(&self, frame: &mut Frame<'_>, body: Rect) {
        let phase = match self.progress.map(|progress| progress.phase) {
            Some(BackupPhase::Scanning) => "Scanning source",
            Some(BackupPhase::Storing) => "Storing data",
            Some(BackupPhase::Publishing) => "Publishing snapshot",
            Some(BackupPhase::Preparing) | None => "Opening repository",
        };
        let mut lines = vec![phase.into()];
        if let Some(progress) = self.progress
            && progress.phase != BackupPhase::Preparing
        {
            lines.push(format!("Files checked {}", progress.file_count).into());
            lines.push(format!("Data read {}", size(progress.source_bytes_read)).into());
            lines.push(format!("Data written {}", size(progress.uploaded_bytes)).into());
        }
        if self.cancel_requested {
            lines.push("Canceling backup. Waiting for the operation to finish…".into());
        }
        frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), body);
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

    pub(super) fn title(&self) -> &'static str {
        match self {
            Self::Snapshot(SnapshotError::BackupCanceled { .. }) => "Backup canceled",
            Self::Snapshot(SnapshotError::PublicationUncertain { .. }) => {
                "Backup publication unconfirmed"
            }
            _ => "Backup failed",
        }
    }

    pub(super) fn detail(&self) -> String {
        match self {
            Self::Snapshot(SnapshotError::BackupCanceled { .. }) => {
                "Canceled before publication.".into()
            }
            Self::Snapshot(error) => error.to_string(),
            Self::Other(message) => message.clone(),
        }
    }
}
