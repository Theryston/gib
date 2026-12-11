mod form;
mod view;

use std::io::{self, IsTerminal};
use std::sync::mpsc::{self, Receiver, TryRecvError};

use crossterm::event::{Event, KeyCode, MouseEvent};
use gib_core::storage::{StorageRegistration, ValidatedStorage, canonical_storage_name};
use ratatui::Frame;
use ratatui::layout::{Position, Rect};

use crate::command::{CommandError, CommandOutput};
use crate::mode::Mode;
use crate::preferences::Preferences;
use crate::storage_command::registrations;
use crate::storage_preferences;
use crate::terminal::StorageRow;

use super::components::{Confirm, Select, TextField};
use super::pointer::{Gesture, Pointer};
use super::theme::Theme;
use super::{Screen, run};
use form::{Form, FormAction, FormTarget};

const CLI_GUIDE: &str = "Use `gib storage list`, `gib storage add` or `gib storage remove` with `--mode=json` for scripts.";

pub(crate) fn open(mode: Mode) -> Result<CommandOutput, CommandError> {
    if mode == Mode::Json {
        return Err(CommandError::Usage(format!(
            "`gib storage` opens an interactive dashboard. {CLI_GUIDE}"
        )));
    }
    if !mode.can_prompt() || !io::stdout().is_terminal() {
        return Err(CommandError::Usage(format!(
            "`gib storage` requires an interactive terminal. {CLI_GUIDE}"
        )));
    }
    let mut app = App::new(Preferences::discover()?);
    run(&mut app).map_err(CommandError::Terminal)?;
    Ok(CommandOutput::TuiClosed)
}

struct App {
    preferences: Preferences,
    theme: Theme,
    storages: Vec<StorageRegistration>,
    visible: Vec<usize>,
    list: Select,
    page: usize,
    search: TextField,
    searching: bool,
    editor: Option<Form>,
    dialog: Option<Dialog>,
    pending: Option<Pending>,
    notice: Option<Notice>,
    load_failed: bool,
    pointer: Pointer<Target>,
}

