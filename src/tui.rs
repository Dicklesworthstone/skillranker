//! Optional FrankenTUI inspection and live ranking.
//!
//! The controlling terminal owns all input and rendering. Stdout is untouched
//! until the caller publishes the returned historical reference. Refreshes are
//! synchronous bounded local reads supplied by the caller: there is one active
//! refresh, no detached work, no provider requests, and no three-second limit on
//! the user's time spent inspecting the display. Explicit live sources use the
//! separately owned, cancellable ranking coordinator in [`live`].

pub mod live;

use crate::experiments::{ExperimentError, MIN_WATCH_INTERVAL_MS, TuiState, tui_session_document};
use asupersync::runtime::{RootDrainOutcome, RuntimeBuilder};
use asupersync::signal::{Signal, sighup, sigint, sigquit, sigterm};
use asupersync::{Budget, CancelKind, Cx};
use ftui_core::event::{Event, KeyCode, KeyEventKind};
use ftui_core::inline_mode::{InlineConfig, InlineRenderer, InlineStrategy};
use ftui_core::input_parser::InputParser;
use ftui_core::terminal_capabilities::TerminalCapabilities;
use ftui_core::text_width::grapheme_width;
use ftui_render::buffer::Buffer;
use ftui_render::cell::{Cell, CellContent};
use ftui_render::diff::BufferDiff;
use ftui_render::grapheme_pool::GraphemePool;
use ftui_render::presenter::Presenter;
use nix::errno::Errno;
use nix::poll::{PollFd, PollFlags, poll};
use nix::sys::termios::{SetArg, Termios, cfmakeraw, tcgetattr, tcsetattr};
use serde_json::Value;
use std::fs::{File, OpenOptions};
use std::future::Future;
use std::io::{self, IsTerminal, Read, Write};
use std::os::fd::AsFd;
use std::os::unix::fs::OpenOptionsExt;
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};
use unicode_segmentation::UnicodeSegmentation;

const POLL_MS: u16 = 50;
const MAX_COLUMNS: u16 = 512;
const FRAME_BUDGET: Duration = Duration::from_millis(200);

fn terminal_error(operation: &str) -> ExperimentError {
    // Neither terminal bytes nor historical content belong in I/O diagnostics.
    ExperimentError::InvalidInput(format!("controlling terminal {operation} failed"))
}

fn open_terminal() -> Result<File, ExperimentError> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(nix::libc::O_NOCTTY | nix::libc::O_NONBLOCK)
        .open("/dev/tty")
        .map_err(|_| ExperimentError::NonTty(
            "sr tui needs its own controlling terminal; use --keys for a bounded inspection script".into()
        ))?;
    if !file.is_terminal() {
        return Err(ExperimentError::NonTty("/dev/tty is not a terminal".into()));
    }
    Ok(file)
}

/// Refuse unavailable controlling-terminal input before any history read.
/// This probe does not change modes or require stdout to be a terminal.
pub fn validate_terminal() -> Result<(), ExperimentError> {
    open_terminal().map(|_| ())
}

/// Raw mode belongs to this freshly opened descriptor only. Restoration does
/// not wait for a terminal's output queue to drain.
struct TerminalGuard {
    file: File,
    original: Termios,
    restored: bool,
    last_height: u16,
}

impl TerminalGuard {
    fn open() -> Result<Self, ExperimentError> {
        let file = open_terminal()?;
        let original = tcgetattr(&file).map_err(|_| terminal_error("mode read"))?;
        let mut raw = original.clone();
        cfmakeraw(&mut raw);
        let terminal = Self {
            file,
            original,
            restored: false,
            last_height: 1,
        };
        // Arm restoration before changing modes, including on a failed ioctl.
        // Preserve a key typed during the bounded initial history read.
        tcsetattr(&terminal.file, SetArg::TCSANOW, &raw).map_err(|_| terminal_error("raw mode"))?;
        Ok(terminal)
    }

