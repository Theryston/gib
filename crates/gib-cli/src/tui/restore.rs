use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crossterm::event::{Event, KeyCode, KeyModifiers};
use gib_core::{
    DirectoryEntry, PathEntryType, RestoreSnapshot, SnapshotDirectoryPage, SnapshotError,
};
use inquire::InquireError;
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::widgets::{ListItem, Paragraph};
use tokio::runtime::Runtime;

use super::components::Select;
use super::snapshot_directory::{DirectoryListing, DirectoryPageRequest, PAGE_SIZE, entry_label};
use super::{Screen, theme::Theme};
use crate::command::CommandError;
use crate::snapshot_command::runtime;
use crate::terminal::{display_path, visible_text};

pub(crate) fn select(snapshot: &RestoreSnapshot) -> Result<Vec<PathBuf>, CommandError> {
    let runtime = runtime()?;
    let root = runtime.block_on(DirectoryPageRequest::default().fetch(snapshot))?;
    let mut screen = StandaloneSelector {
        selector: Selector::new(root, Vec::new()),
        snapshot,
        runtime,
        result: None,
        theme: Theme::terminal(),
    };
    super::run(&mut screen).map_err(CommandError::Terminal)?;
    screen
        .result
        .ok_or(CommandError::Prompt(InquireError::OperationCanceled))?
        .map_err(Into::into)
}

#[derive(Clone)]
pub(super) struct PageRequest {
    pub(super) page: DirectoryPageRequest,
    purpose: PagePurpose,
}

#[derive(Clone, Copy)]
enum PagePurpose {
    Folder,
    More,
    Search,
}

pub(super) enum SelectorAction {
    Stay,
    Back,
    Review(Vec<PathBuf>),
    Read(PageRequest),
}

struct Search {
    query: String,
    entries: Vec<DirectoryEntry>,
    pending: Vec<(PathBuf, Option<PathBuf>)>,
    limit: usize,
    selection: Select,
}

impl Search {
    fn new(path: PathBuf, query: String) -> Self {
        Self {
            query: query.to_lowercase(),
            entries: Vec::new(),
            pending: vec![(path, None)],
            limit: PAGE_SIZE.get(),
            selection: Select::default(),
        }
    }

    fn working(&self) -> bool {
        !self.pending.is_empty() && self.entries.len() < self.limit
    }

    fn apply(&mut self, path: PathBuf, page: SnapshotDirectoryPage) {
        if let Some(after) = page.next {
            self.pending.push((path, Some(after)));
        }
        for entry in page.entries.into_iter().rev() {
            if entry.entry_type == PathEntryType::Directory {
                self.pending.push((entry.path.clone(), None));
            }
            if entry
                .path
                .to_string_lossy()
                .to_lowercase()
                .contains(&self.query)
            {
                self.entries.push(entry);
            }
        }
        if self.selection.selected().is_none() && !self.entries.is_empty() {
            self.selection.select(Some(0));
        }
    }
}

pub(super) struct Selector {
    folders: Vec<DirectoryListing>,
    selected: BTreeSet<PathBuf>,
    search: Option<Search>,
    editing: Option<String>,
    message: Option<String>,
}

impl Selector {
    pub(super) fn new(root: SnapshotDirectoryPage, selected: Vec<PathBuf>) -> Self {
        Self::from_listing(vec![DirectoryListing::new(PathBuf::new(), root)], selected)
    }

    pub(super) fn from_listing(folders: Vec<DirectoryListing>, selected: Vec<PathBuf>) -> Self {
        Self {
            folders,
            selected: selected.into_iter().collect(),
            search: None,
            editing: None,
            message: None,
        }
    }

    pub(super) fn is_searching(&self) -> bool {
        self.search.as_ref().is_some_and(Search::working)
    }

