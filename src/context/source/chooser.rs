//! Bounded source selection on the foreground controlling terminal.
//!
//! Only the ordinary CLI enables this boundary. It never reads source stdin,
//! changes terminal modes, chooses a default, or extends the invocation budget.
//! The inventory is frozen before it is shown; the chosen reader still checks
//! that the file belongs to the selected session before admitting its contents.

use super::{SessionChoices, SourceError, SourceSelection, SourceTarget};
use crate::runtime::EntryClock;
use asupersync::Cx;
use nix::unistd::{getpgrp, tcgetpgrp};
use std::fs::{File, OpenOptions};
use std::io::{self, IsTerminal, Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::time::Duration;

const PAGE_SIZE: usize = 16;
const LABEL_SCALARS: usize = 64;
const MAX_LINE_BYTES: usize = 32;
const MAX_INPUT_BYTES: usize = 4 * 1024;
const MAX_OUTPUT_BYTES: usize = 2 * 1024 * 1024;
const POLL_MS: u64 = 20;

fn checkpoint(cx: &Cx, clock: &EntryClock) -> Result<(), SourceError> {
    if cx.is_cancel_requested() {
        return Err(SourceError::SelectionCancelled);
    }
    clock
        .admit_new_work()
        .map_err(|_| SourceError::SelectionDeadline)?;
    Ok(())
}

fn in_foreground(terminal: &File) -> bool {
    tcgetpgrp(terminal).is_ok_and(|group| group == getpgrp())
}

fn open_terminal() -> Result<File, SourceError> {
    let terminal = OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(nix::libc::O_NOCTTY | nix::libc::O_NONBLOCK)
        .open("/dev/tty")
        .map_err(|_| SourceError::AmbiguousSession)?;
    if !terminal.is_terminal() || !in_foreground(&terminal) {
        return Err(SourceError::AmbiguousSession);
    }
    Ok(terminal)
}

async fn pause(cx: &Cx, clock: &EntryClock) -> Result<(), SourceError> {
    checkpoint(cx, clock)?;
    let delay = POLL_MS.min(clock.remaining_before_cleanup().as_millis());
    asupersync::time::sleep(asupersync::time::wall_now(), Duration::from_millis(delay)).await;
    checkpoint(cx, clock)
}

async fn write_before(
    terminal: &mut File,
    bytes: &[u8],
    total_written: &mut usize,
    cx: &Cx,
    clock: &EntryClock,
) -> Result<(), SourceError> {
    if total_written.saturating_add(bytes.len()) > MAX_OUTPUT_BYTES {
        return Err(SourceError::SelectionUnavailable);
    }
    let mut written = 0;
    while written < bytes.len() {
        checkpoint(cx, clock)?;
        if !in_foreground(terminal) {
            return Err(SourceError::SelectionUnavailable);
        }
        match terminal.write(&bytes[written..]) {
            Ok(0) => return Err(SourceError::SelectionUnavailable),
            Ok(count) => {
                written += count;
                *total_written += count;
            }
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                ) =>
            {
                pause(cx, clock).await?;
            }
            Err(_) => return Err(SourceError::SelectionUnavailable),
        }
    }
    checkpoint(cx, clock)
}

async fn read_line_before(
    terminal: &mut File,
    total_read: &mut usize,
    cx: &Cx,
    clock: &EntryClock,
) -> Result<Vec<u8>, SourceError> {
    let mut line = Vec::with_capacity(MAX_LINE_BYTES);
    let mut oversized = false;
    loop {
        checkpoint(cx, clock)?;
        if !in_foreground(terminal) {
            return Err(SourceError::SelectionUnavailable);
        }
        let mut byte = [0_u8; 1];
        match terminal.read(&mut byte) {
            Ok(0) => return Err(SourceError::SelectionCancelled),
            Ok(_) => {
                *total_read += 1;
                if *total_read > MAX_INPUT_BYTES {
                    return Err(SourceError::InvalidChoice);
                }
                match byte[0] {
                    b'\n' | b'\r' => {
                        // Consume the complete bounded answer. Leaving a long
                        // answer's suffix queued could turn it into another
                        // selection or hand it back to the caller's shell.
                        return Ok(if oversized { Vec::new() } else { line });
                    }
                    3 | 4 | 27 => return Err(SourceError::SelectionCancelled),
                    _ if line.len() == MAX_LINE_BYTES => {
                        oversized = true;
                    }
                    value => line.push(value),
                }
            }
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                ) =>
            {
                pause(cx, clock).await?;
            }
            Err(_) => return Err(SourceError::SelectionUnavailable),
        }
    }
}

