mod recovery;
mod running;

use std::path::PathBuf;
use std::sync::Arc;

use crossterm::event::{Event, KeyCode, KeyModifiers};
use gib_core::{
    BackupOperationId, BackupOutcome, BackupSelection, BackupTuningOverrides,
    ContinueBackupRequest, RepositoryAccess, Storage, backup_with_progress,
    continue_backup_with_progress,
};
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Position, Rect};
use ratatui::style::Style;
use ratatui::widgets::{Paragraph, Wrap};

use super::super::components::{
    Confirm, Shortcut, TextField, message, panel, shortcut_rows, toolbar,
};
use super::super::pointer::{Gesture, Pointer};
use super::super::theme::Theme;
use super::password::PasswordPrompt;
use crate::preferences::Preferences;
use crate::snapshot_command::backup_request;
use crate::storage_command;
use crate::terminal::{display_path, visible_text};
use recovery::{Action, Outcome};
use running::{Failure, Running};

pub(crate) struct Defaults {
    cwd: PathBuf,
    selection: Arc<BackupSelection>,
    password_file: bool,
}

impl Defaults {
    pub(crate) fn new(cwd: PathBuf, selection: BackupSelection, password_file: bool) -> Self {
        Self {
            cwd,
            selection: Arc::new(selection),
            password_file,
        }
    }
}

pub(super) enum Update {
    Unchanged,
    Redraw,
    Committed(BackupOutcome),
}

enum Step {
    Edit(Form),
    Password(Form, Input, PasswordPrompt),
    Review(Review),
    Running(Running),
    Outcome(Outcome),
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum Target {
    Source,
    Comment,
    Protection,
    Review,
    SetPassword,
    Edit,
    Run,
    Cancel,
    Continue,
    Back,
}

pub(super) struct DashboardBackup {
    defaults: Defaults,
    step: Option<Step>,
    pointer: Pointer<Target>,
}

impl DashboardBackup {
    pub(super) fn new(defaults: Defaults) -> Self {
        Self {
            defaults,
            step: None,
            pointer: Pointer::new(),
        }
    }

    pub(super) fn open_editor(&mut self, protection: Protection) {
        self.step = Some(Step::Edit(Form::new(&self.defaults.selection, protection)));
    }

    pub(super) fn is_open(&self) -> bool {
        self.step.is_some()
    }

    pub(super) fn is_running(&self) -> bool {
        matches!(self.step, Some(Step::Running(_)))
    }

    pub(super) fn interrupt(&mut self) -> bool {
        if let Some(Step::Running(running)) = &mut self.step {
            running.cancel();
            true
        } else {
            false
        }
    }

