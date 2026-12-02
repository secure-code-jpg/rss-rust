use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::process::CommandExt;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use url::Url;

use crate::{feed, sandbox, store};

const MAX_REPLY: usize = 2 * 1024 * 1024;
const MAX_REQUEST: usize = store::MAX_URL + 1;
const WORKER_TIMEOUT: Duration = Duration::from_secs(26);
const SUPERVISOR_TIMEOUT: Duration = Duration::from_secs(32);
const READY: &[u8] = b"\"Ready\"";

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
    let length = u32::try_from(bytes.len()).map_err(io::Error::other)?;
    let mut frame = Vec::with_capacity(4 + bytes.len());
    frame.extend_from_slice(&length.to_be_bytes());
    frame.extend_from_slice(bytes);
    output.write_all(&frame)?;
    output.flush()
}

fn error_frame(error: anyhow::Error) -> Result<Vec<u8>> {
    Ok(serde_json::to_vec(&Reply::Error(feed::clean_title(
        &format!("{error:#}"),
    )))?)
}

pub fn serve_supervisor() -> Result<()> {
    let mut input = io::stdin().lock();
    let mut output = io::stdout().lock();
    write_message(&mut output, READY)?;

    while let Some(request) = read_message(&mut input, MAX_REQUEST)? {
        // This process only relays bounded frames. The disposable worker parses
        // feed data and has no access to the GUI's pipes or files.
        let result = Client::start_role("--fetch-worker")
            .and_then(|mut worker| worker.request(&request, WORKER_TIMEOUT));
        let response = match result {
            Ok(frame) => frame,
            Err(error) => error_frame(error)?,
        };
        write_message(&mut output, &response)?;
    }
    Ok(())
}

pub fn serve_worker() -> Result<()> {
    let network = feed::Network::load();
    sandbox::restrict_worker()?;
    let mut input = io::stdin().lock();
    let mut output = io::stdout().lock();
    write_message(&mut output, READY)?;

    let Some(request) = read_message(&mut input, MAX_REQUEST)? else {
        return Ok(());
    };
    let result = (|| {
        let (&approval, address) = request.split_first().context("Empty fetch request")?;
        ensure!(approval <= 1, "Invalid local approval");
        let url = store::feed_url(std::str::from_utf8(address).context("Invalid request")?)?;
        network.fetch(&url, approval == 1)
    })();

    let response = match result {
        Ok(feed) => serde_json::to_vec(&Reply::Feed(feed))?,
        Err(error) => error_frame(error)?,
    };
    ensure!(response.len() <= MAX_REPLY, "Fetch reply is too large");
    write_message(&mut output, &response)?;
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
        Self::start_role("--fetch-supervisor")
    }

    fn start_role(role: &str) -> Result<Self> {
        let mut command = Command::new(std::env::current_exe()?);
        command
            .arg(role)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .env_clear();
        for name in [
            "LD_PRELOAD",
            "LD_LIBRARY_PATH",
            "SSL_CERT_FILE",
            "HTTP_PROXY",
            "http_proxy",
            "HTTPS_PROXY",
            "https_proxy",
            "ALL_PROXY",
            "all_proxy",
            "NO_PROXY",
            "no_proxy",
        ] {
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
            client.receive(Duration::from_secs(3))? == READY,
            "Fetch worker did not report sandbox readiness"
        );
        Ok(client)
    }

    pub fn is_usable(&self) -> bool {
        self.usable
    }

    pub fn fetch(&mut self, url: &Url, local_access: bool) -> Result<feed::Feed> {
        let mut request = Vec::with_capacity(url.as_str().len() + 1);
        request.push(u8::from(local_access));
        request.extend_from_slice(url.as_str().as_bytes());
        let reply = self.request(&request, SUPERVISOR_TIMEOUT)?;
        match serde_json::from_slice::<Reply>(&reply)
            .context("Invalid data from the fetch worker")?
        {
            Reply::Feed(feed) => {
                feed.validate()
                    .context("Fetch worker returned invalid data")?;
                Ok(feed)
            }
            Reply::Error(message) if message.len() <= 384 => {
                bail!("{}", feed::clean_title(&message))
            }
            _ => bail!("Fetch worker returned an unexpected response"),
        }
    }

    fn request(&mut self, request: &[u8], timeout: Duration) -> Result<Vec<u8>> {
        ensure!(
            self.usable,
            "Fetch service stopped. Restart Plain RSS to fetch again."
        );
        ensure!(request.len() <= MAX_REQUEST, "Fetch request is too large");
        let result = write_message(&mut self.input, request)
            .context("Sending URL to the fetch process")
            .and_then(|()| self.receive(timeout));
        if result.is_err() {
            self.stop();
        }
        result
    }

    fn receive(&mut self, timeout: Duration) -> Result<Vec<u8>> {
        let source = TimedPipe {
            descriptor: self.output.as_raw_fd(),
            input: &mut self.output,
            deadline: Instant::now() + timeout,
        };
        read_message(source, MAX_REPLY)
            .context("Reading the isolated fetch process")?
            .context("Isolated fetch process stopped")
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