#[derive(Debug, Eq, PartialEq)]
enum Answer {
    Select(usize),
    Next,
    Previous,
    Cancel,
    Invalid,
}

fn answer(line: &[u8], count: usize) -> Answer {
    let Ok(text) = std::str::from_utf8(line) else {
        return Answer::Invalid;
    };
    let text = text.trim();
    match text {
        "q" | "Q" | "quit" => Answer::Cancel,
        "n" | "N" => Answer::Next,
        "p" | "P" => Answer::Previous,
        "" => Answer::Invalid,
        _ if text.bytes().all(|byte| byte.is_ascii_digit()) => text
            .parse::<usize>()
            .ok()
            .filter(|index| (1..=count).contains(index))
            .map_or(Answer::Invalid, |index| Answer::Select(index - 1)),
        _ => Answer::Invalid,
    }
}

fn label(value: &str) -> String {
    let sanitized = crate::output::table::sanitize_terminal_text(value);
    let mut chars = sanitized.chars();
    let mut out: String = chars
        .by_ref()
        .take(LABEL_SCALARS)
        .map(|character| {
            if character.is_control()
                || matches!(
                    character,
                    '\u{061c}' | '\u{200e}' | '\u{200f}'
                        | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'
                )
            {
                '?'
            } else {
                character
            }
        })
        .collect();
    if chars.next().is_some() {
        out.push('…');
    }
    out
}

fn activity(timestamp: Option<i64>, now_unix_ms: u64) -> String {
    let Some(timestamp) = timestamp.and_then(|value| u64::try_from(value).ok()) else {
        return "recorded time unknown".into();
    };
    let Some(age_ms) = now_unix_ms.checked_sub(timestamp) else {
        return "recorded time in future".into();
    };
    let seconds = age_ms / 1_000;
    if seconds < 60 {
        format!("recorded {seconds}s ago")
    } else if seconds < 3_600 {
        format!("recorded {}m ago", seconds / 60)
    } else if seconds < 86_400 {
        format!("recorded {}h ago", seconds / 3_600)
    } else {
        format!("recorded {}d ago", seconds / 86_400)
    }
}

fn render_page(choices: &SessionChoices, page: usize, clock: &EntryClock) -> String {
    let count = choices.candidates().len();
    let page_count = count.div_ceil(PAGE_SIZE);
    let now = clock
        .entry_wall_clock_unix_ms()
        .saturating_add(clock.now().as_millis());
    let mut out = format!(
        "\nSelect a session in this exact workspace ({count} candidates).\n\
         Recorded activity does not prove a session is live.\n"
    );
    for (index, candidate) in choices
        .candidates()
        .iter()
        .enumerate()
        .skip(page * PAGE_SIZE)
        .take(PAGE_SIZE)
    {
        let session = candidate
            .identity
            .session
            .as_ref()
            .map_or("unknown", |session| session.as_str());
        let source = match &candidate.target {
            SourceTarget::CassSession(_) => "cass",
            _ => "Claude",
        };
        out.push_str(&format!(
            "  {}. {} [{source}; {}]",
            index + 1,
            label(session),
            activity(candidate.last_activity_unix_ms, now),
        ));
        if let Some(agent) = &candidate.identity.agent {
            out.push_str(&format!(" agent={}", label(agent.as_str())));
        }
        if let Some(branch) = &candidate.identity.branch {
            out.push_str(&format!(" branch={}", label(branch.as_str())));
        }
        out.push('\n');
    }
    out.push_str(&format!(
        "Page {}/{}. Enter 1-{count}, n/p for pages, or q to cancel.\n\
         Selection (no default; {} ms remaining): ",
        page + 1,
        page_count,
        clock.remaining_before_cleanup().as_millis(),
    ));
    out
}

