use std::path::PathBuf;
pub(crate) mod backup;
mod browse;
mod details;
mod password;
mod progress;
mod restore;
mod view;
mod worker;

use std::time::Duration;

use crossterm::event::{Event, KeyCode, MouseEvent};
use gib_core::{
    BackupOutcome, Repository, RepositoryAccess, RepositoryError, RepositoryKey,
    RepositoryProtection, SnapshotError, SnapshotId, SnapshotSummary, Storage,
};
use ratatui::Frame;
use ratatui::layout::Rect;

use super::components::{Select, TextField};
use super::pointer::{Gesture, Pointer};
use super::theme::Theme;
use super::{Screen, run};
use crate::command::{CommandError, CommandOutput};
use crate::log_command::read_inventory;
use browse::Browser;
use password::PasswordPrompt;
use worker::Worker;

pub(crate) fn open(
    name: String,
    key: RepositoryKey,
    storage: Storage,
    access: RepositoryAccess,
    backup_defaults: backup::Defaults,
    restore_target: PathBuf,
) -> Result<CommandOutput, CommandError> {
    let mut app = App {
        name,
        key,
        storage,
        initial_access: access.clone(),
        access,
        repository: None,
        unlock: None,
        can_initialize: false,
        first_backup_started: false,
        snapshots: Vec::new(),
        visible: Vec::new(),
        selection: Select::default(),
        filter: TextField::new("", false),
        filtering: false,
        filter_area: Rect::ZERO,
        screen: View::Inventory,
        browser: None,
        restore_target,
        restore: None,
        details_scroll: 0,
        theme: Theme::terminal(),
        pointer: Pointer::new(),
        page_size: 1,
        job: None,
        error: None,
        backup: backup::DashboardBackup::new(backup_defaults),
        backup_outcome: None,
    };
    app.start_refresh(None);
    run(&mut app).map_err(CommandError::Terminal)?;
    Ok(CommandOutput::TuiClosed)
}

type Read<T> = Worker<Result<Option<T>, SnapshotError>>;
enum Inventory {
    Initialized(Repository, Vec<SnapshotSummary>),
    Uninitialized,
}

struct Unlock {
    prompt: PasswordPrompt,
    preferred: Option<SnapshotId>,
}