    pub(super) fn handle(
        &mut self,
        event: Event,
        storage: &Storage,
        access: &mut RepositoryAccess,
    ) {
        let click = match event {
            Event::Mouse(mouse) => match self.pointer.handle(mouse) {
                Some(Gesture::Click {
                    target: Some(target),
                    at,
                    ..
                }) => Some((target, at)),
                _ => None,
            },
            _ => None,
        };
        let target = click.map(|(target, _)| target);
        let code = match event {
            Event::Key(key) => Some(key.code),
            _ => None,
        };
        self.step = match self.step.take() {
            Some(Step::Edit(mut form)) => match (target, code) {
                (Some(Target::Back), _) | (_, Some(KeyCode::Esc)) => None,
                (Some(Target::Review), _) | (_, Some(KeyCode::Enter)) => {
                    match form.read(&self.defaults) {
                        Some(input)
                            if form.protection == Protection::CreateEncrypted
                                && form.password.is_none()
                                && !self.defaults.password_file =>
                        {
                            Some(Step::Password(form, input, PasswordPrompt::new_password()))
                        }
                        Some(input) => Some(Step::review(form, input)),
                        None => Some(Step::Edit(form)),
                    }
                }
                _ => {
                    form.edit(&event, click);
                    Some(Step::Edit(form))
                }
            },
            Some(Step::Password(mut form, input, mut prompt)) => match (target, code) {
                (Some(Target::Back), _) | (_, Some(KeyCode::Esc)) => Some(Step::Edit(form)),
                (Some(Target::SetPassword), _) | (_, Some(KeyCode::Enter)) => {
                    if let Some(password) = prompt.submit() {
                        form.password = Some(password);
                        Some(Step::review(form, input))
                    } else {
                        Some(Step::Password(form, input, prompt))
                    }
                }
                _ => {
                    prompt.edit(event);
                    Some(Step::Password(form, input, prompt))
                }
            },
            Some(Step::Review(mut review)) => {
                let decision = match target {
                    Some(Target::Edit) => Some(false),
                    Some(Target::Run) => Some(true),
                    _ => code.and_then(|key| review.confirm.handle(key)),
                };
                match decision {
                    Some(true) if review.reviewed => {
                        let access = match review.form.protection {
                            Protection::CreateClear => RepositoryAccess::default(),
                            Protection::CreateEncrypted => {
                                if let Some(password) = review.form.password {
                                    *access = password;
                                }
                                access.clone().encrypt_on_creation()
                            }
                            Protection::Clear | Protection::Encrypted => access.clone(),
                        };
                        Some(self.start(review.input, storage.clone(), access))
                    }
                    Some(false) => Some(Step::Edit(review.form)),
                    _ => {
                        if let Some(code) = code {
                            review.scroll_with(code);
                        }
                        Some(Step::Review(review))
                    }
                }
            }
            Some(Step::Running(mut running)) => {
                if target == Some(Target::Cancel)
                    || matches!(code, Some(KeyCode::Char('c' | 'C') | KeyCode::Esc))
                {
                    running.cancel();
                }
                Some(Step::Running(running))
            }
            Some(Step::Outcome(outcome)) => match (outcome.action.as_ref(), target, code) {
                (Some(action), Some(Target::Continue), _)
                | (Some(action), _, Some(KeyCode::Enter)) => {
                    let (operation, access) = action.request();
                    Some(self.continue_backup(operation, storage.clone(), access))
                }
                (_, Some(Target::Back), _) | (_, _, Some(KeyCode::Esc | KeyCode::Enter)) => None,
                _ => Some(Step::Outcome(outcome)),
            },
            None => None,
        };
    }

    fn start(&self, input: Input, storage: Storage, access: RepositoryAccess) -> Step {
        let selection = Arc::clone(&self.defaults.selection);
        Running::start(
            storage,
            access,
            None,
            move |runtime, storage, access, cancellation, report| {
                let preferences = Preferences::discover().map_err(Failure::setup)?;
                let registrations =
                    storage_command::registrations(&preferences).map_err(Failure::setup)?;
                let mut request = backup_request(
                    storage,
                    input.source,
                    &selection,
                    &preferences,
                    &registrations,
                )
                .map_err(Failure::setup)?
                .with_access(access)
                .with_cancellation(cancellation);
                if let Some(comment) = input.comment {
                    request = request.with_message(comment);
                }
                runtime
                    .block_on(backup_with_progress(request, report))
                    .map_err(Failure::from)
            },
        )
        .into()
    }

    fn continue_backup(
        &self,
        operation: BackupOperationId,
        storage: Storage,
        access: RepositoryAccess,
    ) -> Step {
        let tuning = self.defaults.selection.tuning;
        Running::start(
            storage,
            access,
            Some(operation),
            move |runtime, storage, access, cancellation, report| {
                let request = ContinueBackupRequest::new(storage, operation.to_string())
                    .with_access(access)
                    .with_tuning(BackupTuningOverrides {
                        concurrency: Some(tuning.concurrency),
                        memory_budget: Some(tuning.memory_budget),
                        ..BackupTuningOverrides::default()
                    })
                    .with_cancellation(cancellation);
                runtime
                    .block_on(continue_backup_with_progress(request, report))
                    .map_err(Failure::from)
            },
        )
        .into()
    }

