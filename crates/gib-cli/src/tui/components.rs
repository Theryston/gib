use crossterm::event::{Event, KeyCode};
use ratatui::Frame;
use ratatui::layout::{Position, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{
    Block, BorderType, Borders, Clear, List, ListItem, ListState, Padding, Paragraph, Wrap,
};
use tui_input::{Input, InputRequest, backend::crossterm::to_input_request};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use super::pointer::Pointer;
use super::theme::Theme;

pub(super) fn panel(
    title: impl Into<Line<'static>>,
    theme: Theme,
    focused: bool,
) -> Block<'static> {
    Block::default()
        .title(title)
        .title_style(
            Style::new()
                .fg(if focused { theme.accent } else { theme.muted })
                .add_modifier(Modifier::BOLD),
        )
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::new().fg(if focused { theme.accent } else { theme.border }))
        .style(Style::new().fg(theme.text).bg(theme.surface))
        .padding(Padding::horizontal(1))
}

pub(super) struct Popup {
    pub area: Rect,
    pub inner: Rect,
}

pub(super) fn overlay(
    frame: &mut Frame<'_>,
    theme: Theme,
    title: &str,
    width: u16,
    height: u16,
) -> Popup {
    popup(frame, theme, title, width, height, None)
}

pub(super) fn popup(
    frame: &mut Frame<'_>,
    theme: Theme,
    title: &str,
    width: u16,
    height: u16,
    at: Option<Position>,
) -> Popup {
    let area = frame.area();
    let width = width.min(area.width);
    let height = height.min(area.height);
    let position = at.unwrap_or_else(|| {
        Position::new(
            area.x + (area.width - width) / 2,
            area.y + (area.height - height) / 2,
        )
    });
    let popup = Rect::new(
        position.x.clamp(area.x, area.right() - width),
        position.y.clamp(area.y, area.bottom() - height),
        width,
        height,
    );
    let border = panel(format!(" {title} "), theme, true);
    let inner = border.inner(popup);
    frame.render_widget(Clear, popup);
    frame.render_widget(border, popup);
    Popup { area: popup, inner }
}

pub(super) fn button<T: Copy + Eq>(
    frame: &mut Frame<'_>,
    area: Rect,
    content: Line<'_>,
    theme: Theme,
    selected: bool,
    pointer: &mut Pointer<T>,
    target: T,
) {
    let style = if pointer.hovered(area) {
        theme.selection().add_modifier(Modifier::UNDERLINED)
    } else if selected {
        theme.selection()
    } else {
        Style::new().fg(theme.accent)
    };
    frame.render_widget(Paragraph::new(content).style(style), area);
    pointer.add(area, target);
}

pub(super) type Shortcut<T> = (&'static str, &'static str, T);

fn shortcut_slots<T>(area: Rect, actions: &[Shortcut<T>]) -> impl Iterator<Item = Rect> + '_ {
    let mut position = Position::new(area.x, area.y);
    actions.iter().map(move |(key, action, _)| {
        let width = area.width.min((key.width() + action.width() + 3) as u16);
        if position.x > area.x && position.x.saturating_add(width) > area.right() {
            position.x = area.x;
            position.y = position.y.saturating_add(1);
        }
        let slot = Rect::new(position.x, position.y, width, 1);
        position.x = position.x.saturating_add(width).saturating_add(1);
        slot
    })
}

pub(super) fn shortcut_rows<T>(width: u16, actions: &[Shortcut<T>]) -> u16 {
    shortcut_slots(Rect::new(0, 0, width, u16::MAX), actions)
        .last()
        .map_or(0, |slot| slot.bottom())
}

pub(super) fn toolbar<T: Copy + Eq>(
    frame: &mut Frame<'_>,
    area: Rect,
    theme: Theme,
    actions: &[Shortcut<T>],
    pointer: &mut Pointer<T>,
) {
    for (slot, (key, label, target)) in shortcut_slots(area, actions).zip(actions) {
        if slot.bottom() <= area.bottom() {
            button(
                frame,
                slot,
                shortcuts(theme, &[(key, label)]),
                theme,
                false,
                pointer,
                *target,
            );
        }
    }
}

