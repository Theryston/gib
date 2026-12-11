use std::collections::BTreeSet;
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crossterm::event::{Event, KeyCode, KeyModifiers};
use gib_core::{DirectoryEntry, PathEntryType, RestoreSnapshot, SnapshotError};
use inquire::InquireError;
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout};
use ratatui::style::{Modifier, Style};
use ratatui::widgets::{List, ListItem, ListState, Paragraph};
use tokio::runtime::Runtime;

use super::{Screen, theme::Theme};
use crate::command::CommandError;
use crate::snapshot_command::runtime;
use crate::terminal::display_path;

const PAGE_SIZE: NonZeroUsize = NonZeroUsize::new(64).expect("a nonempty page");

pub(crate) fn select(snapshot: &RestoreSnapshot) -> Result<Vec<PathBuf>, CommandError> {
    let runtime = runtime()?;
    let root = Folder::open(&runtime, snapshot, PathBuf::new())?;
    let mut screen = Selector {
        snapshot,
        runtime,
        folders: vec![root],
        selected: BTreeSet::new(),
        list: ListState::default().with_selected(Some(0)),
        search: None,
        editing: None,
        message: None,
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
    fn open(
        runtime: &Runtime,
        snapshot: &RestoreSnapshot,
        path: PathBuf,
    ) -> Result<Self, SnapshotError> {
        let page = runtime.block_on(snapshot.directory_page(&path, None, PAGE_SIZE))?;
        Ok(Self {
            path,
            entries: page.entries,
            next: page.next,
        })
    }

    fn more(&mut self, runtime: &Runtime, snapshot: &RestoreSnapshot) -> Result<(), SnapshotError> {
        let page = runtime.block_on(snapshot.directory_page(
            &self.path,
            self.next.as_deref(),
            PAGE_SIZE,
        ))?;
        self.entries.extend(page.entries);
        self.next = page.next;
        Ok(())
    }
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

    fn step(&mut self, runtime: &Runtime, snapshot: &RestoreSnapshot) -> Result<(), SnapshotError> {
        let (path, after) = self.pending.pop().expect("a pending search page");
        let page = runtime.block_on(snapshot.directory_page(&path, after.as_deref(), PAGE_SIZE))?;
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
        Ok(())
    }
}

struct Selector<'a> {
    snapshot: &'a RestoreSnapshot,
    runtime: Runtime,
    folders: Vec<Folder>,
    selected: BTreeSet<PathBuf>,
    list: ListState,
    search: Option<Search>,
    editing: Option<String>,
    message: Option<&'static str>,
    result: Option<Result<Vec<PathBuf>, SnapshotError>>,
    theme: Theme,
}

impl Selector<'_> {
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

    fn action(&mut self, key: KeyCode) -> Result<bool, SnapshotError> {
        self.message = None;
        let cursor = self.list.selected().unwrap_or_default();
        let more_row = self.has_more() && cursor == self.entries().len();
        match key {
            KeyCode::Esc if self.search.is_some() => {
                self.search = None;
                self.reset_cursor();
            }
            KeyCode::Esc => return Ok(false),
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
                    self.folders
                        .last_mut()
                        .expect("open folder")
                        .more(&self.runtime, self.snapshot)?;
                }
            }
            KeyCode::Right | KeyCode::Tab => {
                if let Some(entry) = self.entries().get(cursor)
                    && entry.entry_type == PathEntryType::Directory
                {
                    let path = entry.path.clone();
                    self.folders
                        .push(Folder::open(&self.runtime, self.snapshot, path)?);
                    self.search = None;
                    self.reset_cursor();
                }
            }
            KeyCode::Char(' ') => {
                if let Some(entry) = self.entries().get(cursor) {
                    let path = entry.path.clone();
                    if self.selected.remove(&path) {
                        return Ok(true);
                    }
                    if self.selected.iter().any(|parent| path.starts_with(parent)) {
                        self.message = Some("This path is included by a selected directory.");
                    } else {
                        self.selected.retain(|child| !child.starts_with(&path));
                        self.selected.insert(path);
                    }
                }
            }
            KeyCode::Enter if self.selected.is_empty() => {
                self.message = Some("Select at least one path with Space.");
            }
            KeyCode::Enter => {
                self.result = Some(Ok(std::mem::take(&mut self.selected).into_iter().collect()));
                return Ok(false);
            }
            _ => {}
        }
        Ok(true)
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
}

impl Screen for Selector<'_> {
    fn draw(&mut self, frame: &mut Frame<'_>) {
        let [heading, context, filter, body, status, help, secondary] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Min(1),
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Length(1),
        ])
        .areas(frame.area());
        let title = Style::new()
            .fg(self.theme.accent)
            .add_modifier(Modifier::BOLD);
        let muted = Style::new().fg(self.theme.muted);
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
        if rows.is_empty() && self.search.as_ref().is_none_or(|search| !search.working()) {
            let hint = if self.search.is_some() {
                "No matches"
            } else {
                "Empty directory"
            };
            rows.push(ListItem::new(hint).style(muted));
        }
        let list = List::new(rows)
            .highlight_style(self.theme.selection())
            .highlight_symbol("› ");
        frame.render_stateful_widget(list, body, &mut self.list);

        let count = format!("{} selected", self.selected.len());
        let status_text = if let Some(message) = self.message {
            format!("{count}  ·  {message}")
        } else if self.search.as_ref().is_some_and(Search::working) {
            format!("{count}  ·  Reading snapshot paths…")
        } else {
            count
        };
        frame.render_widget(Paragraph::new(status_text).style(title), status);
        frame.render_widget(
            Paragraph::new("↑↓ Move  ·  → Open folder  ·  ← Back  ·  Space Select").style(muted),
            help,
        );
        let keys = if self.editing.is_some() {
            "Enter Search  ·  Esc Cancel search"
        } else if self.search.is_some() {
            "/ Search  ·  Enter Review  ·  Esc Clear search"
        } else {
            "/ Search  ·  Enter Review  ·  Esc Cancel"
        };
        frame.render_widget(Paragraph::new(keys).style(muted), secondary);
    }

    fn handle(&mut self, event: Event) -> bool {
        match event {
            Event::Paste(text) if self.editing.is_some() => {
                self.editing
                    .as_mut()
                    .expect("editing the search")
                    .extend(text.chars().filter(|character| !character.is_control()));
                true
            }
            Event::Key(key) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                if self.editing.is_some() {
                    self.edit_search(key.code);
                    return true;
                }
                match self.action(key.code) {
                    Ok(keep_open) => keep_open,
                    Err(error) => {
                        self.result = Some(Err(error));
                        false
                    }
                }
            }
            _ => true,
        }
    }

    fn poll_interval(&self) -> Duration {
        if self.search.as_ref().is_some_and(Search::working) {
            Duration::ZERO
        } else {
            Duration::from_millis(120)
        }
    }

    fn tick(&mut self) -> bool {
        let Some(search) = self.search.as_mut().filter(|search| search.working()) else {
            return false;
        };
        match search.step(&self.runtime, self.snapshot) {
            Ok(()) => true,
            Err(error) => {
                self.message =
                    Some("Could not read more snapshot paths. Enter to review or Esc to cancel.");
                // Preserve the exact storage error if the user cannot continue the selection.
                self.result = Some(Err(error));
                search.pending.clear();
                true
            }
        }
    }
}