    pub(super) fn tick(&mut self) -> Update {
        let Some(Step::Running(running)) = &mut self.step else {
            return Update::Unchanged;
        };
        match running.poll() {
            Some(Ok(outcome)) => {
                self.step = None;
                Update::Committed(outcome)
            }
            Some(Err(failure)) => {
                self.step = Some(Step::Outcome(failure));
                Update::Redraw
            }
            None => {
                if running.read_progress() {
                    Update::Redraw
                } else {
                    Update::Unchanged
                }
            }
        }
    }

    pub(super) fn draw(
        &mut self,
        frame: &mut Frame<'_>,
        theme: Theme,
        storage: &str,
        key: &str,
    ) -> bool {
        let Some(step) = &mut self.step else {
            return false;
        };
        self.pointer.clear_targets();
        let (title, actions): (&str, &[Shortcut<Target>]) = match step {
            Step::Edit(_) => (
                "New backup",
                &[
                    ("Enter", "Review", Target::Review),
                    ("Esc", "Back", Target::Back),
                ],
            ),
            Step::Password(_, _, prompt) => (
                prompt.label(),
                &[
                    ("Enter", "Continue", Target::SetPassword),
                    ("Esc", "Edit", Target::Back),
                ],
            ),
            Step::Review(review) if review.confirm.accepts() => (
                "Review backup",
                &[
                    ("Enter / Y", "Run backup", Target::Run),
                    ("Esc", "Edit", Target::Edit),
                ],
            ),
            Step::Review(_) => (
                "Review backup",
                &[
                    ("Y", "Run backup", Target::Run),
                    ("Enter / Esc", "Edit", Target::Edit),
                ],
            ),
            Step::Running(running) if running.cancel_requested() => ("Backup in progress", &[]),
            Step::Running(_) => (
                "Backup in progress",
                &[("C / Ctrl+C", "Cancel backup", Target::Cancel)],
            ),
            Step::Outcome(outcome) => (
                outcome.title,
                match &outcome.action {
                    Some(Action::Continue(..)) => &[
                        ("Enter", "Continue backup", Target::Continue),
                        ("Esc", "Back", Target::Back),
                    ],
                    Some(Action::Check(..)) => &[
                        ("Enter", "Check and continue", Target::Continue),
                        ("Esc", "Back", Target::Back),
                    ],
                    None => &[("Enter / Esc", "Back", Target::Back)],
                },
            ),
        };
        let area = frame.area();
        let [panel_area, controls] = Layout::vertical([
            Constraint::Min(0),
            Constraint::Length(shortcut_rows(area.width, actions)),
        ])
        .areas(area);
        let border = panel(format!(" {title} "), theme, true);
        let body = border.inner(panel_area);
        frame.render_widget(border, panel_area);
        match step {
            Step::Edit(form) => form.draw(frame, body, theme, &mut self.pointer),
            Step::Password(_, _, prompt) => prompt.draw(frame, body, theme),
            Step::Review(review) => review.draw(frame, body, theme, storage, key),
            Step::Running(running) => running.draw(frame, body),
            Step::Outcome(outcome) => {
                let lines = outcome
                    .lines
                    .iter()
                    .map(|line| visible_text(line).into())
                    .collect::<Vec<_>>();
                frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), body);
            }
        }
        let actions = if matches!(step, Step::Review(review) if !review.reviewed) {
            &[("Esc", "Edit", Target::Edit)]
        } else {
            actions
        };
        toolbar(frame, controls, theme, actions, &mut self.pointer);
        true
    }
}

impl From<std::io::Result<Running>> for Step {
    fn from(result: std::io::Result<Running>) -> Self {
        match result {
            Ok(running) => Self::Running(running),
            Err(error) => Self::Outcome(Outcome::failed(error)),
        }
    }
}

