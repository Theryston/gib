use crossterm::event::{Event, KeyCode, KeyModifiers};
use gib_core::storage::{
    S3Settings, StorageRegistration, StorageSettings, ValidatedStorage, WebDavSettings,
};
use ratatui::Frame;
use ratatui::layout::{Position, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::ListItem;

use crate::command::CommandError;
use crate::storage_command::{local_directory, validate};
use crate::terminal::Backend;

use super::super::components::{Select, TextField, button, overlay, panel, toolbar};
use super::super::pointer::Pointer;
use super::super::theme::Theme;
use super::{Action, Target};

#[derive(Clone, Copy)]
#[repr(usize)]
enum Field {
    Name,
    Path,
    Region,
    Bucket,
    AccessKey,
    SecretKey,
    Endpoint,
    Url,
    Username,
    Password,
}

impl Field {
    const ALL: [Self; 10] = [
        Self::Name,
        Self::Path,
        Self::Region,
        Self::Bucket,
        Self::AccessKey,
        Self::SecretKey,
        Self::Endpoint,
        Self::Url,
        Self::Username,
        Self::Password,
    ];

    fn label(self) -> &'static str {
        match self {
            Self::Name => "Name",
            Self::Path => "Directory",
            Self::Region => "Region",
            Self::Bucket => "Bucket",
            Self::AccessKey => "Access key",
            Self::SecretKey => "Secret key",
            Self::Endpoint => "Endpoint (optional)",
            Self::Url => "Collection URL",
            Self::Username => "Username",
            Self::Password => "Password",
        }
    }

    fn placeholder(self) -> &'static str {
        match self {
            Self::Name => "e.g. archive",
            Self::Path => "~/backups",
            Self::Region => "e.g. sa-east-1",
            Self::Bucket => "e.g. photo-backups",
            Self::Endpoint => "AWS default",
            Self::Url => "https://dav.example.org/backups/",
            Self::AccessKey | Self::SecretKey | Self::Username | Self::Password => "",
        }
    }

    fn input(self, value: impl Into<String>) -> TextField {
        TextField::new(
            value,
            matches!(self, Self::AccessKey | Self::SecretKey | Self::Password),
        )
    }
}

pub(super) enum FormAction {
    KeepEditing,
    Cancel,
    Save,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum FormTarget {
    Panel,
    Type,
    Input { row: usize, area: Rect },
    Pick(usize),
    PickerMove(bool),
    PickerSelect,
}

pub(super) struct Form {
    fields: [TextField; Field::ALL.len()],
    backend: Backend,
    focus: usize,
    selector: Option<Select>,
    offset: usize,
    max_offset: usize,
    follow_focus: bool,
    pub previous: Option<String>,
}

impl Form {
    pub fn new() -> Self {
        Self {
            fields: Field::ALL.map(|field| field.input("")),
            backend: Backend::Local,
            focus: 0,
            selector: None,
            offset: 0,
            max_offset: 0,
            follow_focus: true,
            previous: None,
        }
    }

    pub fn edit(storage: &StorageRegistration) -> Self {
        let mut form = Self::new();
        form.previous = Some(storage.name().to_owned());
        form.set(Field::Name, storage.name());
        match storage.settings() {
            StorageSettings::Local { path } => form.set(Field::Path, path),
            StorageSettings::S3(settings) => {
                form.backend = Backend::S3;
                let (access, secret) = settings.credentials();
                form.set(Field::Region, settings.region());
                form.set(Field::Bucket, settings.bucket());
                form.set(Field::AccessKey, access);
                form.set(Field::SecretKey, secret);
                form.set(Field::Endpoint, settings.endpoint().unwrap_or_default());
            }
            StorageSettings::WebDav(settings) => {
                form.backend = Backend::WebDav;
                let (user, password) = settings.credentials();
                form.set(Field::Url, settings.url());
                form.set(Field::Username, user);
                form.set(Field::Password, password);
            }
        }
        form
    }

    pub fn name(&self) -> &str {
        self.fields[Field::Name as usize].value()
    }

    pub fn focus_name(&mut self) {
        self.focus_row(0);
    }

    fn focus_row(&mut self, row: usize) {
        self.focus = row;
        self.follow_focus = true;
    }

    pub fn next_field(&mut self) {
        self.focus_row((self.focus + 1) % (self.save_row() + 1));
    }

    pub fn clear_field(&mut self) {
        if let Some(field) = self.field_at(self.focus) {
            self.fields[field as usize].clear();
        }
    }

    pub fn select_field(&mut self) {
        if let Some(field) = self.field_at(self.focus) {
            self.fields[field as usize].select_all();
        }
    }

    pub fn drag(&mut self, row: usize, area: Rect, from: Position, to: Position, began: bool) {
        if area.contains(from)
            && let Some(field) = self.field_at(row)
        {
            self.fields[field as usize].drag(area, from, to, began, row == self.focus);
            self.focus_row(row);
        }
    }

