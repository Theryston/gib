use std::time::{Duration, Instant};

use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
use ratatui::layout::{Position, Rect};

pub(super) enum Gesture<T> {
    Click {
        target: Option<T>,
        at: Position,
        double: bool,
    },
    Context {
        target: Option<T>,
        at: Position,
    },
    Scroll {
        target: T,
        down: bool,
    },
    Drag {
        target: T,
        from: Position,
        to: Position,
        began: bool,
    },
}

struct Press<T> {
    target: Option<T>,
    at: Position,
    dragged: bool,
}

pub(super) struct Pointer<T> {
    targets: Vec<(Rect, T)>,
    at: Option<Position>,
    pressed: Option<Press<T>>,
    last_click: Option<(T, Position, Instant)>,
}

impl<T: Copy + Eq> Pointer<T> {
    pub fn new() -> Self {
        Self {
            targets: Vec::new(),
            at: None,
            pressed: None,
            last_click: None,
        }
    }

    pub fn clear_targets(&mut self) {
        self.targets.clear();
    }

    pub fn add(&mut self, area: Rect, target: T) {
        if !area.is_empty() {
            self.targets.push((area, target));
        }
    }

    pub fn hovered(&self, area: Rect) -> bool {
        self.at.is_some_and(|position| area.contains(position))
    }

    pub fn handle(&mut self, event: MouseEvent) -> Option<Gesture<T>> {
        let at = Position::new(event.column, event.row);
        self.at = Some(at);
        let target = self
            .targets
            .iter()
            .rev()
            .find_map(|(area, target)| area.contains(at).then_some(*target));
        match event.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                self.pressed = Some(Press {
                    target,
                    at,
                    dragged: false,
                })
            }
            MouseEventKind::Up(MouseButton::Left) => {
                let press = self.pressed.take()?;
                if !press.dragged && press.target == target {
                    let double = self
                        .last_click
                        .take()
                        .is_some_and(|(last, last_at, started)| {
                            Some(last) == target
                                && last_at == at
                                && started.elapsed() <= Duration::from_millis(400)
                        });
                    if !double {
                        self.last_click = target.map(|target| (target, at, Instant::now()));
                    }
                    return Some(Gesture::Click { target, at, double });
                }
            }
            MouseEventKind::Drag(MouseButton::Left) => {
                let press = self.pressed.as_mut()?;
                let began = !press.dragged;
                press.dragged = true;
                self.last_click = None;
                return press.target.map(|target| Gesture::Drag {
                    target,
                    from: press.at,
                    to: at,
                    began,
                });
            }
            MouseEventKind::Down(MouseButton::Right) => {
                self.pressed = None;
                self.last_click = None;
                return Some(Gesture::Context { target, at });
            }
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                self.last_click = None;
                return target.map(|target| Gesture::Scroll {
                    target,
                    down: event.kind == MouseEventKind::ScrollDown,
                });
            }
            _ => {}
        }
        None
    }
}