impl Step {
    fn review(form: Form, input: Input) -> Self {
        Self::Review(Review {
            form,
            input,
            confirm: Confirm::default(),
            scroll: 0,
            page_size: 1,
            reviewed: false,
        })
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub(super) enum Protection {
    Clear,
    Encrypted,
    CreateClear,
    CreateEncrypted,
}

impl Protection {
    fn label(self) -> &'static str {
        match self {
            Self::Clear | Self::CreateClear => "Clear",
            Self::Encrypted | Self::CreateEncrypted => "Encrypted",
        }
    }

    fn can_change(self) -> bool {
        matches!(self, Self::CreateClear | Self::CreateEncrypted)
    }
}

struct Input {
    source: PathBuf,
    comment: Option<String>,
}

struct Review {
    form: Form,
    input: Input,
    confirm: Confirm,
    scroll: u16,
    page_size: u16,
    reviewed: bool,
}

impl Review {
    fn scroll_with(&mut self, key: KeyCode) {
        self.scroll = match key {
            KeyCode::Up => self.scroll.saturating_sub(1),
            KeyCode::Down => self.scroll.saturating_add(1),
            KeyCode::PageUp => self.scroll.saturating_sub(self.page_size),
            KeyCode::PageDown => self.scroll.saturating_add(self.page_size),
            KeyCode::Home => 0,
            KeyCode::End => u16::MAX,
            _ => self.scroll,
        };
    }

    fn draw(&mut self, frame: &mut Frame<'_>, body: Rect, theme: Theme, storage: &str, key: &str) {
        let wrap = Wrap { trim: false };
        let mut destination = vec![
            format!("Storage {}", visible_text(storage)).into(),
            format!("Repository key {key}").into(),
            format!("Protection {}", self.form.protection.label()).into(),
        ];
        let mut details = vec![format!("Source root {}", display_path(&self.input.source)).into()];
        if let Some(comment) = &self.input.comment {
            details.push(format!("Comment {}", visible_text(comment)).into());
        }

        let header = Paragraph::new(destination.clone()).wrap(wrap);
        let header_rows = header.line_count(body.width);
        let header_fits = header_rows < usize::from(body.height.saturating_sub(1));
        let details_area = if header_fits {
            let [header_area, details_area] =
                Layout::vertical([Constraint::Length(header_rows as u16), Constraint::Min(0)])
                    .areas(body);
            frame.render_widget(header, header_area);
            details_area
        } else {
            destination.append(&mut details);
            details = destination;
            body
        };
        let details = Paragraph::new(details).wrap(wrap);
        let scrolling = details.line_count(body.width) > usize::from(details_area.height);
        let show_hint = !header_fits || (scrolling && details_area.height > 1);
        let [details_area, hint] =
            Layout::vertical([Constraint::Min(0), Constraint::Length(u16::from(show_hint))])
                .areas(details_area);
        self.page_size = details_area.height.max(1);
        let max_scroll = details
            .line_count(body.width)
            .saturating_sub(usize::from(details_area.height));
        self.scroll = usize::from(self.scroll).min(max_scroll) as u16;
        self.reviewed = header_fits && (self.reviewed || usize::from(self.scroll) == max_scroll);
        frame.render_widget(details.scroll((self.scroll, 0)), details_area);
        if show_hint {
            let label = if !header_fits {
                "Enlarge terminal to approve"
            } else if self.reviewed {
                "↑↓ Scroll review"
            } else {
                "↑↓ Scroll to review"
            };
            message(frame, hint, label, theme);
        }
    }
}

struct Form {
    protection: Protection,
    password: Option<RepositoryAccess>,
    source: TextField,
    comment: TextField,
    focus: Target,
    source_area: Rect,
    comment_area: Rect,
    missing_source: bool,
}

impl Form {
    fn new(selection: &BackupSelection, protection: Protection) -> Self {
        Self {
            protection,
            password: None,
            source: TextField::new(selection.source.to_string_lossy(), false),
            comment: TextField::new(selection.message.as_deref().unwrap_or_default(), false),
            focus: Target::Source,
            source_area: Rect::ZERO,
            comment_area: Rect::ZERO,
            missing_source: false,
        }
    }

