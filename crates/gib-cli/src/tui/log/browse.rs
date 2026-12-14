use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crossterm::event::KeyCode;
use gib_core::{
    DirectoryEntry, PathEntryType, Repository, RestoreSnapshot, SnapshotDirectoryPage, SnapshotId,
};
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::widgets::ListItem;

use super::super::components::{Select, message, panel};
use super::super::pointer::Pointer;
use super::super::theme::Theme;
use super::{Read, Target, View, Worker};
use crate::terminal::display_path;

const PAGE_SIZE: NonZeroUsize = NonZeroUsize::new(64).expect("nonempty directory page");

#[derive(Clone, Default)]
struct Request {
    path: PathBuf,
    after: Option<PathBuf>,
}

struct Folder {
    path: PathBuf,
    entries: Vec<DirectoryEntry>,
    next: Option<PathBuf>,
    selection: Select,
}

impl Folder {
    fn len(&self) -> usize {
        self.entries.len() + usize::from(self.next.is_some())
    }
}

pub(super) struct Browser {
    pub(super) previous_view: View,
    pub(super) error: Option<String>,
    id: SnapshotId,
    repository: Repository,
    snapshot: Option<Arc<RestoreSnapshot>>,
    folders: Vec<Folder>,
    read: Option<Read<(Arc<RestoreSnapshot>, SnapshotDirectoryPage)>>,
    request: Request,
    page_size: usize,
}

impl Browser {
    pub(super) fn new(repository: Repository, id: SnapshotId, previous_view: View) -> Self {
        let mut browser = Self {
            previous_view,
            error: None,
            id,
            repository,
            snapshot: None,
            folders: Vec::new(),
            read: None,
            request: Request::default(),
            page_size: 1,
        };
        browser.start(Request::default());
        browser
    }

    pub(super) fn is_loading(&self) -> bool {
        self.read.is_some()
    }

    pub(super) fn has_more(&self) -> bool {
        self.folders
            .last()
            .is_some_and(|folder| folder.next.is_some())
    }

    pub(super) fn can_open(&self) -> bool {
        let Some(folder) = self.folders.last() else {
            return false;
        };
        let Some(index) = folder.selection.selected() else {
            return false;
        };
        match folder.entries.get(index) {
            Some(entry) => entry.entry_type == PathEntryType::Directory,
            None => folder.next.is_some(),
        }
    }

    pub(super) fn status(&self) -> String {
        format!("Loading directory {}…", shown_path(&self.request.path))
    }

    pub(super) fn back(&mut self) -> bool {
        self.error = None;
        if self.read.take().is_some() {
            return self.folders.is_empty();
        }
        if self.folders.len() > 1 {
            self.folders.pop();
            return false;
        }
        true
    }

    fn start(&mut self, request: Request) {
        let snapshot = self.snapshot.clone();
        let repository = self.repository.clone();
        let id = self.id;
        let page = request.clone();
        self.request = request;
        self.error = None;
        match Worker::read(move || async move {
            let snapshot = match snapshot {
                Some(snapshot) => snapshot,
                None => Arc::new(
                    RestoreSnapshot::open_with_repository(repository, &id.to_string()).await?,
                ),
            };
            let result = snapshot
                .directory_page(&page.path, page.after.as_deref(), PAGE_SIZE)
                .await?;
            Ok((snapshot, result))
        }) {
            Ok(read) => self.read = Some(read),
            Err(error) => self.show_error(&error.to_string()),
        }
    }

    pub(super) fn retry(&mut self) {
        if self.error.is_some() && !self.is_loading() {
            self.start(self.request.clone());
        }
    }

    pub(super) fn more(&mut self) {
        if self.is_loading() {
            return;
        }
        let Some(folder) = self.folders.last() else {
            return;
        };
        if let Some(after) = &folder.next {
            self.start(Request {
                path: folder.path.clone(),
                after: Some(after.clone()),
            });
        }
    }

    pub(super) fn open_selected(&mut self) {
        if self.is_loading() {
            return;
        }
        let Some(folder) = self.folders.last() else {
            return;
        };
        let Some(index) = folder.selection.selected() else {
            return;
        };
        match folder.entries.get(index) {
            Some(entry) if entry.entry_type == PathEntryType::Directory => {
                self.start(Request {
                    path: entry.path.clone(),
                    after: None,
                });
            }
            None => self.more(),
            _ => {}
        }
    }

    pub(super) fn select(&mut self, index: usize) {
        if let Some(folder) = self.folders.last_mut() {
            folder.selection.select(Some(index));
        }
    }

    pub(super) fn move_with(&mut self, code: KeyCode) {
        if let Some(folder) = self.folders.last_mut() {
            let len = folder.len();
            folder.selection.move_with(code, len, self.page_size);
        }
    }

    pub(super) fn tick(&mut self) -> bool {
        let Some(result) = self.read.as_mut().and_then(Worker::poll) else {
            return false;
        };
        self.read = None;
        match result {
            Ok(Ok(Some((snapshot, page)))) => {
                self.snapshot = Some(snapshot);
                self.apply(page);
            }
            Ok(Ok(None)) => {}
            Ok(Err(error)) => self.show_error(&error.to_string()),
            Err(_) => self.show_error("The background worker failed."),
        }
        true
    }

    fn show_error(&mut self, error: &str) {
        self.error = Some(format!(
            "Could not read directory {}. {error}",
            shown_path(&self.request.path),
        ));
    }

    fn apply(&mut self, page: SnapshotDirectoryPage) {
        if self.request.after.is_some() {
            if let Some(folder) = self.folders.last_mut() {
                folder.entries.extend(page.entries);
                folder.next = page.next;
            }
        } else {
            let mut folder = Folder {
                path: self.request.path.clone(),
                entries: page.entries,
                next: page.next,
                selection: Select::default(),
            };
            if folder.len() != 0 {
                folder.selection.select(Some(0));
            }
            self.folders.push(folder);
        }
    }

    pub(super) fn draw(
        &mut self,
        frame: &mut Frame<'_>,
        area: Rect,
        theme: Theme,
        pointer: &mut Pointer<Target>,
    ) {
        let border = panel(" Snapshot files ", theme, true);
        let inner = border.inner(area);
        frame.render_widget(border, area);
        let [id, path, rows] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Min(0),
        ])
        .areas(inner);
        message(frame, id, format!("ID {}", self.id), theme);
        let Some(folder) = self.folders.last_mut() else {
            message(frame, path, "Path /", theme);
            return;
        };
        message(
            frame,
            path,
            format!("Path {}", shown_path(&folder.path)),
            theme,
        );
        self.page_size = usize::from(rows.height).max(1);
        if folder.len() == 0 {
            message(frame, rows, "Empty directory", theme);
            return;
        }
        let mut items: Vec<_> = folder
            .entries
            .iter()
            .map(|entry| {
                let name = entry.path.file_name().map(Path::new).unwrap_or(&entry.path);
                let suffix = match entry.entry_type {
                    PathEntryType::Directory => "/",
                    PathEntryType::Symlink => " (link)",
                    _ => "",
                };
                ListItem::new(format!("{}{suffix}", display_path(name)))
            })
            .collect();
        if folder.next.is_some() {
            items.push(ListItem::new("Load more entries"));
        }
        let len = items.len();
        pointer.add(rows, Target::FolderList);
        folder.selection.render(frame, rows, items, theme);
        folder
            .selection
            .target_rows(frame, rows, len, theme, pointer, Target::Entry);
    }
}

fn shown_path(path: &Path) -> String {
    format!("/{}", display_path(path))
}