pub(super) fn shortcuts(theme: Theme, items: &[(&str, &str)]) -> Line<'static> {
    let mut parts = Vec::new();
    for (index, (key, action)) in items.iter().enumerate() {
        if index > 0 {
            parts.push(Span::raw("  "));
        }
        parts.push(Span::styled(
            key.to_string(),
            Style::new().fg(theme.accent).add_modifier(Modifier::BOLD),
        ));
        parts.push(Span::styled(
            format!(" {action}"),
            Style::new().fg(theme.muted),
        ));
    }
    Line::from(parts)
}

pub(super) fn message(
    frame: &mut Frame<'_>,
    area: Rect,
    text: impl Into<Line<'static>>,
    theme: Theme,
) {
    frame.render_widget(
        Paragraph::new(text.into())
            .style(Style::new().fg(theme.muted))
            .wrap(Wrap { trim: false }),
        area,
    );
}

#[derive(Clone, Default)]
pub(super) struct Select {
    state: ListState,
}

impl Select {
    pub fn selected(&self) -> Option<usize> {
        self.state.selected()
    }

    pub fn select(&mut self, index: Option<usize>) {
        self.state.select(index);
    }

    pub fn move_with(&mut self, key: KeyCode, len: usize, page: usize) {
        if len == 0 {
            self.select(None);
            return;
        }
        let selected = self.selected().unwrap_or(0);
        let next = match key {
            KeyCode::Up => selected.saturating_sub(1),
            KeyCode::Down => selected.saturating_add(1),
            KeyCode::PageUp => selected.saturating_sub(page),
            KeyCode::PageDown => selected.saturating_add(page),
            KeyCode::Home => 0,
            KeyCode::End => len - 1,
            _ => return,
        };
        self.select(Some(next.min(len - 1)));
    }

    pub fn render<'a>(
        &mut self,
        frame: &mut Frame<'_>,
        area: Rect,
        items: Vec<ListItem<'a>>,
        theme: Theme,
    ) {
        frame.render_stateful_widget(
            List::new(items)
                .style(Style::new().fg(theme.text))
                .highlight_style(theme.selection())
                .highlight_symbol("› ")
                .scroll_padding(1),
            area,
            &mut self.state,
        );
    }

    pub fn target_rows<T: Copy + Eq>(
        &self,
        frame: &mut Frame<'_>,
        area: Rect,
        len: usize,
        theme: Theme,
        pointer: &mut Pointer<T>,
        target: impl Fn(usize) -> T,
    ) {
        let offset = self.state.offset();
        let visible = usize::from(area.height).min(len.saturating_sub(offset));
        for row in 0..visible {
            let area = Rect::new(area.x, area.y + row as u16, area.width, 1);
            if pointer.hovered(area) {
                frame.buffer_mut().set_style(area, theme.hover());
            }
            pointer.add(area, target(offset + row));
        }
    }
}

pub(super) struct TextField {
    input: Input,
    secret: bool,
    anchor: Option<usize>,
}

impl TextField {
    pub fn new(value: impl Into<String>, secret: bool) -> Self {
        Self {
            input: Input::default().with_value(value.into()),
            secret,
            anchor: None,
        }
    }

    pub fn value(&self) -> &str {
        self.input.value()
    }

    pub fn handle(&mut self, event: &Event) {
        if let Event::Paste(text) = event {
            let mut characters = text
                .chars()
                .filter(|character| !character.is_control())
                .peekable();
            if characters.peek().is_some() {
                self.delete_selection();
                for character in characters {
                    self.input.handle(InputRequest::InsertChar(character));
                }
            }
        } else if let Some(request) = to_input_request(event) {
            match request {
                InputRequest::InsertChar(_) => {
                    self.delete_selection();
                }
                InputRequest::DeletePrevChar
                | InputRequest::DeleteNextChar
                | InputRequest::DeletePrevWord
                | InputRequest::DeleteNextWord => {
                    if self.delete_selection() {
                        return;
                    }
                }
                _ => self.anchor = None,
            }
            self.input.handle(request);
        }
    }

    pub fn clear(&mut self) {
        self.anchor = None;
        self.input.handle(InputRequest::DeleteLine);
    }

    pub fn place_cursor(&mut self, area: Rect, at: Position, focused: bool) {
        self.anchor = None;
        let cursor = self.cursor_at(area, at, focused);
        self.input.handle(InputRequest::SetCursor(cursor));
    }