    fn read(&mut self, defaults: &Defaults) -> Option<Input> {
        let text = self.source.value();
        self.missing_source = text.is_empty();
        if self.missing_source {
            self.focus = Target::Source;
            return None;
        }
        // Keep the original native path when accepting a prefilled, non-UTF-8 source.
        let source = if text == defaults.selection.source.to_string_lossy() {
            defaults.selection.source.clone()
        } else {
            defaults.cwd.join(text)
        };
        let comment = self.comment.value();
        Some(Input {
            source,
            comment: (!comment.trim().is_empty()).then(|| comment.to_owned()),
        })
    }

    fn edit(&mut self, event: &Event, click: Option<(Target, Position)>) {
        match (click, event) {
            (Some((target @ (Target::Source | Target::Comment), at)), _) => {
                self.focus = target;
                let area = if target == Target::Source {
                    self.source_area
                } else {
                    self.comment_area
                };
                if let Some(field) = self.field() {
                    field.place_cursor(area, at, true);
                }
            }
            (Some((Target::Protection, _)), _) => {
                self.focus = Target::Protection;
                self.change_protection();
            }
            (_, Event::Key(key)) if matches!(key.code, KeyCode::Tab | KeyCode::BackTab) => {
                self.move_focus(key.code == KeyCode::BackTab);
            }
            (_, Event::Key(key)) if self.focus == Target::Protection => {
                if matches!(
                    key.code,
                    KeyCode::Char(' ') | KeyCode::Left | KeyCode::Right
                ) {
                    self.change_protection();
                }
            }
            _ => {
                if let Some(field) = self.field() {
                    if let Event::Key(key) = event
                        && key.code == KeyCode::Char('a')
                        && key.modifiers.contains(KeyModifiers::CONTROL)
                    {
                        field.select_all();
                    } else {
                        field.handle(event);
                    }
                }
            }
        }
        self.missing_source &= self.source.value().is_empty();
    }

    fn move_focus(&mut self, backwards: bool) {
        self.focus = match (self.focus, backwards) {
            (Target::Source, true) if self.protection.can_change() => Target::Protection,
            (Target::Comment, false) if self.protection.can_change() => Target::Protection,
            (Target::Source, _) | (Target::Protection, true) => Target::Comment,
            _ => Target::Source,
        };
    }

    fn field(&mut self) -> Option<&mut TextField> {
        match self.focus {
            Target::Source => Some(&mut self.source),
            Target::Comment => Some(&mut self.comment),
            _ => None,
        }
    }

    fn change_protection(&mut self) {
        self.protection = match self.protection {
            Protection::CreateClear => Protection::CreateEncrypted,
            Protection::CreateEncrypted => Protection::CreateClear,
            existing => existing,
        };
        self.password = None;
    }

    fn draw(
        &mut self,
        frame: &mut Frame<'_>,
        area: Rect,
        theme: Theme,
        pointer: &mut Pointer<Target>,
    ) {
        let [
            source_label,
            source,
            comment_label,
            comment,
            hint,
            protection,
        ] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Length(u16::from(self.missing_source)),
            Constraint::Min(0),
        ])
        .areas(area);
        message(frame, source_label, "Source root", theme);
        message(frame, comment_label, "Comment (optional)", theme);
        self.source.render(
            frame,
            source,
            theme,
            self.focus == Target::Source,
            "Path to back up",
        );
        self.comment
            .render(frame, comment, theme, self.focus == Target::Comment, "");
        self.source_area = source;
        self.comment_area = comment;
        pointer.add(source_label.union(source), Target::Source);
        pointer.add(comment_label.union(comment), Target::Comment);
        if self.protection.can_change() {
            let row = Rect::new(
                protection.x,
                protection.y,
                protection.width,
                protection.height.min(1),
            );
            let style = if self.focus == Target::Protection {
                Style::new().fg(theme.text).bg(theme.selected)
            } else {
                Style::new().fg(theme.muted)
            };
            frame.render_widget(
                Paragraph::new(format!(
                    "Protection {}  [Space to change]",
                    self.protection.label()
                ))
                .style(style),
                row,
            );
            pointer.add(row, Target::Protection);
        }
        if self.missing_source {
            frame.render_widget(
                Paragraph::new("Enter a source root.").style(Style::new().fg(theme.danger)),
                hint,
            );
        }
    }
}
