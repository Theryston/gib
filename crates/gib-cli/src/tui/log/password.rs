use crossterm::event::{Event, KeyCode, KeyModifiers};
use gib_core::RepositoryAccess;
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::widgets::{Paragraph, Wrap};
use zeroize::Zeroizing;

use crate::credentials::{password_length_error, valid_password_length};

use super::Theme;

pub(super) struct PasswordPrompt {
    entered: Zeroizing<String>,
    confirmation: Confirmation,
    error: Option<String>,
}

enum Confirmation {
    None,
    Required,
    First(Zeroizing<String>),
}

fn empty_password() -> Zeroizing<String> {
    // Leave room for one invalid character so validation can reject oversized input.
    Zeroizing::new(String::with_capacity(
        RepositoryAccess::MAX_PASSWORD_BYTES + 4,
    ))
}

impl PasswordPrompt {
    pub(super) fn new_password() -> Self {
        Self {
            entered: empty_password(),
            confirmation: Confirmation::Required,
            error: None,
        }
    }

    pub(super) fn unlock(error: Option<String>) -> Self {
        Self {
            entered: empty_password(),
            confirmation: Confirmation::None,
            error,
        }
    }

    pub(super) fn label(&self) -> &'static str {
        match self.confirmation {
            Confirmation::None => "Unlock repository",
            Confirmation::Required => "New repository password",
            Confirmation::First(_) => "Confirm repository password",
        }
    }

    pub(super) fn edit(&mut self, event: Event) {
        match event {
            Event::Key(key) => match key.code {
                KeyCode::Char(character)
                    if !key
                        .modifiers
                        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
                {
                    self.insert(character);
                }
                KeyCode::Backspace => {
                    self.error = None;
                    self.entered.pop();
                }
                KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    self.error = None;
                    self.entered = empty_password();
                }
                _ => {}
            },
            Event::Paste(value) => {
                for character in Zeroizing::new(value).chars() {
                    self.insert(character);
                }
            }
            _ => {}
        }
    }

    fn insert(&mut self, character: char) {
        if !character.is_control() && self.entered.len() <= RepositoryAccess::MAX_PASSWORD_BYTES {
            self.error = None;
            self.entered.push(character);
        }
    }

    pub(super) fn submit(&mut self) -> Option<RepositoryAccess> {
        if !valid_password_length(self.entered.len()) {
            self.error = Some(password_length_error());
            return None;
        }
        let entered = std::mem::replace(&mut self.entered, empty_password());
        match &self.confirmation {
            Confirmation::Required => {
                self.confirmation = Confirmation::First(entered);
                self.error = None;
                None
            }
            Confirmation::First(first) if **first != *entered => {
                self.error = Some("Passwords do not match.".into());
                None
            }
            _ => Some(RepositoryAccess::default().with_password(entered.as_bytes())),
        }
    }

    pub(super) fn draw(&self, frame: &mut Frame<'_>, area: Rect, theme: Theme) {
        let (text, color) = match &self.error {
            Some(error) => (error.as_str(), theme.danger),
            None => ("Password entry is hidden.", theme.muted),
        };
        frame.render_widget(
            Paragraph::new(text)
                .style(Style::new().fg(color))
                .wrap(Wrap { trim: false }),
            area,
        );
    }
}
