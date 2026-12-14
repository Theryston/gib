mod components;
pub(crate) mod log;
mod pointer;
pub(crate) mod restore;
mod snapshot_directory;
pub(crate) mod storage;
mod theme;

use std::io;
use std::time::Duration;

use crossterm::cursor::Show;
use crossterm::event::{
    self, DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
    Event, KeyCode, KeyEventKind, KeyModifiers,
};
use crossterm::execute;
use ratatui::Frame;

trait Screen {
    fn draw(&mut self, frame: &mut Frame<'_>);
    fn handle(&mut self, event: Event) -> bool;
    fn tick(&mut self) -> bool;

    fn interrupt(&mut self) -> bool {
        false
    }

    fn poll_interval(&self) -> Duration {
        Duration::from_millis(120)
    }
}

fn run(screen: &mut impl Screen) -> io::Result<()> {
    let _session = TerminalCleanup;
    let mut terminal = ratatui::try_init()?;
    execute!(
        terminal.backend_mut(),
        EnableBracketedPaste,
        EnableMouseCapture
    )?;
    let mut redraw = true;

    loop {
        if redraw {
            terminal.draw(|frame| screen.draw(frame))?;
        }
        redraw = if event::poll(screen.poll_interval())? {
            let event = event::read()?;
            match event {
                Event::Key(key) if key.kind == KeyEventKind::Release => false,
                Event::Key(key)
                    if key.modifiers.contains(KeyModifiers::CONTROL)
                        && key.code == KeyCode::Char('c') =>
                {
                    if !screen.interrupt() {
                        return Ok(());
                    }
                    true
                }
                event => {
                    if !screen.handle(event) {
                        return Ok(());
                    }
                    true
                }
            }
        } else {
            false
        };
        redraw |= screen.tick();
    }
}

struct TerminalCleanup;

impl Drop for TerminalCleanup {
    fn drop(&mut self) {
        let _ = execute!(
            io::stdout(),
            DisableMouseCapture,
            DisableBracketedPaste,
            Show
        );
        ratatui::restore();
    }
}
