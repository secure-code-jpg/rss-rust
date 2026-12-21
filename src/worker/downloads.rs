#![forbid(unsafe_code)]

use std::time::Instant;

use anyhow::{Context, Result, bail, ensure};
use rustix::event::{PollFd, PollFlags};

use super::{
    ALLOW_HTTP, ALLOW_LOCAL, Client, MAX_DOWNLOAD, MAX_FETCH_REQUEST, MEMORY_SAMPLE_INTERVAL,
    NEXT_FEED, QUEUED, START_FEED, WORKER_TIMEOUT, error_frame, parse_download, poll_until,
    timeout,
};

pub const MAX_ACTIVE: usize = 50;
// Shared executable/library pages appear in every worker's RSS. Charge private
// anonymous memory across waiting downloaders, in addition to the per-process
// RSS checks. One foreground download or parser has its own 128 MiB budget.
const MAX_WAITING_KIB: u64 = 384 * 1024;

#[derive(Default)]
pub(super) struct Downloads {
    jobs: Vec<Job>,
    next_check: Option<Instant>,
}

struct Job {
    slot: u8,
    deadline: Instant,
    // Keep a failure in its slot until the caller collects the result.
    worker: Result<Client>,
}

impl Downloads {
    pub(super) fn is_empty(&self) -> bool {
        self.jobs.is_empty()
    }

    fn start(&mut self, slot: u8, request: &[u8]) -> Result<()> {
        ensure!(
            usize::from(slot) < MAX_ACTIVE
                && self.jobs.len() < MAX_ACTIVE
                && !self.jobs.iter().any(|job| job.slot == slot),
            "Invalid or occupied fetch slot"
        );
        ensure!(
            (2..=MAX_FETCH_REQUEST).contains(&request.len())
                && request[0] & !(ALLOW_LOCAL | ALLOW_HTTP) == 0,
            "Invalid batch feed request"
        );
        let deadline = Instant::now() + WORKER_TIMEOUT;
        let worker = Client::start_role("--fetch-worker", self).and_then(|mut worker| {
            worker.send(request, deadline, self)?;
            // One request per disposable process. Keeping just the reply pipe
            // leaves room to start the parser under the launcher's 64-fd limit.
            drop(worker.child.stdin.take());
            Ok(worker)
        });
        self.jobs.push(Job {
            slot,
            deadline,
            worker,
        });
        self.next_check
            .get_or_insert_with(|| Instant::now() + MEMORY_SAMPLE_INTERVAL);
        Ok(())
    }

    // Also called during startup, parser I/O and waits for the next command.
    // A slow foreground operation must not suspend the other workers' limits.
    pub(super) fn check(&mut self, now: Instant) -> Option<Instant> {
        if self.next_check.is_none_or(|next| now < next) {
            return self.next_check;
        }
        let mut remaining = MAX_WAITING_KIB;
        let mut next = None;
        for job in &mut self.jobs {
            let Ok(worker) = &mut job.worker else {
                continue;
            };
            let check = (|| -> Result<()> {
                if now >= job.deadline {
                    return Err(timeout().into());
                }
                let monitor = worker.memory.as_ref().context("Missing worker monitor")?;
                remaining = remaining
                    .checked_sub(monitor.usage()?)
                    .context("Concurrent downloads exceeded their memory budget")?;
                Ok(())
            })();
            if let Err(error) = check {
                // Dropping the client kills and reaps this worker immediately.
                job.worker = Err(error);
            } else {
                next = Some(
                    next.unwrap_or(now + MEMORY_SAMPLE_INTERVAL)
                        .min(job.deadline),
                );
            }
        }
        self.next_check = next;
        next
    }

    fn ready(&mut self, wait: bool) -> Result<Option<usize>> {
        ensure!(!self.jobs.is_empty(), "No pending feed fetches");
        loop {
            let wake = self.check(Instant::now());
            // Reading just the first available pipe leaves all other bodies in
            // their bounded workers. Never queue a batch of 4 MiB frames here.
            let Ok(first) = &self.jobs[0].worker else {
                return Ok(Some(0));
            };
            let mut pipes: [_; MAX_ACTIVE] =
                std::array::from_fn(|_| PollFd::new(&first.output, PollFlags::IN));
            let pipes = &mut pipes[..self.jobs.len()];
            for (index, job) in self.jobs.iter().enumerate().skip(1) {
                let Ok(worker) = &job.worker else {
                    return Ok(Some(index));
                };
                pipes[index].set_fd(&worker.output);
            }
            let until = if wait { wake } else { Some(Instant::now()) };
            if poll_until(pipes, until)?
                && let Some(index) = pipes.iter().position(|pipe| !pipe.revents().is_empty())
            {
                return Ok(Some(index));
            }
            if !wait {
                return Ok(None);
            }
        }
    }

    // A start command can carry a completed reply back immediately. Only
    // wait when the caller has no more work to submit or all slots are full.
    pub(super) fn command(&mut self, request: &[u8]) -> Result<(u8, Vec<u8>)> {
        match request {
            [START_FEED, slot, feed @ ..] => self.start(*slot, feed)?,
            [NEXT_FEED] => (),
            _ => bail!("Invalid batch command"),
        }
        let Some(index) = self.ready(request[0] == NEXT_FEED)? else {
            return Ok((QUEUED, Vec::new()));
        };
        let job = self.jobs.remove(index);
        if self.jobs.is_empty() {
            self.next_check = None;
        }
        // The launcher alone associates the result with a slot. Neither
        // disposable process ever sees that tag or chooses the parser mode.
        let result = (|| {
            let mut worker = job.worker?;
            let frame = worker.receive(job.deadline, MAX_DOWNLOAD, self)?;
            drop(worker);
            parse_download(frame, false, job.deadline, self)
        })();
        Ok((job.slot, result.or_else(error_frame)?))
    }
}
