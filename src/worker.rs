use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::process::CommandExt;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use url::Url;

use crate::{feed, sandbox, store};

const MAX_REPLY: usize = 2 * 1024 * 1024;

#[derive(Debug, Deserialize, Serialize)]
enum Reply {
    Ready,
    Error(String),
    Feed(feed::Feed),
}

fn read_message(mut source: impl Read, maximum: usize) -> io::Result<Option<Vec<u8>>> {
    let mut length = [0; 4];
    loop {
        match source.read(&mut length[..1]) {
            Ok(0) => return Ok(None),
            Ok(_) => break,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        }
    }
    source.read_exact(&mut length[1..])?;
    let length = u32::from_be_bytes(length) as usize;
    if length == 0 || length > maximum {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Invalid fetch message size",
        ));
    }
    let mut data = vec![0; length];
    source.read_exact(&mut data)?;
    Ok(Some(data))
}

fn write_message(mut output: impl Write, bytes: &[u8]) -> io::Result<()> {
    output.write_all(&(bytes.len() as u32).to_be_bytes())?;
    output.write_all(bytes)?;
    output.flush()
}

pub fn serve() -> Result<()> {
    let dns = Arc::new(crate::dns::SystemDns::load());
    sandbox::restrict_worker()?;
    let mut input = io::stdin().lock();
    let mut output = io::stdout().lock();
    write_message(&mut output, &serde_json::to_vec(&Reply::Ready)?)?;

    while let Some(request) = read_message(&mut input, store::MAX_URL)? {
        let reply = match std::str::from_utf8(&request)
            .context("Invalid request")
            .and_then(store::feed_url)
            .and_then(|url| feed::fetch(&url, dns.clone()))
        {
            Ok(result) => Reply::Feed(result),
            Err(error) => Reply::Error(feed::clean_title(&format!("{error:#}"))),
        };
        let response = serde_json::to_vec(&reply)?;
        ensure!(response.len() <= MAX_REPLY, "Fetch reply is too large");
        write_message(&mut output, &response)?;
    }
    Ok(())
}

pub struct Client {
    child: Child,
    input: ChildStdin,
    output: ChildStdout,
    usable: bool,
}

impl Client {
    pub fn start() -> Result<Self> {
        let mut command = Command::new(std::env::current_exe()?);
        command
            .arg("--fetch-worker")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .env_clear();
        for name in ["LD_PRELOAD", "LD_LIBRARY_PATH"] {
            if let Some(value) = std::env::var_os(name) {
                command.env(name, value);
            }
        }
        let parent = std::process::id() as libc::pid_t;
        // SAFETY: the pre-exec hook makes only async-signal-safe syscalls.
        unsafe {
            command.pre_exec(move || {
                if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL, 0, 0, 0) != 0 {
                    return Err(io::Error::last_os_error());
                }
                if libc::getppid() != parent {
                    return Err(io::Error::from_raw_os_error(libc::ESRCH));
                }
                if libc::syscall(
                    libc::SYS_close_range,
                    3u32,
                    u32::MAX,
                    libc::CLOSE_RANGE_CLOEXEC,
                ) != 0
                {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let mut child = command
            .spawn()
            .context("Starting the isolated fetch worker")?;
        let input = child.stdin.take().context("Missing worker input pipe")?;
        let output = child.stdout.take().context("Missing worker output pipe")?;
        let mut client = Self {
            child,
            input,
            output,
            usable: true,
        };
        ensure!(
            matches!(client.receive(Duration::from_secs(3))?, Reply::Ready),
            "Fetch worker did not report sandbox readiness"
        );
        Ok(client)
    }

    pub fn is_usable(&self) -> bool {
        self.usable
    }

    pub fn fetch(&mut self, url: &Url) -> Result<feed::Feed> {
        ensure!(
            self.usable,
            "Fetch worker stopped. Restart Plain RSS to fetch again."
        );
        let result = write_message(&mut self.input, url.as_str().as_bytes())
            .context("Sending URL to the fetch worker")
            .and_then(|()| self.receive(Duration::from_secs(26)));
        match result {
            Ok(Reply::Feed(feed)) => {
                if let Err(error) = feed.validate() {
                    self.stop();
                    return Err(error).context("Fetch worker returned invalid data");
                }
                Ok(feed)
            }
            Ok(Reply::Error(message)) if message.len() <= 384 => {
                bail!("{}", feed::clean_title(&message))
            }
            Ok(_) => {
                self.stop();
                bail!("Fetch worker returned an unexpected response");
            }
            Err(error) => {
                self.stop();
                Err(error)
            }
        }
    }

    fn receive(&mut self, timeout: Duration) -> Result<Reply> {
        let source = TimedPipe {
            descriptor: self.output.as_raw_fd(),
            input: &mut self.output,
            deadline: Instant::now() + timeout,
        };
        let message = read_message(source, MAX_REPLY)
            .context("Reading the isolated fetch worker")?
            .context("Isolated fetch worker stopped")?;
        serde_json::from_slice(&message).context("Invalid response from the fetch worker")
    }

    fn stop(&mut self) {
        if self.usable {
            self.usable = false;
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        self.stop();
    }
}

struct TimedPipe<'a> {
    descriptor: libc::c_int,
    input: &'a mut ChildStdout,
    deadline: Instant,
}

impl Read for TimedPipe<'_> {
    fn read(&mut self, target: &mut [u8]) -> io::Result<usize> {
        let remaining = self.deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "Fetch worker timed out",
            ));
        }
        let mut poll = libc::pollfd {
            fd: self.descriptor,
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: poll points to a single live pollfd for the duration of the call.
        match unsafe { libc::poll(&mut poll, 1, remaining.as_millis() as libc::c_int + 1) } {
            -1 => Err(io::Error::last_os_error()),
            0 => Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "Fetch worker timed out",
            )),
            _ => self.input.read(target),
        }
    }
}