    fn dimensions(&mut self) -> Result<(u16, u16), ExperimentError> {
        let size =
            rustix::termios::tcgetwinsize(&self.file).map_err(|_| terminal_error("size read"))?;
        let width = size.ws_col.clamp(1, MAX_COLUMNS);
        let height = size.ws_row.max(1);
        self.last_height = height;
        Ok((width, height))
    }

    fn restore(&mut self) -> Result<(), ExperimentError> {
        if self.restored {
            return Ok(());
        }
        // Best-effort display cleanup cannot prevent the mandatory mode restore.
        // This fd is nonblocking; neither write nor flush can wait on a consumer.
        let display_cleanup = self.file.write_all(
            format!(
                "\x1b[?2026l\x1b[?25h\x1b[0m\x1b[{};1H\r\n",
                self.last_height
            )
            .as_bytes(),
        );
        tcsetattr(&self.file, SetArg::TCSANOW, &self.original)
            .map_err(|_| terminal_error("restoration"))?;
        self.restored = true;
        display_cleanup.map_err(|_| terminal_error("display restoration"))?;
        Ok(())
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = self.restore();
    }
}

/// The presenter must not block indefinitely on a full PTY output queue. All
/// writes for one frame share a deadline, including its flush and cleanup.
struct TerminalWriter<'a> {
    file: &'a mut File,
    cx: &'a Cx,
    deadline: Instant,
}

impl Write for TerminalWriter<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        loop {
            if self.cx.checkpoint().is_err() {
                // write_all retries Interrupted. Cancellation must terminate
                // the frame so terminal restoration can run.
                return Err(io::Error::other("inspection cancelled"));
            }
            if Instant::now() >= self.deadline {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "terminal output deadline",
                ));
            }
            match self.file.write(bytes) {
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    let mut fd = PollFd::new(self.file.as_fd(), PollFlags::POLLOUT);
                    match poll(std::slice::from_mut(&mut fd), POLL_MS) {
                        Ok(_) | Err(Errno::EINTR) => {}
                        Err(_) => return Err(io::Error::other("terminal output poll failed")),
                    }
                }
                result => return result,
            }
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn display_lines(state: &TuiState, max_rows: usize, rows: usize) -> Vec<String> {
    let mut lines = state.render_inline(max_rows);
    if let Some(footer) = lines.last_mut() {
        *footer = format!(
            "Keys: 1-5 select history  r reload  w watch={}  e evidence  q quit [gen={}]",
            if state.watch_enabled { "on" } else { "off" },
            state.active_generation,
        );
    }
    if lines.len() > rows {
        let footer = lines.pop().unwrap_or_default();
        lines.truncate(rows.saturating_sub(1));
        if rows > 0 {
            lines.push(footer);
        }
    }
    lines
}

/// FTUI's display-cell widths and grapheme pool preserve complete combining
/// sequences and wide glyphs; no byte or scalar truncation can split a glyph.
#[cfg(test)]
fn frame(state: &TuiState, max_rows: usize, width: u16, rows: u16) -> (Buffer, GraphemePool) {
    frame_lines(
        &display_lines(state, max_rows, usize::from(rows)),
        width,
        rows,
    )
}

fn frame_lines(lines: &[String], width: u16, rows: u16) -> (Buffer, GraphemePool) {
    let mut buffer = Buffer::new(width.max(1), rows.max(1));
    let mut pool = GraphemePool::new();
    for (y, line) in lines.iter().take(usize::from(rows)).enumerate() {
        let safe = crate::output::table::sanitize_terminal_text(line);
        let mut x = 0_usize;
        for grapheme in safe.graphemes(true) {
            let cells = grapheme_width(grapheme);
            if cells == 0 {
                continue;
            }
            if x + cells > usize::from(width) {
                break;
            }
            let id = pool.intern(grapheme, u8::try_from(cells).unwrap_or(u8::MAX));
            buffer.set(
                x as u16,
                y as u16,
                Cell::new(CellContent::from_grapheme(id)),
            );
            x += cells;
        }
    }
    (buffer, pool)
}