enum Dialog {
    Help,
    Details(String),
    Confirm {
        action: Change,
        confirm: Confirm,
    },
    Context {
        at: Position,
        items: &'static [(&'static str, Action)],
        menu: Select,
    },
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Action {
    New,
    Edit,
    Remove,
    Details,
    Filter,
    ApplyFilter,
    ClearFilter,
    MoveUp,
    MoveDown,
    Reload,
    Help,
    Quit,
    Save,
    Back,
    NextField,
    ClearField,
    SelectField,
    Close,
    Confirm(bool),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Target {
    Action(Action),
    Destination(usize),
    Destinations,
    DetailPane,
    Search(Rect),
    Form(FormTarget),
    Menu(usize),
    Popup,
}

const STORAGE_MENU: &[(&str, Action)] = &[
    ("View details", Action::Details),
    ("Edit destination", Action::Edit),
    ("Remove registration", Action::Remove),
];
const LIST_MENU: &[(&str, Action)] = &[
    ("New destination", Action::New),
    ("Filter destinations", Action::Filter),
    ("Reload destinations", Action::Reload),
];
const FIELD_MENU: &[(&str, Action)] = &[
    ("Select all", Action::SelectField),
    ("Clear field", Action::ClearField),
];

enum Change {
    Remove(String),
    Replace,
}

struct Pending {
    previous: Option<String>,
    name: String,
    result: Receiver<Result<ValidatedStorage, String>>,
    step: usize,
}

enum Notice {
    Success(String),
    Error(String),
}

impl App {
    fn new(preferences: Preferences) -> Self {
        let mut app = Self {
            preferences,
            theme: Theme::terminal(),
            storages: Vec::new(),
            visible: Vec::new(),
            list: Select::default(),
            page: 1,
            search: TextField::new("", false),
            searching: false,
            editor: None,
            dialog: None,
            pending: None,
            notice: None,
            load_failed: false,
            pointer: Pointer::new(),
        };
        app.reload(None);
        app
    }

    fn selected(&self) -> Option<&StorageRegistration> {
        self.list
            .selected()
            .and_then(|index| self.visible.get(index))
            .map(|index| &self.storages[*index])
    }

    fn by_name(&self, name: &str) -> Option<&StorageRegistration> {
        self.storages.iter().find(|storage| storage.name() == name)
    }

    fn reload(&mut self, name: Option<String>) -> bool {
        let name = name.or_else(|| self.selected().map(|storage| storage.name().to_owned()));
        match registrations(&self.preferences) {
            Ok(storages) => {
                self.load_failed = false;
                self.storages = storages;
                self.filter(name.as_deref());
                true
            }
            Err(error) => {
                self.load_failed = true;
                self.notice = Some(Notice::Error(error.to_string()));
                false
            }
        }
    }

    fn filter(&mut self, name: Option<&str>) {
        let query = self.search.value().trim().to_lowercase();
        self.visible = self
            .storages
            .iter()
            .enumerate()
            .filter_map(|(index, storage)| {
                let row = StorageRow::from(storage);
                let matches = query.is_empty()
                    || row.name.contains(&query)
                    || row.destination.to_lowercase().contains(&query)
                    || row.backend.label().to_lowercase().contains(&query);
                matches.then_some(index)
            })
            .collect();
        let selected = self
            .visible
            .iter()
            .position(|index| Some(self.storages[*index].name()) == name)
            .or_else(|| (!self.visible.is_empty()).then_some(0));
        self.list.select(selected);
    }

    fn search(&mut self, event: &Event) {
        if let Event::Key(key) = event {
            match key.code {
                KeyCode::Esc => {
                    self.searching = false;
                    self.clear_search();
                    return;
                }
                KeyCode::Enter | KeyCode::Tab => {
                    self.searching = false;
                    return;
                }
                KeyCode::Up | KeyCode::Down => {
                    self.list.move_with(key.code, self.visible.len(), self.page);
                    return;
                }
                _ => {}
            }
        }
        let selected = self.selected().map(|storage| storage.name().to_owned());
        self.search.handle(event);
        self.filter(selected.as_deref());
    }

    fn clear_search(&mut self) {
        let selected = self.selected().map(|storage| storage.name().to_owned());
        self.search = TextField::new("", false);
        self.filter(selected.as_deref());
    }

    fn handle_dialog(&mut self, event: Event) {
        let Event::Key(key) = event else {
            return;
        };
        match &mut self.dialog {
            Some(Dialog::Confirm { confirm, .. }) => {
                if let Some(confirmed) = confirm.handle(key.code) {
                    self.confirm(confirmed);
                }
            }
            Some(Dialog::Context { menu, items, .. }) => match key.code {
                KeyCode::Esc => self.dialog = None,
                KeyCode::Enter => {
                    if let Some(index) = menu.selected()
                        && let Some((_, action)) = items.get(index)
                    {
                        let action = *action;
                        self.dialog = None;
                        self.act(action);
                    }
                }
                code => menu.move_with(code, items.len(), items.len()),
            },
            Some(Dialog::Help | Dialog::Details(_))
                if matches!(
                    key.code,
                    KeyCode::Esc | KeyCode::Enter | KeyCode::Char('q' | '?')
                ) =>
            {
                self.dialog = None;
            }
            _ => {}
        }
    }

    fn confirm(&mut self, confirmed: bool) {
        if let Some(Dialog::Confirm { action, .. }) = self.dialog.take()
            && confirmed
        {
            match action {
                Change::Remove(name) => self.remove(&name),
                Change::Replace => self.start_save(true),
            }
        }
    }

    fn act(&mut self, action: Action) -> bool {
        match action {
            Action::Quit => return false,
            Action::New => {
                self.searching = false;
                self.editor = Some(Form::new());
                self.notice = None;
            }
            Action::Edit => {
                if let Some(storage) = self.selected() {
                    self.editor = Some(Form::edit(storage));
                    self.searching = false;
                    self.notice = None;
                }
            }
            Action::Remove => {
                if let Some(storage) = self.selected() {
                    self.dialog = Some(Dialog::Confirm {
                        action: Change::Remove(storage.name().to_owned()),
                        confirm: Confirm::default(),
                    });
                }
            }
            Action::Details => {
                if let Some(storage) = self.selected() {
                    self.dialog = Some(Dialog::Details(storage.name().to_owned()));
                }
            }
            Action::Filter => self.searching = true,
            Action::ApplyFilter => self.searching = false,
            Action::ClearFilter => {
                self.searching = false;
                self.clear_search();
            }
            Action::MoveUp => self
                .list
                .move_with(KeyCode::Up, self.visible.len(), self.page),
            Action::MoveDown => self
                .list
                .move_with(KeyCode::Down, self.visible.len(), self.page),
            Action::Reload => {
                if self.reload(None) {
                    self.notice = Some(Notice::Success("Storage list refreshed.".into()));
                }
            }
            Action::Help => self.dialog = Some(Dialog::Help),
            Action::Save => self.start_save(false),
            Action::Back => {
                if let Some(form) = &mut self.editor
                    && !form.close_selector()
                {
                    self.editor = None;
                    self.notice = None;
                }
            }
            Action::NextField => {
                if let Some(form) = &mut self.editor {
                    form.next_field();
                }
            }
            Action::ClearField => {
                if let Some(form) = &mut self.editor {
                    form.clear_field();
                } else if self.searching {
                    self.clear_search();
                }
            }
            Action::SelectField => {
                if let Some(form) = &mut self.editor {
                    form.select_field();
                } else if self.searching {
                    self.search.select_all();
                }
            }
            Action::Close => self.dialog = None,
            Action::Confirm(confirmed) => self.confirm(confirmed),
        }
        true
    }

    fn mouse(&mut self, event: MouseEvent) -> bool {
        match self.pointer.handle(event) {
            Some(Gesture::Click {
                target: Some(Target::Action(action)),
                ..
            }) => {
                if self.pending.is_some() && action != Action::Quit {
                    return true;
                }
                if !matches!(action, Action::Confirm(_)) {
                    self.dialog = None;
                }
                self.act(action)
            }
            Some(Gesture::Click {
                target: Some(Target::Destination(index)),
                double,
                ..
            }) => {
                self.searching = false;
                self.list.select(Some(index));
                if double {
                    self.act(Action::Details);
                }
                true
            }
            Some(Gesture::Click {
                target: Some(Target::DetailPane),
                ..
            }) => self.act(Action::Details),
            Some(Gesture::Click {
                target: Some(Target::Search(area)),
                at,
                ..
            }) => {
                self.search.place_cursor(area, at, self.searching);
                self.searching = true;
                true
            }
            Some(Gesture::Click {
                target: Some(Target::Form(target)),
                at,
                ..
            }) => {
                if let Some(form) = &mut self.editor {
                    form.click(target, at);
                }
                true
            }
            Some(Gesture::Click {
                target: Some(Target::Menu(index)),
                ..
            }) => {
                if let Some(Dialog::Context { items, .. }) = self.dialog.take()
                    && let Some((_, action)) = items.get(index)
                {
                    return self.act(*action);
                }
                true
            }
            Some(Gesture::Click { target: None, .. }) => {
                if self.dialog.take().is_none()
                    && let Some(form) = &mut self.editor
                {
                    form.close_selector();
                }
                true
            }
            Some(Gesture::Context { target, at }) => {
                self.open_context(target, at);
                true
            }
            Some(Gesture::Scroll { target, down }) => {
                self.scroll(target, down);
                true
            }
            Some(Gesture::Drag {
                target: Target::Form(FormTarget::Input { row, area }),
                from,
                to,
                began,
            }) => {
                if let Some(form) = &mut self.editor {
                    form.drag(row, area, from, to, began);
                }
                true
            }
            Some(Gesture::Drag {
                target: Target::Search(area),
                from,
                to,
                began,
            }) => {
                self.search.drag(area, from, to, began, self.searching);
                self.searching = true;
                true
            }
            _ => true,
        }
    }

    fn open_context(&mut self, target: Option<Target>, at: Position) {
        if self.dialog.is_some() {
            if target.is_none() {
                self.dialog = None;
            }
            return;
        }
        let items = match target {
            Some(Target::Destination(index)) => {
                self.searching = false;
                self.list.select(Some(index));
                STORAGE_MENU
            }
            Some(Target::DetailPane) => STORAGE_MENU,
            Some(Target::Destinations) => LIST_MENU,
            Some(Target::Form(target @ FormTarget::Input { .. })) => {
                if let Some(form) = &mut self.editor {
                    form.click(target, at);
                }
                FIELD_MENU
            }
            Some(Target::Search(area)) => {
                self.search.place_cursor(area, at, self.searching);
                self.searching = true;
                FIELD_MENU
            }
            Some(Target::Form(target @ FormTarget::Type)) => {
                if let Some(form) = &mut self.editor {
                    form.click(target, at);
                }
                return;
            }
            _ => return,
        };
        let mut menu = Select::default();
        menu.select(Some(0));
        self.dialog = Some(Dialog::Context { at, items, menu });
    }

    fn scroll(&mut self, target: Target, down: bool) {
        if let Some(Dialog::Context { menu, items, .. }) = &mut self.dialog {
            menu.move_with(
                if down { KeyCode::Down } else { KeyCode::Up },
                items.len(),
                1,
            );
            return;
        }
        if let Some(form) = &mut self.editor {
            if matches!(target, Target::Form(_) | Target::Popup) {
                form.scroll(down);
            }
        } else if self.dialog.is_none()
            && matches!(
                target,
                Target::Destination(_) | Target::Destinations | Target::DetailPane
            )
        {
            self.list.move_with(
                if down {
                    KeyCode::PageDown
                } else {
                    KeyCode::PageUp
                },
                self.visible.len(),
                3,
            );
        }
    }

    fn start_save(&mut self, replace: bool) {
        let Some(form) = self.editor.as_mut() else {
            return;
        };
        let name = match canonical_storage_name(form.name()) {
            Ok(name) => name,
            Err(error) => {
                form.focus_name();
                self.notice = Some(Notice::Error(error.to_string()));
                return;
            }
        };
        let previous = form.previous.clone();
        if self.by_name(&name).is_some() && previous.as_deref() != Some(&name) && !replace {
            if previous.is_some() {
                self.editor.as_mut().expect("editing form").focus_name();
                self.notice = Some(Notice::Error(format!(
                    "Storage '{name}' is already registered. Choose another name."
                )));
            } else {
                self.dialog = Some(Dialog::Confirm {
                    action: Change::Replace,
                    confirm: Confirm::default(),
                });
            }
            return;
        }
        let connection = match self.editor.as_ref().expect("editing form").prepare() {
            Ok(connection) => connection,
            Err(error) => {
                self.notice = Some(Notice::Error(error.to_string()));
                return;
            }
        };
        let (send, result) = mpsc::channel();
        let job = std::thread::Builder::new()
            .name("gib-storage-check".into())
            .spawn(move || {
                let _ = send.send(connection.check().map_err(|error| error.to_string()));
            });
        if let Err(error) = job {
            self.notice = Some(Notice::Error(format!(
                "Could not check the destination: {error}"
            )));
            return;
        }
        self.notice = None;
        self.pending = Some(Pending {
            previous: if replace {
                Some(name.clone())
            } else {
                previous
            },
            name,
            result,
            step: 0,
        });
    }

    fn finish_save(&mut self, pending: Pending, result: Result<ValidatedStorage, String>) {
        let candidate = match result {
            Ok(candidate) => candidate,
            Err(error) => {
                self.notice = Some(Notice::Error(error));
                return;
            }
        };
        let result: Result<_, CommandError> = self.preferences.edit_document(true, |document| {
            Ok(storage_preferences::save(
                document,
                pending.previous.as_deref(),
                &pending.name,
                candidate,
            )?)
        });
        match result {
            Ok(storage) => {
                self.editor = None;
                self.searching = false;
                self.search = TextField::new("", false);
                if self.reload(Some(storage.name().to_owned())) {
                    self.notice = Some(Notice::Success(format!("Saved '{}'.", storage.name())));
                }
            }
            Err(error) => {
                self.reload(None);
                self.notice = Some(Notice::Error(error.to_string()));
            }
        }
    }

    fn remove(&mut self, name: &str) {
        let result: Result<_, CommandError> = self.preferences.edit_document(false, |document| {
            storage_preferences::remove(document, name)?;
            Ok(())
        });
        match result {
            Ok(()) => {
                if self.reload(None) {
                    self.notice = Some(Notice::Success(format!(
                        "Removed '{name}'. Repository data was preserved."
                    )));
                }
            }
            Err(error) => self.notice = Some(Notice::Error(error.to_string())),
        }
    }
}

impl Screen for App {
    fn draw(&mut self, frame: &mut Frame<'_>) {
        view::draw(self, frame);
    }

    fn handle(&mut self, event: Event) -> bool {
        if let Event::Mouse(event) = event {
            return self.mouse(event);
        }
        if self.pending.is_some() {
            return true;
        }
        if self.dialog.is_some() {
            self.handle_dialog(event);
            return true;
        }
        if let Some(editor) = &mut self.editor {
            match editor.handle(&event) {
                FormAction::KeepEditing => {}
                FormAction::Cancel => {
                    self.editor = None;
                    self.notice = None;
                }
                FormAction::Save => self.start_save(false),
            }
            return true;
        }
        if self.searching {
            self.search(&event);
            return true;
        }
        let Event::Key(key) = event else {
            return true;
        };
        let action = match key.code {
            KeyCode::Char('q' | 'Q') => Action::Quit,
            KeyCode::Esc if self.search.value().is_empty() => Action::Quit,
            KeyCode::Esc => Action::ClearFilter,
            KeyCode::Char('n' | 'N') => Action::New,
            KeyCode::Char('e' | 'E') => Action::Edit,
            KeyCode::Delete => Action::Remove,
            KeyCode::Enter => Action::Details,
            KeyCode::Char('/') => Action::Filter,
            KeyCode::Char('?') | KeyCode::F(1) => Action::Help,
            KeyCode::Char('r' | 'R') => Action::Reload,
            code => {
                self.list.move_with(code, self.visible.len(), self.page);
                return true;
            }
        };
        self.act(action)
    }

    fn tick(&mut self) -> bool {
        let Some(pending) = &mut self.pending else {
            return false;
        };
        let result = match pending.result.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Disconnected) => {
                Err("The destination check ended before it returned a result.".into())
            }
            Err(TryRecvError::Empty) => {
                pending.step = pending.step.wrapping_add(1);
                return true;
            }
        };
        let pending = self.pending.take().expect("active destination check");
        self.finish_save(pending, result);
        true
    }
}
