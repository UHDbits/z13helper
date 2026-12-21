//! Deadline-based sleeping: one `poll` helper, and the self-pipe that lets
//! producer threads interrupt the socket pump instead of it polling a timer.

use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

static WAKER: OnceLock<UnixStream> = OnceLock::new();

/// Install the process-wide write end. Returns the nonblocking read end for
/// the pump and a second writer for signal handlers.
pub fn install() -> io::Result<(UnixStream, UnixStream)> {
    let (reader, writer) = UnixStream::pair()?;
    reader.set_nonblocking(true)?;
    writer.set_nonblocking(true)?;
    let signal_writer = writer.try_clone()?;
    if WAKER.set(writer).is_err() {
        return Err(io::Error::other("wake pipe already installed"));
    }
    Ok((reader, signal_writer))
}

/// Wake the pump. A full pipe already holds a pending wake, and before
/// `install` there is no pump to wake.
pub fn notify() {
    if let Some(mut writer) = WAKER.get() {
        let _ = writer.write(&[1]);
    }
}

pub fn readable(source: &impl AsRawFd) -> libc::pollfd {
    libc::pollfd {
        fd: source.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    }
}

/// Sleep until an entry of `fds` is ready or `deadline` passes; `None` sleeps
/// indefinitely. It may also return early, so callers re-check every source.
pub fn poll(fds: &mut [libc::pollfd], deadline: Option<Instant>) {
    let millis = deadline.map_or(-1, |deadline| {
        let remaining = deadline.saturating_duration_since(Instant::now());
        // Round up so a near deadline is not polled repeatedly with zero.
        remaining.as_micros().div_ceil(1_000).min(i32::MAX as u128) as i32
    });
    // SAFETY: `fds` is an exclusively borrowed slice of initialized pollfd
    // entries. A descriptor closed meanwhile is reported, not dereferenced.
    if unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, millis) } < 0 {
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            tracing::warn!(%error, "poll failed");
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

/// Discard pending wake bytes; the pump re-checks every source afterwards.
pub fn drain(mut reader: &UnixStream) {
    let mut buffer = [0_u8; 64];
    while matches!(reader.read(&mut buffer), Ok(read) if read > 0) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notify_wakes_the_reader_and_drain_clears_it() {
        let (reader, _signal) = install().unwrap();
        notify();
        notify();
        let mut byte = [0_u8; 1];
        assert_eq!((&reader).read(&mut byte).unwrap(), 1);
        drain(&reader);
        assert_eq!(
            (&reader).read(&mut byte).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        assert!(install().is_err());
    }

    #[test]
    fn poll_sleeps_until_its_deadline_or_a_ready_source() {
        let (reader, mut writer) = UnixStream::pair().unwrap();
        let mut fds = [readable(&reader)];
        let started = Instant::now();
        poll(&mut fds, Some(started + Duration::from_millis(60)));
        assert!(started.elapsed() >= Duration::from_millis(60));
        assert_eq!(fds[0].revents, 0);

        writer.write_all(&[1]).unwrap();
        poll(&mut fds, None);
        assert_ne!(fds[0].revents, 0);
        // A deadline in the past still reports ready sources.
        poll(&mut fds, Some(started));
        assert_ne!(fds[0].revents, 0);
    }
}