struct InventoryRead {
    worker: Read<Inventory>,
    preferred: Option<SnapshotId>,
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum View {
    Inventory,
    Browse,
    BackupResult,
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum Target {
    List,
    Snapshot(usize),
    Filter,
    FilterInput,
    ClearFilter,
    DetailsBody,
    Browse,
    BackupResult,
    FolderList,
    Entry(usize),
    OpenEntry,
    MoreEntries,
    RetryDirectory,
    Restore,
    Refresh,
    NewBackup,
    NewEncryptedBackup,
    Back,
    Quit,
    Unlock,
}

struct App {
    name: String,
    key: RepositoryKey,
    storage: Storage,
    initial_access: RepositoryAccess,
    access: RepositoryAccess,
    repository: Option<Repository>,
    unlock: Option<Unlock>,
    can_initialize: bool,
    first_backup_started: bool,
    snapshots: Vec<SnapshotSummary>,
    visible: Vec<usize>,
    selection: Select,
    filter: TextField,
    filtering: bool,
    filter_area: Rect,
    screen: View,
    browser: Option<Browser>,
    restore_target: PathBuf,
    restore: Option<restore::DashboardRestore>,
    details_scroll: u16,
    theme: Theme,
    pointer: Pointer<Target>,
    page_size: usize,
    job: Option<InventoryRead>,
    error: Option<String>,
    backup: backup::DashboardBackup,
    backup_outcome: Option<BackupOutcome>,
}

impl App {
    fn selected(&self) -> Option<&SnapshotSummary> {
        let index = *self.visible.get(self.selection.selected()?)?;
        self.snapshots.get(index)
    }

    fn refilter(&mut self, preferred: Option<SnapshotId>) {
        let query = self.filter.value().trim().to_lowercase();
        self.visible = self
            .snapshots
            .iter()
            .enumerate()
            .filter_map(|(index, snapshot)| {
                (query.is_empty()
                    || snapshot.id.to_string().contains(&query)
                    || snapshot
                        .comment
                        .as_ref()
                        .is_some_and(|comment| comment.to_lowercase().contains(&query)))
                .then_some(index)
            })
            .collect();
        let selected = preferred
            .and_then(|id| {
                self.visible
                    .iter()
                    .position(|&index| self.snapshots[index].id == id)
            })
            .or_else(|| (!self.visible.is_empty()).then_some(0));
        self.selection.select(selected);
    }

    fn can_start_backup(&self) -> bool {
        (self.repository.is_some() || self.can_initialize)
            && self.job.is_none()
            && self.error.is_none()
    }

    fn start_refresh(&mut self, preferred: Option<SnapshotId>) {
        if self.job.is_some() {
            return;
        }
        self.error = None;
        let repository = self.repository.clone();
        let storage = self.storage.clone();
        let access = self.access.clone();
        let clear_access = if self.can_initialize {
            RepositoryAccess::default()
        } else {
            self.initial_access.clone()
        };
        match Worker::read(move || async move {
            if let Some(repository) = repository {
                let snapshots = repository.snapshot_summaries().await?;
                return Ok(Inventory::Initialized(repository, snapshots));
            }
            let access = match Repository::protection(&storage).await? {
                RepositoryProtection::Uninitialized => return Ok(Inventory::Uninitialized),
                RepositoryProtection::Clear => &clear_access,
                RepositoryProtection::Encrypted => &access,
            };
            let (repository, snapshots) = read_inventory(storage, access).await?;
            Ok(Inventory::Initialized(repository, snapshots))
        }) {
            Ok(worker) => self.job = Some(InventoryRead { worker, preferred }),
            Err(error) => self.inventory_error(preferred, error),
        }
    }

    fn show_inventory(&mut self, result: Inventory, preferred: Option<SnapshotId>) {
        let selected = preferred.or_else(|| self.selected().map(|snapshot| snapshot.id));
        let (repository, snapshots) = match result {
            Inventory::Initialized(repository, snapshots) => (Some(repository), snapshots),
            Inventory::Uninitialized => (None, Vec::new()),
        };
        self.can_initialize = repository.is_none();
        match &repository {
            None => self.access = self.initial_access.clone(),
            Some(repository) if !repository.is_encrypted() => {
                self.access = RepositoryAccess::default()
            }
            _ => {}
        }
        self.repository = repository;
        self.snapshots = snapshots;
        self.refilter(selected);
        if let Some(id) = preferred
            && self.selected().map(|snapshot| snapshot.id) != Some(id)
        {
            if self.snapshots.iter().any(|snapshot| snapshot.id == id) {
                self.filter.clear();
                self.filtering = false;
                self.refilter(Some(id));
            } else {
                self.inventory_error(
                    Some(id),
                    "The snapshot is missing from the refreshed history.",
                );
            }
        }
    }

    fn inventory_error(&mut self, preferred: Option<SnapshotId>, error: impl std::fmt::Display) {
        self.error = Some(match preferred {
            Some(id) => format!("Committed snapshot {id}. Could not refresh snapshots. {error}"),
            None => format!("Could not load snapshots. {error}"),
        });
    }

    fn handle_unlock(&mut self, event: Event) {
        let target = match &event {
            Event::Key(key) if key.code == KeyCode::Enter => Some(Target::Unlock),
            Event::Key(key) if key.code == KeyCode::Esc => Some(Target::Back),
            Event::Mouse(mouse) => match self.pointer.handle(*mouse) {
                Some(Gesture::Click { target, .. }) => target,
                _ => None,
            },
            _ => None,
        };
        let Some(unlock) = &mut self.unlock else {
            return;
        };
        match target {
            Some(Target::Back) => self.unlock = None,
            Some(Target::Unlock) => {
                if let Some(access) = unlock.prompt.submit() {
                    self.access = access;
                    let preferred = unlock.preferred;
                    self.unlock = None;
                    self.start_refresh(preferred);
                }
            }
            _ => unlock.prompt.edit(event),
        }
    }

    fn clear_filter(&mut self) {
        let selected = self.selected().map(|snapshot| snapshot.id);
        self.filter.clear();
        self.filtering = false;
        self.refilter(selected);
    }

    fn show_browser(&mut self) {
        if self.job.is_some() {
            return;
        }
        if let (Some(repository), Some(selected)) = (&self.repository, self.selected()) {
            self.browser = Some(Browser::new(repository.clone(), selected.id));
            self.screen = View::Browse;
        }
    }

    fn show_restore(&mut self) {
        if self.job.is_none()
            && let (Some(repository), Some(snapshot)) = (&self.repository, self.selected())
        {
            let selection = if self.screen == View::Browse {
                let Some(selection) = self.browser.as_ref().and_then(Browser::restore_selection)
                else {
                    return;
                };
                Some(selection)
            } else {
                None
            };
            self.restore = Some(restore::DashboardRestore::new(
                repository.clone(),
                snapshot.id,
                self.restore_target.clone(),
                selection,
            ));
        }
    }

    fn back(&mut self) {
        if let Some(browser) = self.browser.as_mut() {
            if browser.back() {
                self.screen = View::Inventory;
                self.browser = None;
            }
        } else {
            self.screen = View::Inventory;
        }
    }

    fn act(&mut self, target: Target) -> bool {
        match target {
            Target::Quit => return false,
            Target::Back => self.back(),
            Target::Filter => self.filtering = !self.filtering,
            Target::ClearFilter => self.clear_filter(),
            Target::Browse => self.show_browser(),
            Target::Restore => self.show_restore(),
            Target::BackupResult if self.backup_outcome.is_some() => {
                self.screen = View::BackupResult;
                self.details_scroll = 0;
            }
            Target::OpenEntry | Target::MoreEntries | Target::RetryDirectory => {
                if let Some(browser) = self.browser.as_mut() {
                    match target {
                        Target::OpenEntry => browser.open_selected(),
                        Target::MoreEntries => browser.more(),
                        _ => browser.retry(),
                    }
                }
            }
            Target::NewBackup if self.can_start_backup() => {
                self.backup_outcome = None;
                let protection = match &self.repository {
                    Some(repository) if repository.is_encrypted() => backup::Protection::Encrypted,
                    Some(_) => backup::Protection::Clear,
                    None => backup::Protection::CreateClear,
                };
                self.backup.open_editor(protection);
            }
            Target::NewEncryptedBackup if self.can_initialize && self.can_start_backup() => {
                self.backup_outcome = None;
                self.backup.open_editor(backup::Protection::CreateEncrypted);
            }
            Target::Refresh => self.start_refresh(None),
            _ => {}
        }
        true
    }

    fn scroll_details(&mut self, key: KeyCode) {
        let page = self.page_size.min(u16::MAX as usize) as u16;
        let scroll = self.details_scroll;
        self.details_scroll = match key {
            KeyCode::Down => scroll.saturating_add(1),
            KeyCode::Up => scroll.saturating_sub(1),
            KeyCode::PageDown => scroll.saturating_add(page),
            KeyCode::PageUp => scroll.saturating_sub(page),
            KeyCode::Home => 0,
            KeyCode::End => u16::MAX,
            _ => scroll,
        };
    }

    fn mouse(&mut self, event: MouseEvent) -> bool {
        match self.pointer.handle(event) {
            Some(Gesture::Click {
                target: Some(Target::Snapshot(index)),
                double,
                ..
            }) => {
                self.selection.select(Some(index));
                self.details_scroll = 0;
                if double {
                    self.filtering = false;
                    self.show_browser();
                }
            }
            Some(Gesture::Click {
                target: Some(Target::Entry(index)),
                double,
                ..
            }) => {
                if let Some(browser) = self.browser.as_mut() {
                    browser.select(index);
                    if double {
                        browser.open_selected();
                    }
                }
            }
            Some(Gesture::Click {
                target: Some(Target::FilterInput),
                at,
                ..
            }) => {
                self.filtering = true;
                self.filter.place_cursor(self.filter_area, at, true);
            }
            Some(Gesture::Click {
                target: Some(target),
                ..
            }) => return self.act(target),
            Some(Gesture::Scroll { target, down }) => {
                let key = if down { KeyCode::Down } else { KeyCode::Up };
                match target {
                    Target::List | Target::Snapshot(_) => {
                        self.details_scroll = 0;
                        self.selection
                            .move_with(key, self.visible.len(), self.page_size);
                    }
                    Target::DetailsBody => self.scroll_details(key),
                    Target::FolderList | Target::Entry(_) => {
                        if let Some(browser) = self.browser.as_mut() {
                            browser.move_with(key);
                        }
                    }
                    _ => {}
                }
            }
            _ => {}
        }
        true
    }
}

impl Screen for App {
    fn draw(&mut self, frame: &mut Frame<'_>) {
        view::draw(self, frame);
        if let Some(restore) = self.restore.as_mut() {
            restore.draw(frame, self.theme);
        }
    }

    fn handle(&mut self, event: Event) -> bool {
        if self.unlock.is_some() {
            self.handle_unlock(event);
            return true;
        }
        if let Some(restore) = self.restore.as_mut() {
            if !restore.handle(event) {
                self.restore = None;
            }
            return true;
        }
        if self.backup.is_open() {
            self.backup.handle(event, &self.storage, &mut self.access);
            self.first_backup_started |= self.can_initialize && self.backup.is_running();
            if !self.backup.is_open() && std::mem::take(&mut self.first_backup_started) {
                self.start_refresh(None);
            }
            return true;
        }
        if let Event::Mouse(event) = event {
            return self.mouse(event);
        }
        if self.filtering {
            match event {
                Event::Key(key) if key.code == KeyCode::Enter => self.filtering = false,
                Event::Key(key) if key.code == KeyCode::Esc => self.clear_filter(),
                _ => {
                    let selected = self.selected().map(|snapshot| snapshot.id);
                    self.filter.handle(&event);
                    self.refilter(selected);
                }
            }
            return true;
        }

        let Event::Key(key) = event else {
            return true;
        };
        match (self.screen, key.code) {
            (_, KeyCode::Char('q' | 'Q')) => self.act(Target::Quit),
            (View::Browse | View::BackupResult, KeyCode::Esc | KeyCode::Left) => {
                self.act(Target::Back)
            }
            (View::Inventory | View::Browse, KeyCode::Char('s' | 'S')) => self.act(Target::Restore),
            (View::Browse, KeyCode::Enter | KeyCode::Right) => self.act(Target::OpenEntry),
            (View::Browse, KeyCode::Char('m' | 'M')) => self.act(Target::MoreEntries),
            (View::Browse, KeyCode::Char('r' | 'R')) => self.act(Target::RetryDirectory),
            (View::Browse, code) => {
                if let Some(browser) = self.browser.as_mut() {
                    browser.move_with(code);
                }
                true
            }
            (View::BackupResult, code) => {
                self.scroll_details(code);
                true
            }
            (View::Inventory, KeyCode::Esc) => {
                if self.filter.value().is_empty() {
                    self.act(Target::Quit)
                } else {
                    self.act(Target::ClearFilter)
                }
            }
            (View::Inventory, KeyCode::Char('/')) => self.act(Target::Filter),
            (View::Inventory, KeyCode::Char('r' | 'R')) => self.act(Target::Refresh),
            (View::Inventory, KeyCode::Char('n' | 'N')) => self.act(Target::NewBackup),
            (View::Inventory, KeyCode::Enter | KeyCode::Right) => self.act(Target::Browse),
            (View::Inventory, KeyCode::Char('e' | 'E')) => self.act(Target::NewEncryptedBackup),
            (View::Inventory, KeyCode::Char('o' | 'O')) => self.act(Target::BackupResult),
            (View::Inventory, code) => {
                self.selection
                    .move_with(code, self.visible.len(), self.page_size);
                self.details_scroll = 0;
                true
            }
        }
    }

    fn interrupt(&mut self) -> bool {
        if self.unlock.take().is_some() {
            return true;
        }
        let Some(restore) = self.restore.as_mut() else {
            return self.backup.interrupt();
        };
        if !restore.interrupt() {
            self.restore = None;
        }
        true
    }

    fn poll_interval(&self) -> Duration {
        let loading = self.job.is_some()
            || self.backup.is_running()
            || self.browser.as_ref().is_some_and(Browser::is_loading)
            || self
                .restore
                .as_ref()
                .is_some_and(restore::DashboardRestore::is_loading);
        Duration::from_millis(if loading { 50 } else { 120 })
    }

    fn tick(&mut self) -> bool {
        if let Some(restore) = self.restore.as_mut() {
            return restore.tick();
        }
        if self.backup.is_open() {
            return match self.backup.tick() {
                backup::Update::Unchanged => false,
                backup::Update::Redraw => true,
                backup::Update::Committed(outcome) => {
                    self.first_backup_started = false;
                    let id = outcome.snapshot_id;
                    self.backup_outcome = Some(outcome);
                    self.start_refresh(Some(id));
                    true
                }
            };
        }
        if let Some(browser) = self.browser.as_mut() {
            return browser.tick();
        }
        let Some(read) = &mut self.job else {
            return false;
        };
        let Some(result) = read.worker.poll() else {
            return false;
        };
        let preferred = read.preferred;
        self.job = None;
        match result {
            Ok(Ok(Some(inventory))) => self.show_inventory(inventory, preferred),
            Ok(Ok(None)) => {}
            Ok(Err(error)) => {
                if let SnapshotError::Repository(
                    RepositoryError::PasswordRequired { .. }
                    | RepositoryError::AuthenticationFailed { .. },
                ) = &error
                {
                    let message = matches!(
                        error,
                        SnapshotError::Repository(RepositoryError::AuthenticationFailed { .. })
                    )
                    .then(|| error.to_string());
                    self.unlock = Some(Unlock {
                        prompt: PasswordPrompt::unlock(message),
                        preferred,
                    });
                }
                self.inventory_error(preferred, error);
            }
            Err(_) => self.inventory_error(preferred, "The background worker failed."),
        }
        true
    }
}