    pub fn drag(&mut self, area: Rect, from: Position, to: Position, began: bool, focused: bool) {
        if began || self.anchor.is_none() {
            self.anchor = Some(self.cursor_at(area, from, focused));
        }
        let cursor = self.cursor_at(area, to, focused);
        self.input.handle(InputRequest::SetCursor(cursor));
    }

    pub fn select_all(&mut self) {
        self.anchor = Some(0);
        self.input.handle(InputRequest::GoToEnd);
    }

    fn cursor_at(&self, area: Rect, at: Position, focused: bool) -> usize {
        let value = self.display_value();
        let (_, scroll) = self.cursor_position(&value, area.width, focused);
        let at = usize::from(at.x.saturating_sub(area.x)) + scroll;
        let mut cell = 0;
        value
            .chars()
            .take_while(|character| {
                let width = character.width().unwrap_or(0);
                cell += width;
                cell <= at + width / 2
            })
            .count()
    }

    fn selection(&self) -> Option<std::ops::Range<usize>> {
        let anchor = self.anchor?;
        let cursor = self.input.cursor();
        (anchor != cursor).then_some(anchor.min(cursor)..anchor.max(cursor))
    }

    fn delete_selection(&mut self) -> bool {
        let selection = self.selection();
        self.anchor = None;
        let Some(range) = selection else {
            return false;
        };
        let start = byte_index(self.value(), range.start);
        let end = byte_index(self.value(), range.end);
        let value = format!("{}{}", &self.value()[..start], &self.value()[end..]);
        self.input = Input::default().with_value(value);
        self.input.handle(InputRequest::SetCursor(range.start));
        true
    }

    pub fn render(
        &self,
        frame: &mut Frame<'_>,
        area: Rect,
        theme: Theme,
        focused: bool,
        placeholder: &str,
    ) {
        if area.width == 0 || area.height == 0 {
            return;
        }
        let value = self.display_value();
        let (cursor, scroll) = self.cursor_position(&value, area.width, focused);
        let (value, foreground) = if value.is_empty() {
            (placeholder, theme.muted)
        } else {
            (&*value, theme.text)
        };
        let style = Style::new().fg(foreground).bg(if focused {
            theme.selected
        } else {
            theme.surface
        });
        let line = if let Some(selection) = self.selection() {
            let start = byte_index(value, selection.start);
            let end = byte_index(value, selection.end);
            Line::from(vec![
                Span::raw(&value[..start]),
                Span::styled(
                    &value[start..end],
                    Style::new().add_modifier(Modifier::REVERSED),
                ),
                Span::raw(&value[end..]),
            ])
        } else {
            Line::from(value)
        };
        frame.render_widget(
            Paragraph::new(line)
                .style(style)
                .scroll((0, scroll.min(u16::MAX as usize) as u16)),
            area,
        );
        if focused {
            frame.set_cursor_position((area.x + (cursor - scroll) as u16, area.y));
        }
    }

    fn display_value(&self) -> String {
        if self.secret {
            "•".repeat(self.value().chars().count())
        } else {
            self.value()
                .chars()
                .map(|character| {
                    if character.is_control() {
                        '�'
                    } else {
                        character
                    }
                })
                .collect()
        }
    }

    fn cursor_position(&self, value: &str, width: u16, focused: bool) -> (usize, usize) {
        let end = byte_index(value, self.input.cursor());
        let cursor = value[..end].width();
        let scroll = if focused {
            cursor.saturating_sub(usize::from(width.saturating_sub(1)))
        } else {
            0
        };
        (cursor, scroll)
    }
}

fn byte_index(value: &str, cursor: usize) -> usize {
    value
        .char_indices()
        .nth(cursor)
        .map_or(value.len(), |(index, _)| index)
}

#[derive(Default)]
pub(super) struct Confirm {
    accept: bool,
}

impl Confirm {
    pub fn handle(&mut self, key: KeyCode) -> Option<bool> {
        match key {
            KeyCode::Left | KeyCode::Right | KeyCode::Tab | KeyCode::BackTab => {
                self.accept = !self.accept
            }
            KeyCode::Enter => return Some(self.accept),
            KeyCode::Char('y' | 'Y') => return Some(true),
            KeyCode::Char('n' | 'N') | KeyCode::Esc => return Some(false),
            _ => {}
        }
        None
    }

    pub fn accepts(&self) -> bool {
        self.accept
    }
}
