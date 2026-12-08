//! Deadline-bounded publication of already-rendered output.
//!
//! Readiness alone cannot bound a blocking write: another writer may fill a
//! pipe after `poll` returns. Unix publication therefore temporarily enables
//! `O_NONBLOCK`, retries only within the existing deadline, and restores that
//! flag before returning. The flag belongs to the open file description and
//! is briefly visible to processes sharing an inherited descriptor; callers
//! must not concurrently change its blocking mode. Other status flags are
//! preserved, including changes made while this writer was active.
//!
//! Pipes, sockets and terminals have bounded waits. Regular-file output keeps
//! the same local-filesystem assumption as the bounded input/SQLite leaves:
//! `O_NONBLOCK` cannot cancel uninterruptible filesystem I/O. No fsync or
//! storage-durability claim is part of stdout publication.

use super::EntryClock;
use std::fmt;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OutputWriteKind {
    Deadline,
    Io,
    Unsupported,
}

/// Even a failure after the last byte leaves delivery unconfirmed. Callers
/// must neither mark an emission nor append a replacement document on error.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct OutputWriteError {
    pub kind: OutputWriteKind,
    pub bytes_written: usize,
}

impl fmt::Display for OutputWriteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let reason = match self.kind {
            OutputWriteKind::Deadline => "output deadline reached",
            OutputWriteKind::Io => "output I/O failed",
            OutputWriteKind::Unsupported => "bounded output is unavailable on this platform",
        };
        write!(
            f,
            "{reason} after {} bytes; delivery is unconfirmed",
            self.bytes_written
        )
    }
}

impl std::error::Error for OutputWriteError {}

/// Publish bytes before the total invocation deadline, including its output
/// reserve. This consumes one fixed window; progress never renews it.
#[cfg(unix)]
pub fn write_fd_before_expiry<F: std::os::fd::AsFd>(
    clock: &EntryClock,
    fd: F,
    bytes: &[u8],
) -> Result<usize, OutputWriteError> {
    use nix::errno::Errno;
    use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
    use nix::unistd::write;

    let mut written = 0;
    let failure = |kind, bytes_written| OutputWriteError {
        kind,
        bytes_written,
    };
    if bytes.is_empty() {
        return Ok(0);
    }
    if clock.remaining_until_expiry().as_millis() == 0 {
        return Err(failure(OutputWriteKind::Deadline, written));
    }
    let fd = fd.as_fd();
    let mut flags = NonblockingGuard::new(fd).map_err(|_| failure(OutputWriteKind::Io, written))?;
    let outcome = loop {
        if clock.remaining_until_expiry().as_millis() == 0 {
            break Err(failure(OutputWriteKind::Deadline, written));
        }
        match write(fd, &bytes[written..]) {
            Ok(0) => break Err(failure(OutputWriteKind::Io, written)),
            Ok(count) => {
                written += count;
                // A completed syscall is still subject to the total deadline.
                if clock.remaining_until_expiry().as_millis() == 0 {
                    break Err(failure(OutputWriteKind::Deadline, written));
                }
                if written == bytes.len() {
                    break Ok(written);
                }
            }
            Err(Errno::EINTR) => continue,
            Err(Errno::EAGAIN) => {
                let remaining = clock.remaining_until_expiry().as_millis();
                if remaining == 0 {
                    break Err(failure(OutputWriteKind::Deadline, written));
                }
                let timeout = PollTimeout::try_from(remaining.min(i32::MAX as u64) as i32)
                    .expect("bounded positive poll timeout");
                let mut ready = PollFd::new(fd, PollFlags::POLLOUT);
                match poll(std::slice::from_mut(&mut ready), timeout) {
                    Ok(0) => break Err(failure(OutputWriteKind::Deadline, written)),
                    Ok(_) => {
                        if ready.revents().is_some_and(|events| {
                            events.intersects(
                                PollFlags::POLLERR | PollFlags::POLLHUP | PollFlags::POLLNVAL,
                            )
                        }) {
                            break Err(failure(OutputWriteKind::Io, written));
                        }
                    }
                    Err(Errno::EINTR) => continue,
                    Err(_) => break Err(failure(OutputWriteKind::Io, written)),
                }
            }
            Err(_) => break Err(failure(OutputWriteKind::Io, written)),
        }
    };
    flags
        .restore()
        .map_err(|_| failure(OutputWriteKind::Io, written))?;
    if outcome.is_ok() && clock.remaining_until_expiry().as_millis() == 0 {
        return Err(failure(OutputWriteKind::Deadline, written));
    }
    outcome
}

#[cfg(unix)]
struct NonblockingGuard<'a> {
    fd: std::os::fd::BorrowedFd<'a>,
    changed: bool,
}

#[cfg(unix)]
impl<'a> NonblockingGuard<'a> {
    fn new(fd: std::os::fd::BorrowedFd<'a>) -> nix::Result<Self> {
        use nix::fcntl::{FcntlArg, OFlag, fcntl};
        let original = OFlag::from_bits_retain(fcntl(fd, FcntlArg::F_GETFL)?);
        let changed = !original.contains(OFlag::O_NONBLOCK);
        if changed {
            fcntl(fd, FcntlArg::F_SETFL(original | OFlag::O_NONBLOCK))?;
        }
        Ok(Self { fd, changed })
    }

    fn restore(&mut self) -> nix::Result<()> {
        use nix::fcntl::{FcntlArg, OFlag, fcntl};
        if self.changed {
            let current = OFlag::from_bits_retain(fcntl(self.fd, FcntlArg::F_GETFL)?);
            fcntl(self.fd, FcntlArg::F_SETFL(current & !OFlag::O_NONBLOCK))?;
            self.changed = false;
        }
        Ok(())
    }
}

#[cfg(unix)]
impl Drop for NonblockingGuard<'_> {
    fn drop(&mut self) {
        // Also restore during unwinding, or retry a failed explicit restore.
        let _ = self.restore();
    }
}

/// Write the complete rendered message directly to the descriptor, avoiding
/// an additional buffered flush that could block after the guarded write.
#[cfg(unix)]
pub fn write_stdout_before_expiry(
    clock: &EntryClock,
    bytes: &[u8],
) -> Result<usize, OutputWriteError> {
    let stdout = std::io::stdout();
    let _lock = stdout.lock();
    write_fd_before_expiry(clock, &stdout, bytes)
}

#[cfg(unix)]
pub fn write_stderr_before_expiry(
    clock: &EntryClock,
    bytes: &[u8],
) -> Result<usize, OutputWriteError> {
    let stderr = std::io::stderr();
    let _lock = stderr.lock();
    write_fd_before_expiry(clock, &stderr, bytes)
}

#[cfg(not(unix))]
pub fn write_stdout_before_expiry(
    _clock: &EntryClock,
    _bytes: &[u8],
) -> Result<usize, OutputWriteError> {
    Err(OutputWriteError {
        kind: OutputWriteKind::Unsupported,
        bytes_written: 0,
    })
}

#[cfg(not(unix))]
pub fn write_stderr_before_expiry(
    _clock: &EntryClock,
    _bytes: &[u8],
) -> Result<usize, OutputWriteError> {
    Err(OutputWriteError {
        kind: OutputWriteKind::Unsupported,
        bytes_written: 0,
    })
}
