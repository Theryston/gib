use ratatui::style::{Color, Modifier, Style};
use serde_json::Value;

use crate::mode::no_color;

#[derive(Clone, Copy)]
pub(super) struct Theme {
    pub canvas: Color,
    pub surface: Color,
    pub text: Color,
    pub muted: Color,
    pub border: Color,
    pub accent: Color,
    pub selected: Color,
    pub success: Color,
    pub warning: Color,
    pub danger: Color,
}

impl Theme {
    pub fn terminal() -> Self {
        if no_color() {
            return Self::monochrome();
        }
        let light = std::env::var("COLORFGBG")
            .ok()
            .is_some_and(|value| matches!(value.rsplit(';').next(), Some("7" | "15")));
        let truecolor = std::env::var("COLORTERM")
            .ok()
            .is_some_and(|value| matches!(value.as_str(), "truecolor" | "24bit"));
        if truecolor {
            return Self::brand(if light { "light" } else { "dark" });
        }

        Self {
            accent: if light {
                Color::Magenta
            } else {
                Color::LightMagenta
            },
            success: Color::Green,
            warning: Color::Yellow,
            danger: Color::Red,
            ..Self::monochrome()
        }
    }

    fn brand(mode: &str) -> Self {
        let tokens: Value =
            serde_json::from_str(include_str!("../../../../assets/brand/tokens.json"))
                .expect("valid Gib design tokens");
        let color = &tokens["color"][mode];
        let parse = |value: &Value| {
            value
                .as_str()
                .expect("defined Gib color")
                .parse()
                .expect("valid RGB color")
        };
        Self {
            canvas: parse(&color["canvas"]),
            surface: parse(&color["surface"]),
            text: parse(&color["text"]),
            muted: parse(&color["muted"]),
            border: parse(&color["border"]),
            accent: parse(&color["accent"]),
            selected: parse(&color["selected"]),
            success: parse(&color["success"]["text"]),
            warning: parse(&color["warning"]["text"]),
            danger: parse(&color["danger"]["text"]),
        }
    }

    pub fn monochrome() -> Self {
        Self {
            canvas: Color::Reset,
            surface: Color::Reset,
            text: Color::Reset,
            muted: Color::Reset,
            border: Color::Reset,
            accent: Color::Reset,
            selected: Color::Reset,
            success: Color::Reset,
            warning: Color::Reset,
            danger: Color::Reset,
        }
    }

    pub fn selection(self) -> Style {
        if self.selected == Color::Reset {
            Style::new().add_modifier(Modifier::BOLD | Modifier::REVERSED)
        } else {
            Style::new()
                .fg(self.accent)
                .bg(self.selected)
                .add_modifier(Modifier::BOLD)
        }
    }

    pub fn hover(self) -> Style {
        if self.selected == Color::Reset {
            Style::new().add_modifier(Modifier::UNDERLINED)
        } else {
            Style::new().bg(self.selected)
        }
    }
}
