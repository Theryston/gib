mod job;
mod view;

use std::path::PathBuf;
use std::sync::Arc;

use crossterm::event::{Event, KeyCode};
use gib_core::{Repository, RestorePlan, RestoreSnapshot, SnapshotDirectoryPage, SnapshotId};

use super::super::pointer::{Gesture, Pointer};
use super::super::restore::{PageRequest, Selector, SelectorAction};
use super::{Read, Worker};
use job::RunningRestore;

pub(super) struct DashboardRestore {
    repository: Repository,
    snapshot: SnapshotId,
    target: PathBuf,
    phase: Phase,
    pointer: Pointer<Target>,
    scroll: u16,
    page_size: u16,
}

enum Phase {
    Selecting(Box<Selection>),
    Planning(Read<RestorePlan>),
    Review(Box<RestorePlan>),
    Running(RunningRestore),
    Result(view::ResultView),
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum Target {
    Approve,
    Back,
    Body,
}

impl DashboardRestore {
    pub(super) fn new(
        repository: Repository,
        snapshot: SnapshotId,
        target: PathBuf,
        selection: Option<(Arc<RestoreSnapshot>, Selector)>,
    ) -> Self {
        let phase = if let Some((snapshot, selector)) = selection {
            Phase::Selecting(Box::new(Selection {
                snapshot,
                selector,
                read: None,
            }))
        } else {
            Self::plan(repository.clone(), snapshot, target.clone(), None)
        };
        Self {
            repository,
            snapshot,
            target,
            phase,
            pointer: Pointer::new(),
            scroll: 0,
            page_size: 1,
        }
    }

    pub(super) fn is_selecting(&self) -> bool {
        matches!(self.phase, Phase::Selecting(_))
    }

    pub(super) fn is_loading(&self) -> bool {
        match &self.phase {
            Phase::Planning(_) | Phase::Running(_) => true,
            Phase::Selecting(selection) => selection.read.is_some(),
            _ => false,
        }
    }

    fn plan(
        repository: Repository,
        snapshot: SnapshotId,
        target: PathBuf,
        paths: Option<Vec<PathBuf>>,
    ) -> Phase {
        match Worker::read(move || async move {
            RestoreSnapshot::open_with_repository(repository, &snapshot.to_string())
                .await?
                .plan(target, paths)
                .await
        }) {
            Ok(worker) => Phase::Planning(worker),
            Err(error) => Phase::Result(view::ResultView::failed(error.to_string())),
        }
    }

    fn restore(&mut self) {
        if !matches!(self.phase, Phase::Review(_)) {
            return;
        }
        let Phase::Review(plan) = std::mem::replace(
            &mut self.phase,
            Phase::Result(view::ResultView::failed("Could not start restore.".into())),
        ) else {
            unreachable!("review contains a restore plan");
        };
        let plan = if plan.collisions().is_empty() {
            *plan
        } else {
            plan.with_overwrite()
        };
        self.scroll = 0;
        self.phase = match RunningRestore::start(plan) {
            Ok(job) => Phase::Running(job),
            Err(error) => Phase::Result(view::ResultView::failed(error.to_string())),
        };
    }

    fn back(&mut self) -> bool {
        if let Phase::Running(job) = &mut self.phase {
            job.canceling = true;
            job.worker.cancel();
            true
        } else {
            false
        }
    }

    pub(super) fn interrupt(&mut self) -> bool {
        self.back()
    }

    pub(super) fn handle(&mut self, event: Event) -> bool {
        if let Phase::Selecting(selection) = &mut self.phase {
            match selection.handle(event) {
                SelectorAction::Back => return false,
                SelectorAction::Review(paths) => {
                    self.phase = Self::plan(
                        self.repository.clone(),
                        self.snapshot,
                        self.target.clone(),
                        Some(paths),
                    );
                }
                SelectorAction::Read(request) => selection.start(request),
                SelectorAction::Stay => {}
            }
            return true;
        }
        if let Event::Mouse(mouse) = event {
            match self.pointer.handle(mouse) {
                Some(Gesture::Click {
                    target: Some(Target::Approve),
                    ..
                }) => self.restore(),
                Some(Gesture::Click {
                    target: Some(Target::Back),
                    ..
                }) => return self.back(),
                Some(Gesture::Scroll {
                    target: Target::Body,
                    down,
                }) => {
                    self.scroll_with(if down { KeyCode::Down } else { KeyCode::Up });
                }
                _ => {}
            }
            return true;
        }
        let Event::Key(key) = event else { return true };
        if key.code == KeyCode::Esc {
            return self.back();
        }
        match &self.phase {
            Phase::Review(plan) => match key.code {
                KeyCode::Enter if plan.collisions().is_empty() => self.restore(),
                KeyCode::Char('y' | 'Y') => self.restore(),
                KeyCode::Char('n' | 'N') => return false,
                code => self.scroll_with(code),
            },
            Phase::Result(_) if key.code == KeyCode::Enter => return false,
            Phase::Result(_) => self.scroll_with(key.code),
            _ => {}
        }
        true
    }