    pub(super) fn next_search_page(&mut self) -> Option<PageRequest> {
        let search = self.search.as_mut().filter(|search| search.working())?;
        let (path, after) = search.pending.pop().expect("a pending search page");
        Some(PageRequest {
            page: DirectoryPageRequest { path, after },
            purpose: PagePurpose::Search,
        })
    }

    pub(super) fn apply_page(&mut self, request: PageRequest, page: SnapshotDirectoryPage) {
        match request.purpose {
            PagePurpose::Folder => {
                self.folders
                    .push(DirectoryListing::new(request.page.path, page));
                self.search = None;
            }
            PagePurpose::More => {
                let folder = self.folders.last_mut().expect("open folder");
                folder.append(page);
            }
            PagePurpose::Search => {
                self.search
                    .as_mut()
                    .expect("active search")
                    .apply(request.page.path, page);
            }
        }
    }

    pub(super) fn read_failed(&mut self, request: &PageRequest, message: String) {
        if matches!(request.purpose, PagePurpose::Search) {
            self.search.as_mut().expect("active search").pending.clear();
        }
        self.message = Some(message);
    }

    fn folder(&self) -> &DirectoryListing {
        self.folders.last().expect("the root directory is open")
    }

    fn entries(&self) -> &[DirectoryEntry] {
        self.search
            .as_ref()
            .map_or(&self.folder().entries, |search| &search.entries)
    }

    fn has_more(&self) -> bool {
        self.search.as_ref().map_or_else(
            || self.folder().next.is_some(),
            |search| !search.pending.is_empty() && !search.working(),
        )
    }

    pub(super) fn directory(&self) -> &Path {
        &self.folder().path
    }

    fn selection(&self) -> &Select {
        self.search
            .as_ref()
            .map_or(&self.folder().selection, |search| &search.selection)
    }

    fn selection_mut(&mut self) -> &mut Select {
        if let Some(search) = &mut self.search {
            &mut search.selection
        } else {
            &mut self.folders.last_mut().expect("open folder").selection
        }
    }

    fn move_cursor(&mut self, key: KeyCode) {
        let count = self.entries().len() + usize::from(self.has_more());
        self.selection_mut().move_with(key, count, 10);
    }

    fn action(&mut self, key: KeyCode) -> SelectorAction {
        self.message = None;
        let cursor = self.selection().selected().unwrap_or_default();
        let more_row = self.has_more() && cursor == self.entries().len();
        match key {
            KeyCode::Esc if self.search.is_some() => {
                self.search = None;
            }
            KeyCode::Esc => return SelectorAction::Back,
            KeyCode::Left | KeyCode::Backspace
                if self.search.is_none() && self.folders.len() > 1 =>
            {
                self.folders.pop();
            }
            KeyCode::Up | KeyCode::Down | KeyCode::Home | KeyCode::End | KeyCode::PageUp => {
                self.move_cursor(key);
            }
            KeyCode::PageDown if !more_row => self.move_cursor(key),
            KeyCode::Char('/') => self.editing = Some(String::new()),
            KeyCode::Enter | KeyCode::Right | KeyCode::Tab | KeyCode::PageDown if more_row => {
                if let Some(search) = &mut self.search {
                    search.limit += PAGE_SIZE.get();
                } else {
                    let folder = self.folder();
                    return SelectorAction::Read(PageRequest {
                        page: DirectoryPageRequest {
                            path: folder.path.clone(),
                            after: folder.next.clone(),
                        },
                        purpose: PagePurpose::More,
                    });
                }
            }
            KeyCode::Right | KeyCode::Tab => {
                if let Some(entry) = self.entries().get(cursor)
                    && entry.entry_type == PathEntryType::Directory
                {
                    return SelectorAction::Read(PageRequest {
                        page: DirectoryPageRequest {
                            path: entry.path.clone(),
                            after: None,
                        },
                        purpose: PagePurpose::Folder,
                    });
                }
            }
            KeyCode::Char(' ') => {
                if let Some(entry) = self.entries().get(cursor) {
                    let path = entry.path.clone();
                    if self.selected.remove(&path) {
                        return SelectorAction::Stay;
                    }
                    if self.selected.iter().any(|parent| path.starts_with(parent)) {
                        self.message =
                            Some("This path is included by a selected directory.".into());
                    } else {
                        self.selected.retain(|child| !child.starts_with(&path));
                        self.selected.insert(path);
                    }
                }
            }
            KeyCode::Enter if self.selected.is_empty() => {
                self.message = Some("Select at least one path with Space.".into());
            }
            KeyCode::Enter => {
                return SelectorAction::Review(
                    std::mem::take(&mut self.selected).into_iter().collect(),
                );
            }
            _ => {}
        }
        SelectorAction::Stay
    }

