mod recovery;
mod running;

use std::path::PathBuf;
use std::sync::Arc;

use crossterm::event::{Event, KeyCode, KeyModifiers};
use gib_core::{
    BackupOperationId, BackupSelection, ContinueBackupRequest, RepositoryAccess, SnapshotId,
    Storage, backup_with_progress, continue_backup_with_progress,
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
use crate::preferences::Preferences;
use crate::snapshot_command::backup_request;
use crate::storage_command;
use crate::terminal::{display_path, visible_text};
use recovery::{Action, Outcome};
use running::{Failure, Running};

pub(crate) struct Defaults {
    cwd: PathBuf,
    selection: Arc<BackupSelection>,
}

impl Defaults {
    pub(crate) fn new(cwd: PathBuf, selection: BackupSelection) -> Self {
        Self {
            cwd,
            selection: Arc::new(selection),
        }
    }
}

pub(super) enum Update {
    Unchanged,
    Redraw,
    Committed(SnapshotId),
}

enum Step {
    Edit(Form),
    Review(Review),
    Running(Running),
    Outcome(Outcome),
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum Target {
    Source,
    Comment,
    Review,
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

    pub(super) fn open_editor(&mut self) {
        self.step = Some(Step::Edit(Form::new(&self.defaults.selection)));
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

    pub(super) fn handle(&mut self, event: Event, storage: &Storage, access: &RepositoryAccess) {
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
                    if let Some(input) = form.read(&self.defaults) {
                        Some(Step::Review(Review {
                            form,
                            input,
                            confirm: Confirm::default(),
                        }))
                    } else {
                        Some(Step::Edit(form))
                    }
                }
                _ => {
                    form.edit(&event, click);
                    Some(Step::Edit(form))
                }
            },
            Some(Step::Review(mut review)) => {
                let decision = match target {
                    Some(Target::Edit) => Some(false),
                    Some(Target::Run) => Some(true),
                    _ => code.and_then(|key| review.confirm.handle(key)),
                };
                match decision {
                    Some(true) => Some(self.start(review.input, storage.clone(), access.clone())),
                    Some(false) => Some(Step::Edit(review.form)),
                    None => Some(Step::Review(review)),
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
            Some(Step::Outcome(outcome)) => match (outcome.action, target, code) {
                (Some(action), Some(Target::Continue), _)
                | (Some(action), _, Some(KeyCode::Enter)) => Some(Self::continue_backup(
                    action.operation(),
                    storage.clone(),
                    access.clone(),
                )),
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
        operation: BackupOperationId,
        storage: Storage,
        access: RepositoryAccess,
    ) -> Step {
        Running::start(
            storage,
            access,
            move |runtime, storage, access, cancellation, report| {
                let request = ContinueBackupRequest::new(storage, operation.to_string())
                    .with_access(access)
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
                Update::Committed(outcome.snapshot_id)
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
                match outcome.action {
                    Some(Action::Continue(_)) => &[
                        ("Enter", "Continue backup", Target::Continue),
                        ("Esc", "Back", Target::Back),
                    ],
                    Some(Action::Check(_)) => &[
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
            Step::Review(review) => {
                let mut lines = vec![
                    format!("Source root {}", display_path(&review.input.source)).into(),
                    format!("Storage {}", visible_text(storage)).into(),
                    format!("Repository key {key}").into(),
                ];
                if let Some(comment) = &review.input.comment {
                    lines.push(format!("Comment {}", visible_text(comment)).into());
                }
                frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), body);
            }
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

struct Input {
    source: PathBuf,
    comment: Option<String>,
}

struct Review {
    form: Form,
    input: Input,
    confirm: Confirm,
}

struct Form {
    source: TextField,
    comment: TextField,
    comment_focused: bool,
    source_area: Rect,
    comment_area: Rect,
    missing_source: bool,
}

impl Form {
    fn new(selection: &BackupSelection) -> Self {
        Self {
            source: TextField::new(selection.source.to_string_lossy(), false),
            comment: TextField::new(selection.message.as_deref().unwrap_or_default(), false),
            comment_focused: false,
            source_area: Rect::ZERO,
            comment_area: Rect::ZERO,
            missing_source: false,
        }
    }

    fn read(&mut self, defaults: &Defaults) -> Option<Input> {
        let text = self.source.value();
        self.missing_source = text.is_empty();
        if self.missing_source {
            self.comment_focused = false;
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
        if let Some((target @ (Target::Source | Target::Comment), at)) = click {
            self.comment_focused = target == Target::Comment;
            let area = if self.comment_focused {
                self.comment_area
            } else {
                self.source_area
            };
            self.field().place_cursor(area, at, true);
            return;
        }
        match event {
            Event::Key(key) if matches!(key.code, KeyCode::Tab | KeyCode::BackTab) => {
                self.comment_focused = !self.comment_focused;
            }
            Event::Key(key)
                if key.code == KeyCode::Char('a')
                    && key.modifiers.contains(KeyModifiers::CONTROL) =>
            {
                self.field().select_all();
            }
            _ => self.field().handle(event),
        }
        self.missing_source &= self.source.value().is_empty();
    }

    fn field(&mut self) -> &mut TextField {
        if self.comment_focused {
            &mut self.comment
        } else {
            &mut self.source
        }
    }

    fn draw(
        &mut self,
        frame: &mut Frame<'_>,
        area: Rect,
        theme: Theme,
        pointer: &mut Pointer<Target>,
    ) {
        let [source_label, source, comment_label, comment, hint] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Min(0),
        ])
        .areas(area);
        message(frame, source_label, "Source root", theme);
        message(frame, comment_label, "Comment (optional)", theme);
        self.source.render(
            frame,
            source,
            theme,
            !self.comment_focused,
            "Path to back up",
        );
        self.comment
            .render(frame, comment, theme, self.comment_focused, "");
        self.source_area = source;
        self.comment_area = comment;
        pointer.add(source_label.union(source), Target::Source);
        pointer.add(comment_label.union(comment), Target::Comment);
        if self.missing_source {
            frame.render_widget(
                Paragraph::new("Enter a source root.").style(Style::new().fg(theme.danger)),
                hint,
            );
        }
    }
}