    pub fn close_selector(&mut self) -> bool {
        self.selector.take().is_some()
    }

    fn open_selector(&mut self) {
        self.focus_row(1);
        let mut selector = Select::default();
        selector.select(
            Backend::ALL
                .iter()
                .position(|backend| *backend == self.backend),
        );
        self.selector = Some(selector);
    }

    fn pick_backend(&mut self, selected: usize) {
        if let Some(backend) = Backend::ALL.get(selected) {
            self.backend = *backend;
            self.focus_row(2);
            self.selector = None;
        }
    }

    fn choose_highlighted(&mut self) {
        if let Some(selected) = self.selector.as_ref().and_then(Select::selected) {
            self.pick_backend(selected);
        }
    }

    pub fn click(&mut self, target: FormTarget, at: Position) {
        match target {
            FormTarget::Type => self.open_selector(),
            FormTarget::Input { row, area } => {
                if let Some(field) = self.field_at(row) {
                    if area.contains(at) {
                        self.fields[field as usize].place_cursor(area, at, row == self.focus);
                    }
                    self.focus_row(row);
                }
            }
            FormTarget::Pick(index) => self.pick_backend(index),
            FormTarget::PickerMove(down) => self.scroll(down),
            FormTarget::PickerSelect => self.choose_highlighted(),
            FormTarget::Panel => {}
        }
    }

    pub fn scroll(&mut self, down: bool) {
        if let Some(selector) = &mut self.selector {
            selector.move_with(
                if down { KeyCode::Down } else { KeyCode::Up },
                Backend::ALL.len(),
                1,
            );
        } else {
            self.follow_focus = false;
            self.offset = if down {
                (self.offset + 2).min(self.max_offset)
            } else {
                self.offset.saturating_sub(2)
            };
        }
    }

    fn set(&mut self, field: Field, value: &str) {
        self.fields[field as usize] = field.input(value);
    }

    fn connection_fields(&self) -> &'static [Field] {
        match self.backend {
            Backend::Local => &[Field::Path],
            Backend::S3 => &[
                Field::Region,
                Field::Bucket,
                Field::AccessKey,
                Field::SecretKey,
                Field::Endpoint,
            ],
            Backend::WebDav => &[Field::Url, Field::Username, Field::Password],
        }
    }

    fn field_at(&self, row: usize) -> Option<Field> {
        match row {
            0 => Some(Field::Name),
            1 => None,
            row => self.connection_fields().get(row - 2).copied(),
        }
    }

    fn save_row(&self) -> usize {
        self.connection_fields().len() + 2
    }