    fn edit_search(&mut self, code: KeyCode) {
        let input = self.editing.as_mut().expect("editing the search");
        match code {
            KeyCode::Esc => self.editing = None,
            KeyCode::Enter => {
                let input = self.editing.take().expect("editing the search");
                self.search =
                    (!input.is_empty()).then(|| Search::new(self.folder().path.clone(), input));
            }
            KeyCode::Backspace => {
                input.pop();
            }
            KeyCode::Char(character) if !character.is_control() => input.push(character),
            _ => {}
        }
    }

    fn checkmark(&self, path: &Path) -> &'static str {
        if self
            .selected
            .iter()
            .any(|selected| path.starts_with(selected))
        {
            "[x]"
        } else if self
            .selected
            .iter()
            .any(|selected| selected.starts_with(path))
        {
            "[-]"
        } else {
            "[ ]"
        }
    }

    pub(super) fn draw(&mut self, frame: &mut Frame<'_>, area: Rect, theme: Theme, loading: bool) {
        let [heading, context, body, footer] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Min(0),
            Constraint::Length(3),
        ])
        .areas(area);
        let title = Style::new().fg(theme.accent).add_modifier(Modifier::BOLD);
        let muted = Style::new().fg(theme.muted);
        frame.render_widget(Paragraph::new("Select restore paths").style(title), heading);
        let directory = self.directory();
        let location = if directory.as_os_str().is_empty() {
            "/".to_owned()
        } else {
            display_path(directory)
        };
        frame.render_widget(Paragraph::new(location).style(muted), context);
        self.draw_listing(frame, body, theme, loading);
        self.draw_footer(frame, footer, theme, loading);
    }

    pub(super) fn draw_listing(
        &mut self,
        frame: &mut Frame<'_>,
        area: Rect,
        theme: Theme,
        loading: bool,
    ) {
        let searching = self.editing.is_some() || self.search.is_some();
        let [filter, body] =
            Layout::vertical([Constraint::Length(u16::from(searching)), Constraint::Min(0)])
                .areas(area);
        let title = Style::new().fg(theme.accent).add_modifier(Modifier::BOLD);
        let muted = Style::new().fg(theme.muted);
        let filter_text = if let Some(input) = &self.editing {
            format!("Search paths: {input}▏")
        } else if let Some(search) = &self.search {
            format!("Searching for: {}", search.query)
        } else {
            String::new()
        };
        frame.render_widget(Paragraph::new(filter_text).style(title), filter);

        let mut rows: Vec<_> = self
            .entries()
            .iter()
            .map(|entry| {
                let marker = self.checkmark(&entry.path);
                ListItem::new(format!(
                    "{marker} {}",
                    entry_label(entry, self.search.is_some())
                ))
            })
            .collect();
        if self.has_more() {
            rows.push(ListItem::new("Load more entries").style(title));
        }
        if rows.is_empty() && !loading && !self.is_searching() {
            let hint = if self.search.is_some() {
                "No matches"
            } else {
                "Empty directory"
            };
            rows.push(ListItem::new(hint).style(muted));
        }
        self.selection_mut().render(frame, body, rows, theme);
    }

    pub(super) fn draw_footer(
        &self,
        frame: &mut Frame<'_>,
        area: Rect,
        theme: Theme,
        loading: bool,
    ) {
        let [status, help, secondary] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Length(1),
        ])
        .areas(area);
        let title = Style::new().fg(theme.accent).add_modifier(Modifier::BOLD);
        let muted = Style::new().fg(theme.muted);
        let count = format!("{} selected", self.selected.len());
        let status_text = if let Some(message) = &self.message {
            format!("{count}  ·  {}", visible_text(message))
        } else if loading || self.is_searching() {
            format!("{count}  ·  Reading snapshot paths…")
        } else {
            count
        };
        frame.render_widget(Paragraph::new(status_text).style(title), status);
        let navigation = if loading {
            "↑↓ Move · Space Select"
        } else {
            "↑↓ Move · → Open · ← Back · Space Select"
        };
        frame.render_widget(Paragraph::new(navigation).style(muted), help);
        let keys = if loading {
            let back = if self.search.is_some() {
                "Esc Clear search"
            } else {
                "Esc Cancel"
            };
            let on_more =
                self.has_more() && self.selection().selected() == Some(self.entries().len());
            if !self.selected.is_empty() && !on_more {
                format!("Enter Review  ·  {back}")
            } else {
                back.into()
            }
        } else if self.editing.is_some() {
            "Enter Search  ·  Esc Cancel search".into()
        } else if self.search.is_some() {
            "/ Search  ·  Enter Review  ·  Esc Clear search".into()
        } else {
            "/ Search  ·  Enter Review  ·  Esc Cancel".into()
        };
        frame.render_widget(Paragraph::new(keys).style(muted), secondary);
    }

    pub(super) fn handle(&mut self, event: Event) -> SelectorAction {
        match event {
            Event::Paste(text) if self.editing.is_some() => {
                self.editing
                    .as_mut()
                    .expect("editing the search")
                    .extend(text.chars().filter(|character| !character.is_control()));
                SelectorAction::Stay
            }
            Event::Key(key) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                if self.editing.is_some() {
                    self.edit_search(key.code);
                    SelectorAction::Stay
                } else {
                    self.action(key.code)
                }
            }
            _ => SelectorAction::Stay,
        }
    }
}

