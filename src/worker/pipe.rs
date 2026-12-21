#![forbid(unsafe_code)]

use std::io::{self, Read, Write};
use std::os::fd::{AsFd, BorrowedFd};
use std::time::{Duration, Instant};

use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::fs::{OFlags, fcntl_getfl, fcntl_setfl};
use rustix::io::Errno;

use super::{Downloads, MemoryMonitor, SUPERVISOR_TIMEOUT};

pub(super) fn nonblocking(fd: impl AsFd) -> io::Result<()> {
    let flags = fcntl_getfl(&fd)?;
    fcntl_setfl(fd, flags | OFlags::NONBLOCK)?;
    Ok(())
}

pub(super) fn timeout() -> io::Error {
    io::Error::new(io::ErrorKind::TimedOut, "Isolated worker timed out")
}

pub(super) fn wait_for_close(output: &impl AsFd) {
    // POLLHUP is reported even without a read interest. Bound the grace
    // period before the caller unconditionally kills and waits for the child.
    let deadline = Instant::now() + Duration::from_millis(250);
    let _ = poll_until(
        &mut [PollFd::new(output, PollFlags::empty())],
        Some(deadline),
    );
}

pub(super) fn poll_until(pipes: &mut [PollFd<'_>], wake: Option<Instant>) -> io::Result<bool> {
    let duration = wake.map(|time| time.saturating_duration_since(Instant::now()));
    let limit = duration
        .map(Timespec::try_from)
        .transpose()
        .map_err(io::Error::other)?;
    match poll(pipes, limit.as_ref()) {
        Ok(ready) => Ok(ready > 0),
        Err(Errno::INTR) => Ok(false),
        Err(error) => Err(error.into()),
    }
}

pub(super) struct Pipe<'a> {
    pub fd: BorrowedFd<'a>,
    pub deadline: Option<Instant>,
    pub memory: Option<&'a mut MemoryMonitor>,
    pub downloads: &'a mut Downloads,
}

impl<'a> Pipe<'a> {
    pub(super) fn launcher(fd: &'a impl AsFd, downloads: &'a mut Downloads, writing: bool) -> Self {
        Self {
            fd: fd.as_fd(),
            deadline: writing.then(|| Instant::now() + SUPERVISOR_TIMEOUT),
            memory: None,
            downloads,
        }
    }

    fn transfer(
        &mut self,
        events: PollFlags,
        mut attempt: impl FnMut(BorrowedFd<'_>) -> rustix::io::Result<usize>,
    ) -> io::Result<usize> {
        loop {
            let now = Instant::now();
            if self.deadline.is_some_and(|deadline| now >= deadline) {
                return Err(timeout());
            }
            let next_sample = if let Some(monitor) = &mut self.memory {
                monitor.sample(now)?;
                Some(monitor.next_sample)
            } else {
                None
            };
            let check = self.downloads.check(now);
            match attempt(self.fd) {
                Ok(n) => return Ok(n),
                Err(Errno::INTR) => continue,
                Err(Errno::AGAIN) => {
                    let wake = [self.deadline, next_sample, check]
                        .into_iter()
                        .flatten()
                        .min();
                    poll_until(&mut [PollFd::from_borrowed_fd(self.fd, events)], wake)?;
                }
                Err(error) => return Err(error.into()),
            }
        }
    }
}

impl Read for Pipe<'_> {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        self.transfer(PollFlags::IN, |fd| rustix::io::read(fd, &mut *bytes))
    }
}

impl Write for Pipe<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.transfer(PollFlags::OUT, |fd| rustix::io::write(fd, bytes))
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