/// The CLI opts in only for an unresolved discovery selection. Opening or
/// losing the foreground terminal never selects a conversation on its own.
pub(crate) async fn choose(
    mut choices: SessionChoices,
    cx: &Cx,
    clock: &EntryClock,
) -> Result<SourceSelection, SourceError> {
    checkpoint(cx, clock)?;
    let mut terminal = open_terminal()?;
    // Stable numbering is independent of filesystem enumeration and recency.
    choices.candidates.sort_by(|left, right| {
        (
            &left.identity.session,
            &left.identity.agent,
            &left.identity.branch,
        )
            .cmp(&(
                &right.identity.session,
                &right.identity.agent,
                &right.identity.branch,
            ))
    });
    let count = choices.candidates().len();
    if count < 2 {
        return Err(SourceError::InvalidInventory);
    }
    let mut page = 0;
    let mut written = 0;
    let mut read = 0;
    loop {
        let page_text = render_page(&choices, page, clock);
        write_before(&mut terminal, page_text.as_bytes(), &mut written, cx, clock).await?;
        let line = read_line_before(&mut terminal, &mut read, cx, clock).await?;
        match answer(&line, count) {
            Answer::Select(index) => {
                checkpoint(cx, clock)?;
                return choices.choose(index);
            }
            Answer::Cancel => return Err(SourceError::SelectionCancelled),
            Answer::Next => page = (page + 1).min((count - 1) / PAGE_SIZE),
            Answer::Previous => page = page.saturating_sub(1),
            Answer::Invalid => {
                write_before(
                    &mut terminal,
                    b"Choose a listed number, n, p, or q. Nothing is selected.\n",
                    &mut written,
                    cx,
                    clock,
                )
                .await?;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selection_requires_a_valid_explicit_number_and_has_no_default() {
        for line in [
            b"".as_slice(),
            b" ",
            b"0",
            b"3",
            b"-1",
            b"+1",
            b"1 2",
            b"99999999999999999999999999999999",
            b"\xff",
        ] {
            assert_eq!(answer(line, 2), Answer::Invalid);
        }
        assert_eq!(answer(b"1", 2), Answer::Select(0));
        assert_eq!(answer(b" 2 ", 2), Answer::Select(1));
        assert_eq!(answer(b"q", 2), Answer::Cancel);
        assert_eq!(answer(b"n", 2), Answer::Next);
        assert_eq!(answer(b"p", 2), Answer::Previous);
    }

    #[test]
    fn labels_are_bounded_and_cannot_control_the_terminal() {
        let text = "a\u{1b}[31m\n\u{202e}b";
        let visible = label(text);
        assert!(!visible.contains('\u{1b}'));
        assert!(!visible.contains('\n'));
        assert!(!visible.contains('\u{202e}'));
        assert_eq!(label(&"界".repeat(100)).chars().count(), LABEL_SCALARS + 1);
        assert_eq!(label("a-session"), "a-session");
    }

    #[test]
    fn recency_remains_descriptive_and_unknown_times_are_not_zero() {
        assert_eq!(activity(None, 60_000), "recorded time unknown");
        assert_eq!(activity(Some(-1), 60_000), "recorded time unknown");
        assert_eq!(activity(Some(90_000), 60_000), "recorded time in future");
        assert_eq!(activity(Some(0), 60_000), "recorded 1m ago");
    }

    #[test]
    fn cancellation_and_deadline_are_checked_before_terminal_access() {
        use crate::limits::DurationMillis;
        use crate::runtime::ProcessInvocation;
        let invocation = ProcessInvocation::enter().unwrap();
        let cx = invocation.request_cx().unwrap();
        let expired = EntryClock::capture_with(
            DurationMillis::new("test_total", 201, 3_000).unwrap(),
            DurationMillis::new("test_reserve", 200, 3_000).unwrap(),
        )
        .unwrap();
        while expired.admit_new_work().is_ok() {
            std::thread::yield_now();
        }
        assert_eq!(
            checkpoint(&cx, &expired),
            Err(SourceError::SelectionDeadline)
        );
        invocation.cancel_user(&cx);
        assert_eq!(
            checkpoint(&cx, &invocation.clock()),
            Err(SourceError::SelectionCancelled)
        );
        assert!(invocation.shutdown());
    }
}
