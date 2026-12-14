use gib_core::{
    BackupOperationId, PendingBackupStatus, RepositoryAccess, SnapshotError, Storage,
    pending_backups_with_access,
};

use super::running::Failure;

pub(super) enum Action {
    Continue(BackupOperationId, RepositoryAccess),
    Check(BackupOperationId, RepositoryAccess),
}

impl Action {
    pub(super) fn request(&self) -> (BackupOperationId, RepositoryAccess) {
        match self {
            Self::Continue(id, access) | Self::Check(id, access) => (*id, access.clone()),
        }
    }
}

pub(super) struct Outcome {
    pub(super) title: &'static str,
    pub(super) lines: Vec<String>,
    pub(super) action: Option<Action>,
}

impl Outcome {
    fn new(title: &'static str, detail: impl Into<String>) -> Self {
        Self {
            title,
            lines: vec![detail.into()],
            action: None,
        }
    }

    pub(super) fn failed(error: impl std::fmt::Display) -> Self {
        Self::new("Backup failed", error.to_string())
    }

    pub(super) async fn resolve(
        failure: Failure,
        observed_operation: Option<BackupOperationId>,
        storage: Storage,
        access: &RepositoryAccess,
    ) -> Self {
        match failure {
            Failure::Snapshot(SnapshotError::BackupCanceled { operation_id }) => {
                let outcome = Self::new("Backup canceled", "Canceled before publication.");
                match operation_id.or(observed_operation) {
                    Some(id) => outcome.check_checkpoint(storage, access, id).await,
                    None => outcome,
                }
            }
            Failure::Snapshot(SnapshotError::PublicationConflict { operation_id }) => {
                Self::new(
                    "Backup publication conflicted",
                    "Another backup published a newer repository generation.",
                )
                .check_checkpoint(storage, access, operation_id)
                .await
            }
            Failure::Snapshot(SnapshotError::PublicationUncertain {
                operation_id,
                source,
            }) => Self {
                title: "Backup publication unconfirmed",
                lines: vec![format!("Operation {operation_id}"), source.to_string()],
                action: Some(Action::Check(operation_id, access.clone())),
            },
            Failure::Snapshot(error) => {
                let outcome = Self::failed(error);
                match observed_operation {
                    Some(id) => outcome.check_checkpoint(storage, access, id).await,
                    None => outcome,
                }
            }
            Failure::Other(message) => Self::failed(message),
        }
    }

    async fn check_checkpoint(
        mut self,
        storage: Storage,
        access: &RepositoryAccess,
        id: BackupOperationId,
    ) -> Self {
        self.lines.push(format!("Operation {id}"));
        let entry = match pending_backups_with_access(storage, access).await {
            Ok(pending) => pending
                .entries
                .into_iter()
                .find(|entry| entry.operation_id == Some(id)),
            Err(error) => {
                self.lines
                    .push(format!("Could not check the pending backup. {error}"));
                return self;
            }
        };
        match entry {
            Some(entry) => match entry.status {
                PendingBackupStatus::Resumable => {
                    self.action = Some(Action::Continue(id, access.clone()))
                }
                PendingBackupStatus::Active => self
                    .lines
                    .push("The pending backup is already active.".into()),
                PendingBackupStatus::Invalid => {
                    self.lines.push("The pending backup is invalid.".into());
                    self.lines.extend(entry.error);
                }
            },
            None => self.lines.push("No pending checkpoint was found.".into()),
        }
        self
    }
}
