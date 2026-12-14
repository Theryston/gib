use std::future::Future;
use std::io;
use std::thread::{self, JoinHandle};

use gib_core::SnapshotError;
use tokio::sync::oneshot;

use crate::snapshot_command::runtime;

/// Runs one task and keeps its completion separate from any progress updates.
pub(super) struct Worker<T> {
    thread: Option<JoinHandle<T>>,
    cancel: Option<Box<dyn FnOnce() + Send>>,
}

impl<T: Send + 'static> Worker<T> {
    pub(super) fn spawn(
        task: impl FnOnce() -> T + Send + 'static,
        cancel: impl FnOnce() + Send + 'static,
    ) -> io::Result<Self> {
        Ok(Self {
            thread: Some(thread::Builder::new().name("gib-log".into()).spawn(task)?),
            cancel: Some(Box::new(cancel)),
        })
    }

    pub(super) fn poll(&mut self) -> Option<thread::Result<T>> {
        if !self.thread.as_ref()?.is_finished() {
            return None;
        }
        self.cancel = None;
        self.thread.take().map(JoinHandle::join)
    }
}

impl<T> Worker<T> {
    pub(super) fn cancel(&mut self) {
        if let Some(cancel) = self.cancel.take() {
            cancel();
        }
    }
}

impl<T: Send + 'static> Worker<Result<Option<T>, SnapshotError>> {
    pub(super) fn read<F>(task: impl FnOnce() -> F + Send + 'static) -> io::Result<Self>
    where
        F: Future<Output = Result<T, SnapshotError>>,
    {
        let (cancel, canceled) = oneshot::channel();
        Self::spawn(
            move || {
                runtime()?.block_on(async move {
                    tokio::select! {
                        biased;
                        _ = canceled => Ok(None),
                        result = task() => result.map(Some),
                    }
                })
            },
            move || {
                let _ = cancel.send(());
            },
        )
    }
}

impl<T> Drop for Worker<T> {
    fn drop(&mut self) {
        self.cancel();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}
