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
use ratatui::widgets::{List, ListItem, ListState, Paragraph};
use tokio::runtime::Runtime;

use super::snapshot_directory::{DirectoryPageRequest, PAGE_SIZE};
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

struct Folder {
    path: PathBuf,
    entries: Vec<DirectoryEntry>,
    next: Option<PathBuf>,
}

impl Folder {
    fn new(path: PathBuf, page: SnapshotDirectoryPage) -> Self {
        Self {
            path,
            entries: page.entries,
            next: page.next,
        }
    }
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
}

impl Search {
    fn new(path: PathBuf, query: String) -> Self {
        Self {
            query: query.to_lowercase(),
            entries: Vec::new(),
            pending: vec![(path, None)],
            limit: PAGE_SIZE.get(),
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
    }
}

pub(super) struct Selector {
    folders: Vec<Folder>,
    selected: BTreeSet<PathBuf>,
    list: ListState,
    search: Option<Search>,
    editing: Option<String>,
    message: Option<String>,
}

impl Selector {
    pub(super) fn new(root: SnapshotDirectoryPage, selected: Vec<PathBuf>) -> Self {
        Self {
            folders: vec![Folder::new(PathBuf::new(), root)],
            selected: selected.into_iter().collect(),
            list: ListState::default().with_selected(Some(0)),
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
                self.folders.push(Folder::new(request.page.path, page));
                self.search = None;
                self.reset_cursor();
            }
            PagePurpose::More => {
                let folder = self.folders.last_mut().expect("open folder");
                folder.entries.extend(page.entries);
                folder.next = page.next;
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

    fn folder(&self) -> &Folder {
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

    fn move_cursor(&mut self, amount: isize) {
        let count = self.entries().len() + usize::from(self.has_more());
        let next = self
            .list
            .selected()
            .unwrap_or_default()
            .saturating_add_signed(amount)
            .min(count.saturating_sub(1));
        self.list.select(Some(next));
    }

    fn reset_cursor(&mut self) {
        self.list = ListState::default().with_selected(Some(0));
    }

    fn action(&mut self, key: KeyCode) -> SelectorAction {
        self.message = None;
        let cursor = self.list.selected().unwrap_or_default();
        let more_row = self.has_more() && cursor == self.entries().len();
        match key {
            KeyCode::Esc if self.search.is_some() => {
                self.search = None;
                self.reset_cursor();
            }
            KeyCode::Esc => return SelectorAction::Back,
            KeyCode::Left | KeyCode::Backspace
                if self.search.is_none() && self.folders.len() > 1 =>
            {
                self.folders.pop();
                self.reset_cursor();
            }
            KeyCode::Up => self.move_cursor(-1),
            KeyCode::Down => self.move_cursor(1),
            KeyCode::PageUp => self.move_cursor(-10),
            KeyCode::PageDown if !more_row => self.move_cursor(10),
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
                self.reset_cursor();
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
        let [heading, context, filter, body, status, help, secondary] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Min(1),
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Length(1),
        ])
        .areas(area);
        let title = Style::new().fg(theme.accent).add_modifier(Modifier::BOLD);
        let muted = Style::new().fg(theme.muted);
        frame.render_widget(Paragraph::new("Select restore paths").style(title), heading);
        let directory = &self.folder().path;
        let location = if directory.as_os_str().is_empty() {
            "/".to_owned()
        } else {
            display_path(directory)
        };
        frame.render_widget(Paragraph::new(location).style(muted), context);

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
                let name = if self.search.is_some() {
                    entry.path.as_os_str()
                } else {
                    entry
                        .path
                        .file_name()
                        .expect("a directory entry has a name")
                };
                let marker = self.checkmark(&entry.path);
                let suffix = if entry.entry_type == PathEntryType::Directory {
                    "/"
                } else {
                    ""
                };
                let label = format!("{marker} {}{suffix}", display_path(Path::new(name)));
                ListItem::new(label)
            })
            .collect();
        if self.has_more() {
            rows.push(ListItem::new("Load more…").style(title));
        }
        if rows.is_empty() && !loading && !self.is_searching() {
            let hint = if self.search.is_some() {
                "No matches"
            } else {
                "Empty directory"
            };
            rows.push(ListItem::new(hint).style(muted));
        }
        let list = List::new(rows)
            .highlight_style(theme.selection())
            .highlight_symbol("› ");
        frame.render_stateful_widget(list, body, &mut self.list);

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
            let on_more = self.has_more() && self.list.selected() == Some(self.entries().len());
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
