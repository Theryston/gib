use std::fmt;
use std::io::{self, IsTerminal, Write};
use std::path::Path;

use crossterm::style::{Color, Stylize};
use gib_core::storage::{StorageRegistration, StorageSettings};
use inquire::ui::{Attributes, RenderConfig, StyleSheet, Styled};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::mode::no_color;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Backend {
    Local,
    S3,
    WebDav,
}

impl Backend {
    pub(crate) const ALL: [Self; 3] = [Self::Local, Self::S3, Self::WebDav];

    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Local => "Local",
            Self::S3 => "S3",
            Self::WebDav => "WebDAV",
        }
    }
}

impl fmt::Display for Backend {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.label().fmt(formatter)
    }
}

pub(crate) struct StorageChoice<'a>(pub(crate) &'a StorageRegistration);

impl fmt::Display for StorageChoice<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let row = StorageRow::from(self.0);
        write!(
            formatter,
            "{}  ·  {}  ·  {}",
            row.name, row.backend, row.destination
        )
    }
}

pub(crate) struct StorageRow<'a> {
    pub(crate) name: &'a str,
    pub(crate) backend: Backend,
    pub(crate) destination: String,
    pub(crate) details: Option<String>,
}

impl<'a> From<&'a StorageRegistration> for StorageRow<'a> {
    fn from(storage: &'a StorageRegistration) -> Self {
        let (backend, destination, details) = match storage.settings() {
            StorageSettings::Local { path } => (Backend::Local, visible_text(path), None),
            StorageSettings::S3(settings) => {
                let details = match settings.endpoint() {
                    Some(endpoint) => format!("{}  ·  {endpoint}", settings.region()),
                    None => settings.region().to_owned(),
                };
                (
                    Backend::S3,
                    format!("s3://{}", settings.bucket()),
                    Some(details),
                )
            }
            StorageSettings::WebDav(settings) => (Backend::WebDav, settings.url().to_owned(), None),
        };
        Self {
            name: storage.name(),
            backend,
            destination,
            details,
        }
    }
}

pub(crate) fn supports_ui() -> bool {
    std::env::var_os("TERM").is_none_or(|term| term != "dumb")
}

pub(crate) fn interactive_output() -> bool {
    io::stdin().is_terminal()
        && io::stdout().is_terminal()
        && io::stderr().is_terminal()
        && supports_ui()
}

fn accent() -> Color {
    let light = std::env::var("COLORFGBG")
        .ok()
        .is_some_and(|colors| matches!(colors.rsplit(';').next(), Some("7" | "15")));
    let truecolor = std::env::var("COLORTERM")
        .ok()
        .is_some_and(|value| matches!(value.as_str(), "truecolor" | "24bit"));
    match (truecolor, light) {
        (true, true) => Color::Rgb {
            r: 85,
            g: 64,
            b: 218,
        },
        (true, false) => Color::Rgb {
            r: 178,
            g: 167,
            b: 255,
        },
        (false, true) => Color::DarkMagenta,
        (false, false) => Color::Magenta,
    }
}

pub(crate) fn prompt_render() -> RenderConfig<'static> {
    let render = RenderConfig::empty()
        .with_prompt_prefix(Styled::new("›"))
        .with_answered_prompt_prefix(Styled::new("✓"))
        .with_highlighted_option_prefix(Styled::new("›"));
    if no_color() {
        return render;
    }

    use inquire::ui::Color as PromptColor;
    let color = match accent() {
        Color::Rgb { r, g, b } => PromptColor::rgb(r, g, b),
        Color::DarkMagenta => PromptColor::DarkMagenta,
        _ => PromptColor::LightMagenta,
    };
    let selected = StyleSheet::new().with_fg(color).with_attr(Attributes::BOLD);
    render
        .with_prompt_prefix(Styled::new("›").with_fg(color))
        .with_answered_prompt_prefix(Styled::new("✓").with_fg(color))
        .with_highlighted_option_prefix(Styled::new("›").with_fg(color))
        .with_selected_option(Some(selected))
        .with_answer(selected)
}

