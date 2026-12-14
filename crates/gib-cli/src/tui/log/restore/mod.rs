mod job;
mod view;

use std::path::PathBuf;
use std::sync::Arc;

use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
use gib_core::{Repository, RestorePlan, RestoreSnapshot, SnapshotDirectoryPage, SnapshotId};
use ratatui::layout::Rect;

use super::super::components::{Confirm, TextField};
use super::super::pointer::{Gesture, Pointer};
use super::super::restore::{PageRequest, Selector, SelectorAction};
use super::{Read, Worker};
use job::RunningRestore;

#[derive(Clone)]
pub(crate) struct Defaults {
    pub(crate) working_directory: PathBuf,
    pub(crate) target: PathBuf,
}

pub(super) struct DashboardRestore {
    repository: Repository,
    snapshot: SnapshotId,
    defaults: Defaults,
    target: TextField,
    paths: Option<Vec<PathBuf>>,
    phase: Phase,
    error: Option<String>,
    confirmation: Confirm,
    pointer: Pointer<Target>,
    target_area: Rect,
    scroll: u16,
    page_size: u16,
}

enum Phase {
    Form,
    OpeningPaths(Read<(Arc<RestoreSnapshot>, SnapshotDirectoryPage)>),
    Selecting(Box<Selection>),
    Planning(Read<Review>),
    Review(Box<Review>),
    Running(RunningRestore),
    Result(view::ResultView),
}

struct Review {
    plan: RestorePlan,
    preview: String,
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum Target {
    Input,
    Review,
    SelectPaths,
    AllPaths,
    Approve,
    Back,
    Cancel,
    Body,
}

impl DashboardRestore {
    pub(super) fn new(repository: Repository, snapshot: SnapshotId, defaults: &Defaults) -> Self {
        Self {
            repository,
            snapshot,
            defaults: defaults.clone(),
            target: TextField::new(defaults.target.to_string_lossy(), false),
            paths: None,
            phase: Phase::Form,
            error: None,
            confirmation: Confirm::default(),
            pointer: Pointer::new(),
            target_area: Rect::ZERO,
            scroll: 0,
            page_size: 1,
        }
    }

    pub(super) fn is_loading(&self) -> bool {
        match &self.phase {
            Phase::OpeningPaths(_) | Phase::Planning(_) | Phase::Running(_) => true,
            Phase::Selecting(selection) => selection.read.is_some(),
            _ => false,
        }
    }

    fn select_paths(&mut self) {
        let repository = self.repository.clone();
        let id = self.snapshot;
        self.error = None;
        match Worker::read(move || async move {
            let snapshot =
                Arc::new(RestoreSnapshot::open_with_repository(repository, &id.to_string()).await?);
            let root = PageRequest::root().fetch(&snapshot).await?;
            Ok((snapshot, root))
        }) {
            Ok(worker) => self.phase = Phase::OpeningPaths(worker),
            Err(error) => self.error = Some(format!("Could not open snapshot paths. {error}")),
        }
    }

    fn plan(&mut self) {
        let input = self.target.value();
        if input.is_empty() {
            self.error = Some("Enter a restore target.".into());
            return;
        }
        let target = if input == self.defaults.target.to_string_lossy() {
            self.defaults.target.clone()
        } else {
            self.defaults.working_directory.join(input)
        };
        let repository = self.repository.clone();
        let id = self.snapshot;
        let paths = self.paths.clone();
        self.error = None;
        match Worker::read(move || async move {
            let plan = RestoreSnapshot::open_with_repository(repository, &id.to_string())
                .await?
                .plan(target, paths)
                .await?;
            let preview = view::review_text(&plan);
            Ok(Review { plan, preview })
        }) {
            Ok(worker) => self.phase = Phase::Planning(worker),
            Err(error) => self.error = Some(format!("Could not plan the restore. {error}")),
        }
    }