fn render(
    terminal: &mut TerminalGuard,
    cx: &Cx,
    state: &TuiState,
    max_rows: usize,
    size: (u16, u16),
) -> Result<(), ExperimentError> {
    let rows = (max_rows.clamp(3, 9) as u16).min(size.1.saturating_sub(1).max(1));
    render_lines(
        terminal,
        cx,
        &display_lines(state, max_rows, usize::from(rows)),
        max_rows,
        size,
    )
}

fn render_lines(
    terminal: &mut TerminalGuard,
    cx: &Cx,
    lines: &[String],
    max_rows: usize,
    size: (u16, u16),
) -> Result<(), ExperimentError> {
    let (columns, height) = size;
    // Leave the last column untouched so even terminals with unusual autowrap
    // rules cannot scroll a nine-row pane into the surrounding scrollback.
    let width = columns.saturating_sub(1).max(1);
    let rows = (max_rows.clamp(3, 9) as u16).min(height.saturating_sub(1).max(1));
    let (buffer, pool) = frame_lines(lines, width, rows);
    let mut writer = TerminalWriter {
        file: &mut terminal.file,
        cx,
        deadline: Instant::now() + FRAME_BUDGET,
    };
    writer
        .write_all(b"\x1b[?25l")
        .map_err(|_| terminal_error("cursor control"))?;
    let present = |writer: &mut TerminalWriter<'_>, offset: u16| -> io::Result<()> {
        let mut presenter = Presenter::new(writer, TerminalCapabilities::basic());
        presenter.set_viewport_offset_y(offset);
        presenter.present_with_pool(&buffer, &BufferDiff::full(width, rows), Some(&pool), None)?;
        presenter.flush()
    };
    if height > 1 {
        let config = InlineConfig::new(rows, height, columns)
            .with_strategy(InlineStrategy::OverlayRedraw)
            .with_sync_output(false);
        let mut inline = InlineRenderer::new(&mut writer, config);
        inline
            .present_ui(|writer, config| present(writer, config.ui_top_row() - 1))
            .map_err(|_| terminal_error("render"))?;
        inline
            .exit()
            .map_err(|_| terminal_error("render cleanup"))?;
    } else {
        present(&mut writer, 0).map_err(|_| terminal_error("render"))?;
    }
    Ok(())
}

fn take_signal(signals: &mut [Signal]) -> bool {
    let mut context = Context::from_waker(Waker::noop());
    signals.iter_mut().any(|signal| {
        matches!(
            std::pin::pin!(signal.recv()).poll(&mut context),
            Poll::Ready(Some(()))
        )
    })
}

fn reload(
    state: &mut TuiState,
    now_ms: u64,
    refresh: &mut impl FnMut() -> Result<TuiState, String>,
) {
    let generation = state.active_generation.saturating_add(1);
    let next = refresh().unwrap_or_else(|_| {
        let mut unavailable = TuiState::empty();
        unavailable.reason = "recorded-state-read-failed".into();
        unavailable.freshness = "unavailable".into();
        unavailable
    });
    let _ = state.apply_refreshed_state(generation, now_ms, next);
}

