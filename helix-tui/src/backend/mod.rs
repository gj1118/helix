//! Provides interface for controlling the terminal

use std::io;

use crate::{buffer::Cell, terminal::Config};

use helix_view::{
    graphics::{CursorKind, Rect},
    theme::Color,
};

#[cfg(all(feature = "termina", not(windows)))]
mod termina;
#[cfg(all(feature = "termina", not(windows)))]
pub use self::termina::TerminaBackend;

#[cfg(all(feature = "termina", windows))]
mod crossterm;
#[cfg(all(feature = "termina", windows))]
pub use self::crossterm::CrosstermBackend;

mod test;
pub use self::test::TestBackend;

/// Representation of a terminal backend.
pub trait Backend {
    /// Claims the terminal for TUI use.
    fn claim(&mut self) -> Result<(), io::Error>;
    /// Update terminal configuration.
    fn reconfigure(&mut self, config: Config) -> Result<(), io::Error>;
    /// Restores the terminal to a normal state, undoes `claim`
    fn restore(&mut self) -> Result<(), io::Error>;
    /// What [`Backend::restore`] writes to the terminal (all of it but setting the terminal's
    /// mode back), for whatever gives the terminal back without the backend: a shell command
    /// the editor waits for. Empty for a backend that writes nothing.
    fn restore_sequence(&self) -> String {
        String::new()
    }
    /// What gives the terminal to a program while the editor's screen stays on it (a shell
    /// command the editor waits for): [`Backend::restore_sequence`] but the screen (the
    /// alternate one, and its background colour) kept. Empty for a backend that writes nothing.
    fn handover_sequence(&self) -> String {
        String::new()
    }
    /// Draws styled text to the terminal
    fn draw<'a, I>(&mut self, content: I) -> Result<(), io::Error>
    where
        I: Iterator<Item = (u16, u16, &'a Cell)>;
    /// Hides the cursor
    fn hide_cursor(&mut self) -> Result<(), io::Error>;
    /// Sets the cursor to the given shape
    fn show_cursor(&mut self, kind: CursorKind) -> Result<(), io::Error>;
    /// Sets the cursor to the given position
    fn set_cursor(&mut self, x: u16, y: u16) -> Result<(), io::Error>;
    /// Replaces the secondary cursors the terminal draws besides the main one, at the given
    /// zero-based `(x, y)` cells (kitty's multiple cursors protocol); an empty slice removes them.
    /// Backends without such a protocol ignore this.
    fn set_multiple_cursors(&mut self, _cursors: &[(u16, u16)]) -> Result<(), io::Error> {
        Ok(())
    }
    /// Clears the terminal
    fn clear(&mut self) -> Result<(), io::Error>;
    /// Begins a synchronized-output frame (if the terminal supports it), so the
    /// draw and cursor updates between `start_sync` and `end_sync` present as one
    /// frame instead of flickering.
    fn start_sync(&mut self) -> Result<(), io::Error>;
    /// Ends the synchronized-output frame opened by `start_sync`.
    fn end_sync(&mut self) -> Result<(), io::Error>;
    /// Gets the size of the terminal in cells
    fn size(&self) -> Result<Rect, io::Error>;
    /// Flushes the terminal buffer
    fn flush(&mut self) -> Result<(), io::Error>;
    fn supports_true_color(&self) -> bool;
    fn get_theme_mode(&self) -> Option<helix_view::theme::Mode>;
    fn set_background_color(&mut self, color: Option<Color>) -> io::Result<()>;
    /// Changes the mouse pointer shape (a CSS cursor name such as
    /// `col-resize`; empty restores the terminal's own pointer). Only
    /// terminals implementing the OSC 22 pointer shape sequence react to it;
    /// the default does nothing.
    fn set_pointer_shape(&mut self, _name: &str) -> io::Result<()> {
        Ok(())
    }
    /// Saves the terminal's window title on its title stack (`XTPUSHTITLE`), so that
    /// [`Backend::pop_title`] can bring it back. Terminals without a title stack ignore it; the
    /// default does nothing.
    fn push_title(&mut self) -> io::Result<()> {
        Ok(())
    }
    /// Sets the terminal's window title (OSC 2). The default does nothing.
    fn set_title(&mut self, _title: &str) -> io::Result<()> {
        Ok(())
    }
    /// Restores the window title saved by [`Backend::push_title`] (`XTPOPTITLE`). The default
    /// does nothing.
    fn pop_title(&mut self) -> io::Result<()> {
        Ok(())
    }
    /// Writes bytes for the terminal as they are (a graphics protocol), with the cursor at
    /// the given cell. The default does nothing.
    fn write_raw(&mut self, _x: u16, _y: u16, _bytes: &[u8]) -> io::Result<()> {
        Ok(())
    }
    /// The size of a cell in pixels, if the terminal reports it.
    fn cell_size(&self) -> Option<(u16, u16)> {
        None
    }
    /// Whether the terminal answered that it shows images with the kitty graphics protocol
    /// (asked when [`Config::query_kitty_graphics`](crate::terminal::Config)).
    fn supports_kitty_graphics(&self) -> bool {
        false
    }
}
