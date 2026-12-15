//! A standalone terminal model for capturing graphics anchors in stream order.
//!
//! Feed only the terminal bytes preceding each out-of-band graphics event, then
//! capture its anchor before feeding subsequent bytes. The owner must also apply
//! resizes in order and schedule synchronized-update timeouts; this model does
//! not read a PTY, track images, or send terminal replies.

use std::time::Instant;

use alacritty_terminal::event::VoidListener;
use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::term::{Config, Term};
use alacritty_terminal::vte::ansi::Processor;

use super::protocol::WinSize;

struct Size {
    cols: usize,
    rows: usize,
}

impl From<WinSize> for Size {
    fn from(size: WinSize) -> Self {
        Self {
            cols: usize::from(size.cols).max(1),
            rows: usize::from(size.rows).max(1),
        }
    }
}

impl Dimensions for Size {
    fn total_lines(&self) -> usize {
        self.rows
    }

    fn screen_lines(&self) -> usize {
        self.rows
    }

    fn columns(&self) -> usize {
        self.cols
    }
}

/// Alacritty grid and streaming parser, kept together across input chunks.
///
/// The history limit should match the terminal whose anchors will be compared.
pub struct GraphicsShadow {
    term: Term<VoidListener>,
    processor: Processor,
}

impl GraphicsShadow {
    pub fn new(size: WinSize, history_limit: usize) -> Self {
        let config = Config {
            scrolling_history: history_limit,
            ..Config::default()
        };
        Self {
            term: Term::new(config, &Size::from(size), VoidListener),
            processor: Processor::new(),
        }
    }

    pub fn feed(&mut self, bytes: &[u8]) {
        self.processor.advance(&mut self.term, bytes);
    }

    pub fn resize(&mut self, size: WinSize) {
        self.term.resize(Size::from(size));
    }

    /// History-relative position of the current screen top.
    pub fn screen_top(&self) -> i64 {
        self.term.grid().history_size() as i64
    }

    /// Deadline for the current synchronized update, if one is buffering.
    pub fn sync_deadline(&self) -> Option<Instant> {
        self.processor.sync_timeout().sync_timeout()
    }

    /// Flush a synchronized update, for example when its deadline expires.
    pub fn stop_sync(&mut self) {
        self.processor.stop_sync(&mut self.term);
    }

    /// Capture the active grid cursor as (history-relative row, column).
    ///
    /// Like the remote terminal's image anchor, apply any buffered synchronized
    /// prefix and restart buffering until its end marker or timeout.
    pub fn anchor(&mut self) -> (i64, usize) {
        if self.sync_deadline().is_some() {
            self.stop_sync();
            self.feed(b"\x1b[?2026h");
        }
        let grid = self.term.grid();
        let row = grid.history_size() as i64 - grid.display_offset() as i64
            + i64::from(grid.cursor.point.line.0);
        (row, grid.cursor.point.column.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn size(cols: u16, rows: u16) -> WinSize {
        WinSize {
            cols,
            rows,
            cell_w: 8,
            cell_h: 16,
        }
    }

    #[test]
    fn cursor_and_split_sequences() {
        let mut shadow = GraphicsShadow::new(size(20, 5), 100);
        shadow.feed(b"hello\x1b[3;");
        shadow.feed(b"7Hxy");
        assert_eq!(shadow.anchor(), (2, 8));
    }

    #[test]
    fn scrolling_counts_history() {
        let mut shadow = GraphicsShadow::new(size(20, 3), 100);
        shadow.feed(b"one\r\ntwo\r\nthree\r\nfour");
        assert_eq!(shadow.anchor(), (3, 4));
    }

    #[test]
    fn resize_updates_cursor_and_clamps_zero_dimensions() {
        let mut shadow = GraphicsShadow::new(size(20, 5), 100);
        shadow.feed(b"\x1b[5;15H");
        shadow.resize(size(8, 3));
        // Alacritty reflows the old screen into the narrower grid.
        assert_eq!(shadow.anchor(), (5, 6));
        shadow.resize(size(0, 0));
        assert_eq!(shadow.term.grid().screen_lines(), 1);
        assert_eq!(shadow.term.grid().columns(), 1);
    }

    #[test]
    fn alternate_screen_uses_its_own_cursor_and_history() {
        let mut shadow = GraphicsShadow::new(size(20, 3), 100);
        shadow.feed(b"one\r\ntwo\r\nthree\r\nfour");
        let primary = shadow.anchor();
        shadow.feed(b"\x1b[?1049h\x1b[2;6H");
        assert_eq!(shadow.anchor(), (1, 5));
        shadow.feed(b"\x1b[?1049l");
        assert_eq!(shadow.anchor(), primary);
    }

    #[test]
    fn synchronized_anchor_flushes_prefix_and_restarts_buffering() {
        let mut shadow = GraphicsShadow::new(size(20, 10), 100);
        shadow.feed(b"\x1b[?2026h\x1b[4;6H");
        assert_eq!(shadow.anchor(), (3, 5));
        assert!(shadow.sync_deadline().is_some());
        shadow.feed(b"\x1b[7;9H");
        assert_eq!(shadow.term.grid().cursor.point.line.0, 3);
        assert_eq!(shadow.anchor(), (6, 8));
        shadow.feed(b"\x1b[2;3H\x1b[?2026l");
        assert!(shadow.sync_deadline().is_none());
        assert_eq!(shadow.anchor(), (1, 2));
    }

    #[test]
    fn sync_timeout_flushes_without_restarting() {
        let mut shadow = GraphicsShadow::new(size(20, 10), 100);
        shadow.feed(b"\x1b[?2026h\x1b[4;6H");
        assert!(shadow.sync_deadline().is_some());
        shadow.stop_sync();
        assert!(shadow.sync_deadline().is_none());
        assert_eq!(shadow.anchor(), (3, 5));
    }
}