fn event_loop(
    terminal: &mut TerminalGuard,
    cx: &Cx,
    signals: &mut [Signal],
    state: &mut TuiState,
    max_rows: usize,
    refresh: &mut impl FnMut() -> Result<TuiState, String>,
) -> Result<(), ExperimentError> {
    let started = Instant::now();
    let mut parser = InputParser::new();
    let mut size = terminal.dimensions()?;
    let mut redraw = true;
    let mut last_input = Instant::now();
    state.last_refresh_ms = 0;
    loop {
        if take_signal(signals) {
            cx.cancel_with(CancelKind::User, Some("terminal inspection signal"));
        }
        cx.checkpoint().map_err(|_| ExperimentError::Cancelled)?;
        let now_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        let current_size = terminal.dimensions()?;
        if current_size != size {
            size = current_size;
            redraw = true;
        }
        if state.watch_enabled
            && now_ms.saturating_sub(state.last_refresh_ms) >= MIN_WATCH_INTERVAL_MS
        {
            reload(state, now_ms, refresh);
            redraw = true;
        }
        if redraw {
            render(terminal, cx, state, max_rows, size)?;
            redraw = false;
        }
        let mut fd = PollFd::new(terminal.file.as_fd(), PollFlags::POLLIN);
        match poll(std::slice::from_mut(&mut fd), POLL_MS) {
            Err(Errno::EINTR) => continue,
            Err(_) => return Err(terminal_error("input poll")),
            Ok(_) => {}
        }
        let flags = fd.revents().unwrap_or(PollFlags::empty());
        if flags.intersects(PollFlags::POLLERR | PollFlags::POLLHUP | PollFlags::POLLNVAL) {
            return Err(terminal_error("input disconnected"));
        }
        let mut events = Vec::new();
        if flags.contains(PollFlags::POLLIN) {
            let mut input = [0_u8; 4096];
            match terminal.file.read(&mut input) {
                Ok(0) => return Err(terminal_error("input closed")),
                Ok(count) => {
                    last_input = Instant::now();
                    parser.parse_into(&input[..count], &mut events);
                }
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                    ) => {}
                Err(_) => return Err(terminal_error("input read")),
            }
        } else if last_input.elapsed() >= Duration::from_millis(u64::from(POLL_MS))
            && let Some(event) = parser.timeout()
        {
            events.push(event);
        }
        let mut refresh_requested = false;
        for event in events {
            if let Event::Key(key) = event {
                if key.kind == KeyEventKind::Release {
                    continue;
                }
                if key.ctrl() && matches!(key.code, KeyCode::Char('c' | 'd')) {
                    cx.cancel_with(CancelKind::User, Some("terminal inspection key"));
                    return Err(ExperimentError::Cancelled);
                }
                if key.code == KeyCode::Escape {
                    return Ok(());
                }
                if let KeyCode::Char(ch) = key.code {
                    if ch == 'r' {
                        // Coalesce one read burst, including repeated key events.
                        refresh_requested = true;
                    } else {
                        if refresh_requested && ('1'..='5').contains(&ch) {
                            // Selection after an explicit reload belongs to the
                            // reloaded event, even in one input burst ("r1").
                            reload(state, now_ms, refresh);
                            refresh_requested = false;
                            if take_signal(signals) {
                                cx.cancel_with(
                                    CancelKind::User,
                                    Some("terminal inspection signal"),
                                );
                            }
                            cx.checkpoint().map_err(|_| ExperimentError::Cancelled)?;
                            render(terminal, cx, state, max_rows, size)?;
                        }
                        if state.handle_key(ch, now_ms) {
                            return Ok(());
                        }
                    }
                    redraw = true;
                }
            }
        }
        if refresh_requested {
            reload(state, now_ms, refresh);
            redraw = true;
        }
    }
}