struct StandaloneSelector<'a> {
    selector: Selector,
    snapshot: &'a RestoreSnapshot,
    runtime: Runtime,
    result: Option<Result<Vec<PathBuf>, SnapshotError>>,
    theme: Theme,
}

impl Screen for StandaloneSelector<'_> {
    fn draw(&mut self, frame: &mut Frame<'_>) {
        self.selector.draw(frame, frame.area(), self.theme, false);
    }

    fn handle(&mut self, event: Event) -> bool {
        match self.selector.handle(event) {
            SelectorAction::Stay => {}
            SelectorAction::Back => return false,
            SelectorAction::Review(paths) => {
                self.result = Some(Ok(paths));
                return false;
            }
            SelectorAction::Read(request) => {
                match self.runtime.block_on(request.page.fetch(self.snapshot)) {
                    Ok(page) => self.selector.apply_page(request, page),
                    Err(error) => {
                        self.result = Some(Err(error));
                        return false;
                    }
                }
            }
        }
        true
    }

    fn poll_interval(&self) -> Duration {
        if self.selector.is_searching() {
            Duration::ZERO
        } else {
            Duration::from_millis(120)
        }
    }

    fn tick(&mut self) -> bool {
        let Some(request) = self.selector.next_search_page() else {
            return false;
        };
        match self.runtime.block_on(request.page.fetch(self.snapshot)) {
            Ok(page) => self.selector.apply_page(request, page),
            Err(error) => {
                self.selector.read_failed(
                    &request,
                    "Could not read more snapshot paths. Enter to review or Esc to cancel.".into(),
                );
                self.result = Some(Err(error));
            }
        }
        true
    }
}