    pub fn handle(&mut self, event: &Event) -> FormAction {
        if let Some(selector) = &mut self.selector {
            if let Event::Key(key) = event {
                match key.code {
                    KeyCode::Esc => self.selector = None,
                    KeyCode::Enter => self.choose_highlighted(),
                    code => selector.move_with(code, Backend::ALL.len(), Backend::ALL.len()),
                }
            }
            return FormAction::KeepEditing;
        }

        let last = self.save_row();
        if let Event::Key(key) = event {
            match key.code {
                KeyCode::Esc => return FormAction::Cancel,
                KeyCode::Char('s') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    return FormAction::Save;
                }
                KeyCode::BackTab | KeyCode::Up => {
                    self.focus_row(if self.focus == 0 {
                        last
                    } else {
                        self.focus - 1
                    });
                }
                KeyCode::Tab | KeyCode::Down => self.next_field(),
                KeyCode::Enter | KeyCode::Char(' ') if self.focus == 1 => self.open_selector(),
                KeyCode::Enter if self.focus == last => return FormAction::Save,
                KeyCode::Enter => self.next_field(),
                _ => self.handle_field(event),
            }
        } else {
            self.handle_field(event);
        }
        FormAction::KeepEditing
    }

    fn handle_field(&mut self, event: &Event) {
        if let Some(field) = self.field_at(self.focus) {
            self.follow_focus = true;
            self.fields[field as usize].handle(event);
        }
    }

    pub fn prepare(&self) -> Result<Connection, CommandError> {
        let value = |field: Field| self.fields[field as usize].value();
        Ok(match self.backend {
            Backend::Local => Connection::Local(value(Field::Path).to_owned()),
            Backend::S3 => Connection::S3(S3Settings::new(
                value(Field::Region),
                value(Field::Bucket),
                value(Field::AccessKey),
                value(Field::SecretKey),
                Some(value(Field::Endpoint)).filter(|endpoint| !endpoint.is_empty()),
            )?),
            Backend::WebDav => Connection::WebDav(WebDavSettings::new(
                value(Field::Url),
                value(Field::Username),
                value(Field::Password),
            )?),
        })
    }

    pub fn render(
        &mut self,
        frame: &mut Frame<'_>,
        area: Rect,
        theme: Theme,
        pending: bool,
        pointer: &mut Pointer<Target>,
    ) {
        let last = self.save_row();
        let top = |row| row * 2 + usize::from(row == last);
        let bottom = |row| top(row) + if row == last { 1 } else { 2 };
        let width = area.width.min(86);
        // Include the borders and one blank row below Save when there is room.
        let height = area.height.min((bottom(last) + 3) as u16);
        let area = Rect::new(area.x + (area.width - width) / 2, area.y, width, height);
        let title = if self.previous.is_some() {
            " Edit destination "
        } else {
            " New destination "
        };
        let block = panel(title, theme, true);
        let inner = block.inner(area);
        frame.render_widget(block, area);
        if !pending {
            pointer.add(area, Target::Form(FormTarget::Panel));
        }
        let height = usize::from(inner.height);
        if height == 0 {
            return;
        }
        self.max_offset = (0..=last)
            .find(|row| bottom(last) - top(*row) <= height)
            .unwrap_or(last);
        self.offset = self.offset.min(self.max_offset);
        if self.follow_focus {
            self.offset = self.offset.min(self.focus);
            while self.offset < self.focus && bottom(self.focus) - top(self.offset) > height {
                self.offset += 1;
            }
        }
        for row in self.offset..=last {
            if bottom(row) - top(self.offset) > height {
                break;
            }
            let y = inner.y + (top(row) - top(self.offset)) as u16;
            let area = Rect::new(inner.x, y, inner.width, 1);
            let focus = !pending && self.selector.is_none() && row == self.focus;
            if row == last {
                let button_area = Rect::new(
                    inner.x.saturating_add(2),
                    y,
                    inner.width.saturating_sub(2).min(20),
                    1,
                );
                let label = Line::styled(
                    "  Save destination  ",
                    Style::new().add_modifier(Modifier::BOLD),
                );
                if pending {
                    frame.render_widget(label, button_area);
                } else {
                    button(
                        frame,
                        button_area,
                        label,
                        theme,
                        true,
                        pointer,
                        Target::Action(Action::Save),
                    );
                }
                continue;
            }
            let field = self.field_at(row);
            let label = field.map_or("Storage type", Field::label);
            let marker = if focus { "› " } else { "  " };
            let label = Line::from(vec![Span::raw(marker), Span::raw(label)])
                .style(Style::new().fg(if focus { theme.accent } else { theme.muted }));
            frame.render_widget(label, area);
            let input = Rect::new(
                inner.x.saturating_add(2),
                y + 1,
                inner.width.saturating_sub(2),
                1,
            );
            let target = match field {
                Some(field) => {
                    self.fields[field as usize].render(
                        frame,
                        input,
                        theme,
                        focus,
                        field.placeholder(),
                    );
                    FormTarget::Input { row, area: input }
                }
                None => {
                    let style = if focus {
                        theme.selection()
                    } else {
                        Style::new().fg(theme.text)
                    };
                    let label = Span::styled(format!("{}  ▾", self.backend), style);
                    let line = if focus {
                        Line::from(vec![
                            label,
                            Span::styled("   ↵ Choose", Style::new().fg(theme.muted)),
                        ])
                    } else {
                        Line::from(label)
                    };
                    frame.render_widget(line, input);
                    FormTarget::Type
                }
            };
            if !pending {
                pointer.add(
                    Rect::new(area.x, area.y, area.width, 2),
                    Target::Form(target),
                );
            }
        }
        if let Some(selector) = &mut self.selector {
            let popup = overlay(frame, theme, "Storage type", 52, 9);
            pointer.clear_targets();
            pointer.add(popup.area, Target::Popup);
            let popup = popup.inner;
            let list = Rect::new(
                popup.x,
                popup.y,
                popup.width,
                popup.height.saturating_sub(2),
            );
            let items = Backend::ALL
                .map(|backend| ListItem::new(backend.label()))
                .to_vec();
            selector.render(frame, list, items, theme);
            selector.target_rows(frame, list, Backend::ALL.len(), theme, pointer, |index| {
                Target::Form(FormTarget::Pick(index))
            });
            let footer = Rect::new(
                popup.x,
                list.bottom(),
                popup.width,
                popup.height.saturating_sub(list.height),
            );
            toolbar(
                frame,
                footer,
                theme,
                &[
                    ("↑", "Up", Target::Form(FormTarget::PickerMove(false))),
                    ("↓", "Down", Target::Form(FormTarget::PickerMove(true))),
                    ("↵", "Select", Target::Form(FormTarget::PickerSelect)),
                    ("Esc", "Back", Target::Action(Action::Back)),
                ],
                pointer,
            );
        }
    }
}

pub(super) enum Connection {
    Local(String),
    S3(S3Settings),
    WebDav(WebDavSettings),
}

impl Connection {
    pub fn check(self) -> Result<ValidatedStorage, CommandError> {
        match self {
            Self::Local(path) => local_directory(&path),
            Self::S3(settings) => validate(ValidatedStorage::s3(settings)),
            Self::WebDav(settings) => validate(ValidatedStorage::prepare_webdav(settings)),
        }
    }
}
