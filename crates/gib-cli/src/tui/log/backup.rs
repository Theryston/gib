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
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::widgets::{Paragraph, Wrap};

use super::super::components::{Shortcut, TextField, message, overlay, shortcut_rows, toolbar};
use super::super::pointer::{Gesture, Pointer};
use super::super::theme::Theme;
use super::password::PasswordPrompt;
use crate::preferences::Preferences;
use crate::snapshot_command::backup_request;
use crate::storage_command;
use crate::terminal::visible_text;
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
    Password(Form, PasswordPrompt),
    Running(Running),
    Outcome(Outcome),
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum Target {
    Comment,
    SetPassword,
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
        self.step = Some(Step::Edit(Form::new(
            self.defaults
                .selection
                .message
                .as_deref()
                .unwrap_or_default(),
            protection,
        )));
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
            self.step.take().is_some()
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
                (Some(Target::Run), _) | (_, Some(KeyCode::Enter)) => {
                    if form.protection == Protection::CreateEncrypted
                        && !self.defaults.password_file
                    {
                        Some(Step::Password(form, PasswordPrompt::new_password()))
                    } else {
                        let access = match form.protection {
                            Protection::CreateClear => RepositoryAccess::default(),
                            Protection::CreateEncrypted => access.clone().encrypt_on_creation(),
                            Protection::Clear | Protection::Encrypted => access.clone(),
                        };
                        Some(self.start(form.comment(), storage.clone(), access))
                    }
                }
                (Some(Target::Comment), _) => {
                    if let Some((_, at)) = click {
                        form.comment.place_cursor(form.area, at, true);
                    }
                    Some(Step::Edit(form))
                }
                _ => {
                    if let Event::Key(key) = &event
                        && key.code == KeyCode::Char('a')
                        && key.modifiers.contains(KeyModifiers::CONTROL)
                    {
                        form.comment.select_all();
                    } else {
                        form.comment.handle(&event);
                    }
                    Some(Step::Edit(form))
                }
            },
            Some(Step::Password(form, mut prompt)) => match (target, code) {
                (Some(Target::Back), _) | (_, Some(KeyCode::Esc)) => Some(Step::Edit(form)),
                (Some(Target::SetPassword), _) | (_, Some(KeyCode::Enter)) => {
                    if let Some(password) = prompt.submit() {
                        *access = password;
                        Some(self.start(
                            form.comment(),
                            storage.clone(),
                            access.clone().encrypt_on_creation(),
                        ))
                    } else {
                        Some(Step::Password(form, prompt))
                    }
                }
                _ => {
                    prompt.edit(event);
                    Some(Step::Password(form, prompt))
                }
            },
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

    fn start(&self, comment: Option<String>, storage: Storage, access: RepositoryAccess) -> Step {
        let selection = Arc::clone(&self.defaults.selection);
        let source = self.defaults.cwd.clone();
        Running::start(
            storage,
            access,
            None,
            move |runtime, storage, access, cancellation, report| {
                let preferences = Preferences::discover().map_err(Failure::setup)?;
                let registrations =
                    storage_command::registrations(&preferences).map_err(Failure::setup)?;
                let mut request =
                    backup_request(storage, source, &selection, &preferences, &registrations)
                        .map_err(Failure::setup)?
                        .with_access(access)
                        .with_cancellation(cancellation);
                if let Some(comment) = comment {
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
                running.read_progress();
                Update::Redraw
            }
        }
    }

    pub(super) fn draw(&mut self, frame: &mut Frame<'_>, theme: Theme) {
        let Some(step) = &mut self.step else {
            return;
        };
        self.pointer.clear_targets();
        let (title, actions, width, height): (&str, &[Shortcut<Target>], u16, u16) = match step {
            Step::Edit(form) => (
                if form.protection == Protection::CreateEncrypted {
                    "New encrypted backup"
                } else {
                    "New backup"
                },
                &[
                    ("Enter", "Start backup", Target::Run),
                    ("Esc", "Cancel", Target::Back),
                ],
                58,
                7,
            ),
            Step::Password(_, prompt) => (
                prompt.label(),
                &[
                    ("Enter", "Continue", Target::SetPassword),
                    ("Esc", "Back", Target::Back),
                ],
                62,
                12,
            ),
            Step::Running(running) if running.cancel_requested() => ("Backing up", &[], 68, 11),
            Step::Running(_) => (
                "Backing up",
                &[("Esc / Ctrl+C", "Cancel", Target::Cancel)],
                68,
                11,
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
                82,
                14,
            ),
        };
        let popup = overlay(frame, theme, title, width, height);
        let [body, controls] = Layout::vertical([
            Constraint::Min(0),
            Constraint::Length(shortcut_rows(popup.inner.width, actions)),
        ])
        .areas(popup.inner);
        match step {
            Step::Edit(form) => {
                let [label, input, _] = Layout::vertical([
                    Constraint::Length(1),
                    Constraint::Length(1),
                    Constraint::Min(0),
                ])
                .areas(body);
                message(frame, label, "Comment (optional)", theme);
                form.comment.render(frame, input, theme, true, "");
                form.area = input;
                self.pointer.add(input, Target::Comment);
            }
            Step::Password(_, prompt) => prompt.draw(frame, body, theme),
            Step::Running(running) => running.draw(frame, body, theme),
            Step::Outcome(outcome) => {
                let lines = outcome
                    .lines
                    .iter()
                    .map(|line| visible_text(line).into())
                    .collect::<Vec<_>>();
                frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), body);
            }
        }
        toolbar(frame, controls, theme, actions, &mut self.pointer);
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

#[derive(Clone, Copy, Eq, PartialEq)]
pub(super) enum Protection {
    Clear,
    Encrypted,
    CreateClear,
    CreateEncrypted,
}

struct Form {
    protection: Protection,
    comment: TextField,
    area: Rect,
}

impl Form {
    fn new(comment: &str, protection: Protection) -> Self {
        Self {
            protection,
            comment: TextField::new(comment, false),
            area: Rect::ZERO,
        }
    }

    fn comment(&self) -> Option<String> {
        let comment = self.comment.value();
        (!comment.trim().is_empty()).then(|| comment.to_owned())
    }
}
