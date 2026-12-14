//! A ratatui `Backend` for the headless server.
//!
//! The server has no real terminal, so it can't use `CrosstermBackend` directly
//! (that queries the tty for its size). `VirtualBackend` delegates all drawing to
//! a `CrosstermBackend` writing into an in-memory buffer, but reports a
//! **fixed size** (the attached client's) and never queries a tty. The captured
//! escape bytes are shipped to the client, which writes them to its real terminal.

use std::io::{self, Write};
use std::sync::{Arc, Mutex};

use ratatui::backend::{Backend, CrosstermBackend, WindowSize};
use ratatui::buffer::Cell;
use ratatui::layout::{Position, Size};

/// A `Write` sink shared with `VirtualBackend` so we can drain what was rendered.
#[derive(Clone, Default)]
pub struct SharedBuf(Arc<Mutex<Vec<u8>>>);

impl SharedBuf {
    fn take(&self) -> Vec<u8> {
        // Recover from a poisoned lock rather than panicking — the buffer is
        // just bytes, so a previous panic can't have left it inconsistent.
        std::mem::take(&mut self.0.lock().unwrap_or_else(|e| e.into_inner()))
    }
}

impl Write for SharedBuf {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub struct VirtualBackend {
    inner: CrosstermBackend<SharedBuf>,
    buf: SharedBuf,
    size: Size,
    // What the client's terminal was last told about its cursor. ratatui
    // re-sends show/hide every frame; repeating it is noise on the wire and
    // can restart the cursor's blink. `None` = unknown, so the next one goes out.
    cursor_shown: Option<bool>,
    cursor_shape: Option<u8>,
}

impl VirtualBackend {
    pub fn new(cols: u16, rows: u16) -> Self {
        let buf = SharedBuf::default();
        VirtualBackend {
            inner: CrosstermBackend::new(buf.clone()),
            buf,
            size: Size::new(cols.max(1), rows.max(1)),
            cursor_shown: None,
            cursor_shape: None,
        }
    }

    pub fn set_size(&mut self, cols: u16, rows: u16) {
        self.size = Size::new(cols.max(1), rows.max(1));
    }

    /// DECSCUSR to the client, only when the shape changes. `0` hands the
    /// cursor back to the user's own terminal settings.
    pub fn set_cursor_shape(&mut self, shape: u8) {
        if self.cursor_shape != Some(shape) {
            let _ = write!(self.buf, "\x1b[{shape} q");
            self.cursor_shape = Some(shape);
        }
    }

    /// Drain and return everything rendered since the last call.
    pub fn take_output(&mut self) -> Vec<u8> {
        self.buf.take()
    }
}

impl Backend for VirtualBackend {
    fn draw<'a, I>(&mut self, content: I) -> io::Result<()>
    where
        I: Iterator<Item = (u16, u16, &'a Cell)>,
    {
        self.inner.draw(content)
    }

    fn hide_cursor(&mut self) -> io::Result<()> {
        if self.cursor_shown != Some(false) {
            self.inner.hide_cursor()?;
            self.cursor_shown = Some(false);
        }
        Ok(())
    }

    fn show_cursor(&mut self) -> io::Result<()> {
        if self.cursor_shown != Some(true) {
            self.inner.show_cursor()?;
            self.cursor_shown = Some(true);
        }
        Ok(())
    }

    fn get_cursor_position(&mut self) -> io::Result<Position> {
        // Never query a (non-existent) tty.
        Ok(Position::new(0, 0))
    }

    fn set_cursor_position<P: Into<Position>>(&mut self, position: P) -> io::Result<()> {
        self.inner.set_cursor_position(position)
    }

    fn clear(&mut self) -> io::Result<()> {
        // A clear means the client's screen is in an unknown state (fresh
        // attach, overlay closed): re-send the cursor state with the next frame.
        self.cursor_shown = None;
        self.cursor_shape = None;
        self.inner.clear()
    }

    fn size(&self) -> io::Result<Size> {
        Ok(self.size)
    }

    fn window_size(&mut self) -> io::Result<WindowSize> {
        Ok(WindowSize {
            columns_rows: self.size,
            pixels: Size::new(0, 0),
        })
    }

    fn flush(&mut self) -> io::Result<()> {
        Backend::flush(&mut self.inner)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cursor_state_is_sent_only_on_change() {
        let mut b = VirtualBackend::new(10, 5);
        b.show_cursor().unwrap();
        b.set_cursor_shape(0);
        assert_eq!(b.take_output(), b"\x1b[?25h\x1b[0 q");
        // Same state again: nothing on the wire.
        b.show_cursor().unwrap();
        b.set_cursor_shape(0);
        assert!(b.take_output().is_empty());
        // A change goes out.
        b.set_cursor_shape(6);
        b.hide_cursor().unwrap();
        assert_eq!(b.take_output(), b"\x1b[6 q\x1b[?25l");
        // A clear forgets everything, so the next frame re-sends it.
        b.clear().unwrap();
        b.take_output();
        b.hide_cursor().unwrap();
        b.set_cursor_shape(6);
        assert_eq!(b.take_output(), b"\x1b[?25l\x1b[6 q");
    }
}