pub(crate) fn storage_list(
    mut output: impl Write,
    storages: &[StorageRegistration],
) -> io::Result<()> {
    let terminal = interactive_output();
    let color = terminal && !no_color();
    let width = if terminal {
        crossterm::terminal::size()
            .ok()
            .map(|(columns, _)| usize::from(columns))
            .filter(|columns| *columns > 0)
            .unwrap_or(80)
    } else {
        96
    }
    .clamp(1, 104);

    let title = "Storage destinations";
    if color {
        write!(output, "{}", title.with(accent()).bold())?;
    } else {
        write!(output, "{title}")?;
    }
    let count = format!("{} registered", storages.len());
    if let Some(gap) = width
        .checked_sub(title.len() + count.len())
        .filter(|gap| *gap >= 2)
    {
        writeln!(output, "{count:>space$}", space = gap + count.len())?;
    } else {
        writeln!(output)?;
    }
    if terminal {
        writeln!(output, "{}", "─".repeat(width))?;
    }
    if storages.is_empty() {
        return writeln!(
            output,
            "No storage destinations are registered. Run `gib storage add` to add one."
        );
    }

    let name_width = storages
        .iter()
        .map(|storage| storage.name().len())
        .max()
        .unwrap_or(0)
        .max(4);
    const TYPE_WIDTH: usize = 6;
    let indent = name_width + TYPE_WIDTH + 4;
    let table = width.saturating_sub(indent) >= 24;
    if table {
        let labels = format!(
            "{:<name_width$}  {:<TYPE_WIDTH$}  DESTINATION",
            "NAME", "TYPE"
        );
        writeln!(output, "{}", muted(&labels, color))?;
    }

    for storage in storages {
        let row = StorageRow::from(storage);
        let name = if color {
            row.name.bold().to_string()
        } else {
            row.name.to_owned()
        };
        let backend = row.backend.label();
        let label = muted(backend, color);
        if table {
            write!(
                output,
                "{name}{:gap$}{label}{:padding$}",
                "",
                "",
                gap = name_width - row.name.len() + 2,
                padding = TYPE_WIDTH - backend.len() + 2,
            )?;
        } else {
            writeln!(output, "\n{name}  {label}")?;
            write!(output, "  ")?;
        }
        let indent = if table { indent } else { 2 };
        destination_lines(&mut output, &row.destination, indent, width, false)?;
        if let Some(details) = &row.details {
            write!(output, "{:indent$}", "")?;
            destination_lines(&mut output, details, indent, width, color)?;
        }
    }
    Ok(())
}

pub(crate) fn storage_result(
    mut output: impl Write,
    message: fmt::Arguments<'_>,
    storage: Option<&StorageRegistration>,
) -> io::Result<()> {
    if !interactive_output() {
        return writeln!(output, "{message}");
    }
    let color = !no_color();
    if color {
        writeln!(output, "{} {message}", "✓".with(Color::Green))?;
    } else {
        writeln!(output, "✓ {message}")?;
    }
    if let Some(storage) = storage {
        let row = StorageRow::from(storage);
        writeln!(
            output,
            "  {}  {}",
            muted(row.backend.label(), color),
            row.destination
        )?;
    }
    Ok(())
}

fn destination_lines(
    mut output: impl Write,
    text: &str,
    indent: usize,
    width: usize,
    dim: bool,
) -> io::Result<()> {
    let available = width.saturating_sub(indent).max(1);
    let mut start = 0;
    let mut cells = 0;
    let mut separator = None;
    if text.width() > available {
        for (index, character) in text.char_indices() {
            let next = character.width().unwrap_or(0);
            if cells > 0 && cells + next > available {
                let end = separator.take().unwrap_or(index);
                writeln!(output, "{}", muted(&text[start..end], dim))?;
                write!(output, "{:indent$}", "")?;
                start = end;
                cells = text[start..index].width();
            }
            cells += next;
            if cells >= available / 2 && matches!(character, '/' | '\\') {
                separator = Some(index + character.len_utf8());
            }
        }
    }
    writeln!(output, "{}", muted(&text[start..], dim))
}

fn muted(text: &str, color: bool) -> String {
    if color {
        text.dim().to_string()
    } else {
        text.to_owned()
    }
}

pub(crate) fn display_path(path: &Path) -> String {
    path.to_str()
        .map_or_else(|| format!("{:?}", path.as_os_str()), visible_text)
}

pub(crate) fn visible_text(text: &str) -> String {
    let mut visible = String::with_capacity(text.len());
    for character in text.chars() {
        if character.is_control() {
            visible.extend(character.escape_default());
        } else {
            visible.push(character);
        }
    }
    visible
}
pub(crate) mod backup;
mod operation;
pub(crate) use operation::size;
pub(crate) mod restore;