/// Run a real interactive session. The callback must perform only a bounded
/// local read of the initially selected scope, with a fresh invocation clock.
pub fn run_interactive(
    mut initial: TuiState,
    max_rows: usize,
    mut refresh: impl FnMut() -> Result<TuiState, String>,
) -> Result<Value, ExperimentError> {
    if !(3..=9).contains(&max_rows) {
        return Err(ExperimentError::InvalidInput(
            "--rows must be from 3 to 9".into(),
        ));
    }
    initial.selected_skill = None;
    // Register cancellation before changing terminal modes. All streams are
    // owned here and polled, never spawned into detached tasks.
    let mut signals = [sigint(), sigterm(), sighup(), sigquit()]
        .into_iter()
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| terminal_error("signal registration"))?;
    let runtime = RuntimeBuilder::current_thread()
        .blocking_threads(0, 1)
        .build()
        .map_err(|_| terminal_error("runtime setup"))?;
    let cx = runtime.request_cx_with_budget(Budget::unlimited());
    let result = (|| {
        let mut terminal = TerminalGuard::open()?;
        let result = event_loop(
            &mut terminal,
            &cx,
            &mut signals,
            &mut initial,
            max_rows,
            &mut refresh,
        );
        terminal.restore()?;
        result?;
        Ok(tui_session_document(
            &initial,
            max_rows,
            "interactive-inspection",
            Some(true),
        ))
    })();
    cx.cancel_with(CancelKind::User, Some("terminal inspection complete"));
    let cleanup_started = Instant::now();
    let drained = runtime.drain_root_region(FRAME_BUDGET) == RootDrainOutcome::Quiescent;
    let stopped = runtime.shutdown_timeout(FRAME_BUDGET.saturating_sub(cleanup_started.elapsed()));
    if !drained || !stopped {
        return Err(terminal_error("runtime cleanup"));
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::experiments::TuiCandidateRow;

    #[test]
    fn cancelled_frame_write_does_not_request_write_all_retry() {
        let runtime = RuntimeBuilder::current_thread()
            .blocking_threads(0, 1)
            .build()
            .unwrap();
        let cx = runtime.request_cx_with_budget(Budget::unlimited());
        cx.cancel_with(CancelKind::User, Some("cancelled terminal frame test"));
        assert!(cx.checkpoint().is_err());
        let mut sink = OpenOptions::new().write(true).open("/dev/null").unwrap();
        let mut writer = TerminalWriter {
            file: &mut sink,
            cx: &cx,
            deadline: Instant::now() + FRAME_BUDGET,
        };
        // One write inspects the contract without entering write_all's retry
        // loop, so a regression fails instead of hanging the test process.
        let error = writer.write(b"cancelled frame").unwrap_err();
        assert_ne!(error.kind(), io::ErrorKind::Interrupted);
        assert_eq!(
            runtime.drain_root_region(FRAME_BUDGET),
            RootDrainOutcome::Quiescent
        );
        assert!(runtime.shutdown_timeout(FRAME_BUDGET));
    }

    #[test]
    fn frame_respects_display_cells_and_tiny_terminal_bounds() {
        let mut state = TuiState::empty();
        state.candidates.push(TuiCandidateRow {
            rank: 1,
            skill_id: "unicode".into(),
            invocation_name: Some("調査e\u{301}👩‍💻\u{1b}]0;bad\u{7}".into()),
            rank_score: None,
            fit: None,
            source: "test".into(),
            content_hash: None,
        });
        for width in [1, 2, 9, 24, 40] {
            for rows in [1, 2, 3, 9] {
                let (buffer, pool) = frame(&state, 9, width, rows);
                assert_eq!(buffer.width(), width);
                assert_eq!(buffer.height(), rows);
                for y in 0..rows {
                    for x in 0..width {
                        let cell = buffer.get(x, y).unwrap();
                        if let Some(id) = cell.content.grapheme_id() {
                            let text = pool.get(id).unwrap();
                            assert!(!text.chars().any(char::is_control));
                            assert!(usize::from(x) + grapheme_width(text) <= usize::from(width));
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn failed_refresh_discards_prior_candidates_and_selection() {
        let mut state = TuiState::empty();
        state.decision = "ranked".into();
        state.event_id = Some("old-event".into());
        state.candidates.push(TuiCandidateRow {
            rank: 1,
            skill_id: "old".into(),
            invocation_name: Some("old-skill".into()),
            content_hash: Some("a".repeat(64)),
            rank_score: Some(1.0),
            fit: Some(0.8),
            source: "test".into(),
        });
        assert!(state.handle_key('1', 1));
        state.watch_enabled = true;
        reload(&mut state, 5_000, &mut || Err("read failure".into()));
        assert_eq!(state.reason, "recorded-state-read-failed");
        assert!(state.candidates.is_empty());
        assert!(state.selected_skill.is_none());
        assert!(state.event_id.is_none());
        assert!(state.watch_enabled);
    }
}