    fn scroll_with(&mut self, code: KeyCode) {
        self.scroll = match code {
            KeyCode::Up => self.scroll.saturating_sub(1),
            KeyCode::Down => self.scroll.saturating_add(1),
            KeyCode::PageUp => self.scroll.saturating_sub(self.page_size),
            KeyCode::PageDown => self.scroll.saturating_add(self.page_size),
            KeyCode::Home => 0,
            KeyCode::End => u16::MAX,
            _ => self.scroll,
        };
    }

    pub(super) fn tick(&mut self) -> bool {
        match &mut self.phase {
            Phase::Selecting(selection) => return selection.tick(),
            Phase::Planning(worker) => {
                let Some(result) = worker.poll() else {
                    return false;
                };
                self.scroll = 0;
                self.phase = match result {
                    Ok(Ok(Some(plan))) => Phase::Review(Box::new(plan)),
                    Ok(Err(error)) => Phase::Result(view::ResultView::failed(error.to_string())),
                    _ => Phase::Result(view::ResultView::failed(
                        "Could not plan the restore.".into(),
                    )),
                };
            }
            Phase::Running(job) => {
                if let Some(result) = job.worker.poll() {
                    let result = match result {
                        Ok(Ok(outcome)) => view::ResultView::outcome(&outcome),
                        Ok(Err(error)) => view::ResultView::failed(error.to_string()),
                        Err(_) => view::ResultView::failed("The restore worker failed.".into()),
                    };
                    self.phase = Phase::Result(result);
                } else {
                    job.poll_activity();
                }
            }
            _ => return false,
        }
        true
    }
}

struct Selection {
    snapshot: Arc<RestoreSnapshot>,
    selector: Selector,
    read: Option<(PageRequest, Read<SnapshotDirectoryPage>)>,
}

impl Selection {
    fn handle(&mut self, event: Event) -> SelectorAction {
        if self.read.is_some() {
            match &event {
                Event::Key(key) if key.code == KeyCode::Esc => self.read = None,
                Event::Key(key)
                    if matches!(
                        key.code,
                        KeyCode::Char(' ') | KeyCode::Enter | KeyCode::Up | KeyCode::Down
                    ) => {}
                _ => return SelectorAction::Stay,
            }
        }
        self.selector.handle(event)
    }

    fn start(&mut self, request: PageRequest) {
        if self.read.is_some() {
            return;
        }
        let snapshot = Arc::clone(&self.snapshot);
        let fetch = request.clone();
        match Worker::read(move || async move { fetch.page.fetch(&snapshot).await }) {
            Ok(worker) => self.read = Some((request, worker)),
            Err(error) => self
                .selector
                .read_failed(&request, format!("Could not read snapshot paths. {error}")),
        }
    }

    fn tick(&mut self) -> bool {
        let mut changed = false;
        if let Some((_, worker)) = &mut self.read {
            let Some(result) = worker.poll() else {
                return false;
            };
            let (request, _) = self.read.take().expect("a completed directory read");
            match result {
                Ok(Ok(Some(page))) => self.selector.apply_page(request, page),
                Ok(Ok(None)) => {}
                Ok(Err(error)) => self
                    .selector
                    .read_failed(&request, format!("Could not read snapshot paths. {error}")),
                Err(_) => self
                    .selector
                    .read_failed(&request, "The snapshot path worker failed.".into()),
            }
            changed = true;
        }
        if let Some(request) = self.selector.next_search_page() {
            self.start(request);
            return true;
        }
        changed
    }
}