    fn restore(&mut self) {
        let Phase::Review(review) = std::mem::replace(&mut self.phase, Phase::Form) else {
            return;
        };
        let plan = review.plan;
        let plan = if plan.collisions().is_empty() {
            plan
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
        match &mut self.phase {
            Phase::Form | Phase::Result(_) => return false,
            Phase::OpeningPaths(_)
            | Phase::Selecting(_)
            | Phase::Planning(_)
            | Phase::Review(_) => {
                self.phase = Phase::Form;
                self.scroll = 0;
            }
            Phase::Running(job) => {
                job.canceling = true;
                job.worker.cancel();
            }
        }
        true
    }

    pub(super) fn interrupt(&mut self) -> bool {
        self.back()
    }

    pub(super) fn handle(&mut self, event: Event) -> bool {
        if let Phase::Selecting(selection) = &mut self.phase {
            match selection.handle(event) {
                SelectorAction::Back => return self.back(),
                SelectorAction::Review(paths) => {
                    self.phase = Phase::Form;
                    self.paths = Some(paths);
                    self.plan();
                }
                SelectorAction::Read(request) => selection.start(request),
                SelectorAction::Stay => {}
            }
            return true;
        }
        if let Event::Mouse(event) = event {
            match self.pointer.handle(event) {
                Some(Gesture::Click {
                    target: Some(target),
                    at,
                    ..
                }) => match target {
                    Target::Input => self.target.place_cursor(self.target_area, at, true),
                    Target::Review => self.plan(),
                    Target::SelectPaths => self.select_paths(),
                    Target::AllPaths => self.paths = None,
                    Target::Approve => self.restore(),
                    Target::Back | Target::Cancel => return self.back(),
                    Target::Body => {}
                },
                Some(Gesture::Drag {
                    target: Target::Input,
                    from,
                    to,
                    began,
                }) => {
                    self.target.drag(self.target_area, from, to, began, true);
                }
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
        let key = match event {
            Event::Key(key) => Some(key),
            _ => None,
        };
        let code = key.map(|key| key.code);
        if code == Some(KeyCode::Esc) {
            return self.back();
        }
        match self.phase {
            Phase::Form => match key {
                Some(KeyEvent {
                    code: KeyCode::Enter,
                    ..
                }) => self.plan(),
                Some(KeyEvent {
                    code: KeyCode::Tab, ..
                }) => self.select_paths(),
                Some(KeyEvent {
                    code: KeyCode::BackTab,
                    ..
                }) => self.paths = None,
                Some(KeyEvent {
                    code: KeyCode::Char('a'),
                    modifiers,
                    ..
                }) if modifiers.contains(KeyModifiers::CONTROL) => self.target.select_all(),
                _ => self.target.handle(&event),
            },
            Phase::Review(_) => {
                if let Some(code) = code {
                    match self.confirmation.handle(code) {
                        Some(true) => self.restore(),
                        Some(false) => return self.back(),
                        None => self.scroll_with(code),
                    }
                }
            }
            Phase::Result(_) => {
                if let Some(code) = code {
                    if code == KeyCode::Enter {
                        return false;
                    }
                    self.scroll_with(code);
                }
            }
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
            Phase::OpeningPaths(worker) => {
                let Some(result) = worker.poll() else {
                    return false;
                };
                self.phase = match result {
                    Ok(Ok(Some((snapshot, root)))) => Phase::Selecting(Box::new(Selection {
                        snapshot,
                        selector: Selector::new(root, self.paths.clone().unwrap_or_default()),
                        read: None,
                    })),
                    Ok(Ok(None)) => Phase::Form,
                    Ok(Err(error)) => {
                        self.error = Some(format!("Could not open snapshot paths. {error}"));
                        Phase::Form
                    }
                    Err(_) => {
                        self.error = Some("The snapshot path worker failed.".into());
                        Phase::Form
                    }
                };
            }
            Phase::Selecting(selection) => return selection.tick(),
            Phase::Planning(worker) => {
                let Some(result) = worker.poll() else {
                    return false;
                };
                match result {
                    Ok(Ok(Some(review))) => {
                        self.confirmation = Confirm::default();
                        self.scroll = 0;
                        self.phase = Phase::Review(Box::new(review));
                    }
                    Ok(Ok(None)) => self.phase = Phase::Form,
                    Ok(Err(error)) => {
                        self.phase = Phase::Form;
                        self.error = Some(format!("Could not plan the restore. {error}"));
                    }
                    Err(_) => {
                        self.phase = Phase::Form;
                        self.error = Some("The restore planning worker failed.".into());
                    }
                }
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
                    return job.poll_activity();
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
        match Worker::read(move || async move { fetch.fetch(&snapshot).await }) {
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
