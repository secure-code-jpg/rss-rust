use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use url::Url;

use crate::{feed, sandbox, store, xml};

const MAX_FEED_REPLY: usize = 2 * 1024 * 1024;
const MAX_DOWNLOAD: usize = 4 + store::MAX_URL + xml::MAX_BYTES;
const DOWNLOAD_OK: u8 = 1;
const DOWNLOAD_ERROR: u8 = 0;
const MAX_FETCH_REQUEST: usize = store::MAX_URL + 1;
const MAX_IMPORT_REQUEST: usize = xml::MAX_BYTES + 1;
const MAX_IMPORT_REPLY: usize = xml::MAX_BYTES;
const IMPORT_OPML: u8 = 2;
const ALLOW_LOCAL: u8 = 1;
const ALLOW_HTTP: u8 = 4;
const FETCH_ARTICLE: u8 = 8;
const PARSE_ARTICLE: u8 = 2;
const WORKER_TIMEOUT: Duration = Duration::from_secs(26);
const SUPERVISOR_TIMEOUT: Duration = Duration::from_secs(32);
const WORKER_RSS_LIMIT_KIB: u64 = 128 * 1024;
const MEMORY_SAMPLE_INTERVAL: Duration = Duration::from_millis(50);
const READY: &[u8] = b"\"Ready\"";

#[derive(Debug, Deserialize, Serialize)]
enum Reply {
    Ready,
    Error(String),
    Feed(feed::Feed),
    Article(feed::full::Content),
    Subscriptions(Vec<store::Subscription>),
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

fn write_message(output: impl Write, bytes: &[u8]) -> io::Result<()> {
    write_message_parts(output, &[bytes])
}

fn write_message_parts(mut output: impl Write, parts: &[&[u8]]) -> io::Result<()> {
    let length = parts
        .iter()
        .try_fold(0u32, |length, part| {
            length.checked_add(u32::try_from(part.len()).ok()?)
        })
        .ok_or_else(|| io::Error::other("Fetch message is too large"))?;
    output.write_all(&length.to_be_bytes())?;
    for part in parts {
        output.write_all(part)?;
    }
    output.flush()
}

fn error_frame(error: anyhow::Error) -> Result<Vec<u8>> {
    Ok(serde_json::to_vec(&Reply::Error(feed::clean_title(
        &format!("{error:#}"),
    )))?)
}

pub fn serve_supervisor() -> Result<()> {
    let mut launcher = Client::start_role("--worker-launcher")?;
    sandbox::restrict_supervisor(launcher.child.id())?;
    let mut input = io::stdin().lock();
    let mut output = io::stdout().lock();
    write_message(&mut output, READY)?;

    while let Some(request) = read_message(&mut input, MAX_IMPORT_REQUEST)? {
        let reply_limit = if request[0] == IMPORT_OPML {
            MAX_IMPORT_REPLY
        } else {
            MAX_FEED_REPLY
        };
        let response = match launcher.request(
            &request,
            SUPERVISOR_TIMEOUT - Duration::from_secs(1),
            reply_limit,
        ) {
            Ok(reply) => reply,
            Err(error) => error_frame(error)?,
        };
        write_message(&mut output, &response)?;
        if !launcher.is_usable() {
            break;
        }
    }
    Ok(())
}

pub fn serve_launcher() -> Result<()> {
    sandbox::restrict_launcher()?;
    let mut input = io::stdin().lock();
    let mut output = io::stdout().lock();
    write_message(&mut output, READY)?;

    while let Some(request) = read_message(&mut input, MAX_IMPORT_REQUEST)? {
        // This process only relays bounded frames. The disposable worker parses
        // feed data and has no access to the GUI's pipes or files.
        let result = if request[0] == IMPORT_OPML {
            Client::start_role("--opml-worker")
                .and_then(|mut worker| worker.request(&request, WORKER_TIMEOUT, MAX_IMPORT_REPLY))
        } else if request.len() <= MAX_FETCH_REQUEST {
            fetch_and_parse(&request)
        } else {
            Err(anyhow::anyhow!("Feed request is too large"))
        };
        let response = match result {
            Ok(frame) => frame,
            Err(error) => error_frame(error)?,
        };
        write_message(&mut output, &response)?;
    }
    Ok(())
}

fn fetch_and_parse(request: &[u8]) -> Result<Vec<u8>> {
    let deadline = Instant::now() + WORKER_TIMEOUT;
    let mut downloaded = Client::start_role("--fetch-worker")?.request(
        request,
        deadline.saturating_duration_since(Instant::now()),
        MAX_DOWNLOAD,
    )?;
    // The launcher selects the offline parser mode from the original request.
    // A downloader may only supply the gzip bit.
    if downloaded.first() == Some(&DOWNLOAD_OK) {
        ensure!(
            downloaded.len() >= 4 && downloaded[1] <= 1,
            "Invalid download header"
        );
        if request[0] == FETCH_ARTICLE {
            downloaded[1] |= PARSE_ARTICLE;
        }
    }
    match downloaded.split_first() {
        Some((&DOWNLOAD_OK, payload)) if payload.len() >= 3 => Client::start_role("--feed-parser")?
            .request(
                payload,
                deadline.saturating_duration_since(Instant::now()),
                MAX_FEED_REPLY,
            ),
        Some((&DOWNLOAD_ERROR, error)) if error.len() <= 384 => {
            bail!("{}", feed::clean_title(std::str::from_utf8(error)?))
        }
        _ => bail!("Download worker returned an invalid response"),
    }
}

pub fn serve_feed_parser() -> Result<()> {
    sandbox::restrict_worker()?;
    sandbox::restrict_parser_network()?;
    let mut input = io::stdin().lock();
    let mut output = io::stdout().lock();
    write_message(&mut output, READY)?;
    let Some(frame) = read_message(&mut input, MAX_DOWNLOAD - 1)? else {
        return Ok(());
    };
    let parsed = (|| {
        let header = frame.get(..3).context("Missing download header")?;
        ensure!(header[0] <= 3, "Invalid download encoding");
        let gzip = header[0] & 1 != 0;
        let length = usize::from(u16::from_be_bytes([header[1], header[2]]));
        ensure!(length <= store::MAX_URL, "Feed URL is too long");
        let (url, bytes) = frame[3..]
            .split_at_checked(length)
            .context("Missing feed URL")?;
        let url = store::feed_url(std::str::from_utf8(url)?)?;
        ensure!(
            bytes.len() <= xml::MAX_BYTES,
            "Feed exceeds the download limit"
        );
        if header[0] & PARSE_ARTICLE != 0 {
            ensure!(feed::full::eligible(&url), "Invalid article URL");
            feed::full::parse(bytes, gzip).map(Reply::Article)
        } else {
            feed::parse_download(bytes, &url, gzip).map(Reply::Feed)
        }
    })();
    drop(frame);
    let response = match parsed {
        Ok(reply) => serde_json::to_vec(&reply)?,
        Err(error) => error_frame(error)?,
    };
    ensure!(response.len() <= MAX_FEED_REPLY, "Fetch reply is too large");
    write_message(&mut output, &response)?;
    Ok(())
}

pub fn serve_worker() -> Result<()> {
    let network = feed::Network::load();
    sandbox::restrict_downloader()?;
    let mut input = io::stdin().lock();
    let mut output = io::stdout().lock();
    write_message(&mut output, READY)?;

    let Some(request) = read_message(&mut input, MAX_FETCH_REQUEST)? else {
        return Ok(());
    };
    let result = (|| {
        let (&approval, address) = request.split_first().context("Empty fetch request")?;
        let url = store::feed_url(std::str::from_utf8(address).context("Invalid request")?)?;
        if approval == FETCH_ARTICLE {
            return network.download(&url, feed::Target::Article);
        }
        ensure!(
            approval & !(ALLOW_LOCAL | ALLOW_HTTP) == 0,
            "Invalid fetch approval"
        );
        let allow_http = approval & ALLOW_HTTP != 0;
        let target = feed::Target::Feed {
            local_access: approval & ALLOW_LOCAL != 0,
            allow_http,
        };
        let result = network.download(&url, target);
        if feed::public_http_candidate(&url)
            && !allow_http
            && result
                .as_ref()
                .is_err_and(|error| !error.is::<crate::proxy::ProxyError>())
        {
            result.context(
                "HTTPS-first fetch failed. For HTTP-only feeds, use Allow HTTP for this feed",
            )
        } else {
            result
        }
    })();

    match result {
        Ok(downloaded) => {
            let url = downloaded.url.as_str().as_bytes();
            ensure!(
                url.len() <= store::MAX_URL && downloaded.bytes.len() <= xml::MAX_BYTES,
                "Download reply is too large"
            );
            let [high, low] = u16::try_from(url.len())?.to_be_bytes();
            let header = [DOWNLOAD_OK, u8::from(downloaded.gzip), high, low];
            write_message_parts(&mut output, &[&header, url, &downloaded.bytes])?;
        }
        Err(error) => {
            let message = feed::clean_title(&format!("{error:#}"));
            write_message_parts(&mut output, &[&[DOWNLOAD_ERROR], message.as_bytes()])?;
        }
    }
    Ok(())
}

pub fn serve_opml_worker() -> Result<()> {
    sandbox::restrict_worker()?;
    sandbox::restrict_parser_network()?;
    let mut input = io::stdin().lock();
    let mut output = io::stdout().lock();
    write_message(&mut output, READY)?;

    let Some(request) = read_message(&mut input, MAX_IMPORT_REQUEST)? else {
        return Ok(());
    };
    ensure!(request[0] == IMPORT_OPML, "Invalid OPML request");
    let response = match store::parse_opml(&request[1..]) {
        Ok(feeds) => serde_json::to_vec(&Reply::Subscriptions(feeds))?,
        Err(error) => error_frame(error)?,
    };
    ensure!(
        response.len() <= MAX_IMPORT_REPLY,
        "Import reply is too large"
    );
    write_message(&mut output, &response)?;
    Ok(())
}

pub struct Client {
    child: Child,
    input: ChildStdin,
    output: ChildStdout,
    usable: bool,
    monitor_memory: bool,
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
            .stderr(
                if matches!(role, "--fetch-worker" | "--feed-parser" | "--opml-worker") {
                    Stdio::inherit()
                } else {
                    Stdio::null()
                },
            )
            .env_clear();
        for name in ["LD_PRELOAD", "LD_LIBRARY_PATH"] {
            if let Some(value) = std::env::var_os(name) {
                command.env(name, value);
            }
        }
        if !matches!(role, "--opml-worker" | "--feed-parser") {
            for name in [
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
            monitor_memory: matches!(role, "--fetch-worker" | "--feed-parser" | "--opml-worker"),
        };
        let descriptor = client.input.as_raw_fd();
        // SAFETY: the pipe descriptor is owned by client and is valid for both calls.
        let nonblocking = unsafe {
            let flags = libc::fcntl(descriptor, libc::F_GETFL);
            flags >= 0 && libc::fcntl(descriptor, libc::F_SETFL, flags | libc::O_NONBLOCK) == 0
        };
        if !nonblocking {
            return Err(io::Error::last_os_error()).context("Configuring the worker input pipe");
        }
        ensure!(
            client.receive(Instant::now() + Duration::from_secs(3), READY.len(), None)? == READY,
            "Fetch worker did not report sandbox readiness"
        );
        Ok(client)
    }

    pub fn process_id(&self) -> u32 {
        self.child.id()
    }

    pub fn is_usable(&self) -> bool {
        self.usable
    }

    pub fn fetch(&mut self, url: &Url, local_access: bool, allow_http: bool) -> Result<feed::Feed> {
        let mut request = Vec::with_capacity(url.as_str().len() + 1);
        request.push((u8::from(local_access) * ALLOW_LOCAL) | (u8::from(allow_http) * ALLOW_HTTP));
        request.extend_from_slice(url.as_str().as_bytes());
        ensure!(
            request.len() <= MAX_FETCH_REQUEST,
            "Fetch request is too large"
        );
        let reply = self.request(&request, SUPERVISOR_TIMEOUT, MAX_FEED_REPLY)?;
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

    pub fn fetch_article(&mut self, url: &Url) -> Result<feed::full::Content> {
        ensure!(feed::full::eligible(url), "Invalid article URL");
        let mut request = vec![FETCH_ARTICLE];
        request.extend_from_slice(url.as_str().as_bytes());
        let reply = self.request(&request, SUPERVISOR_TIMEOUT, MAX_FEED_REPLY)?;
        match serde_json::from_slice::<Reply>(&reply)? {
            Reply::Article(content) => {
                content.validate()?;
                Ok(content)
            }
            Reply::Error(message) if message.len() <= 384 => {
                bail!("{}", feed::clean_title(&message))
            }
            _ => bail!("Unexpected article response"),
        }
    }

    pub fn import_opml(&mut self, bytes: &[u8]) -> Result<Vec<store::Subscription>> {
        ensure!(
            bytes.len() <= xml::MAX_BYTES,
            "Subscription file is too large"
        );
        let mut request = Vec::with_capacity(bytes.len() + 1);
        request.push(IMPORT_OPML);
        request.extend_from_slice(bytes);
        let reply = self.request(&request, SUPERVISOR_TIMEOUT, MAX_IMPORT_REPLY)?;
        match serde_json::from_slice::<Reply>(&reply)
            .context("Invalid data from the import worker")?
        {
            Reply::Subscriptions(feeds) => {
                ensure!(feeds.len() <= store::MAX_FEEDS, "Too many subscriptions");
                for feed in &feeds {
                    ensure!(
                        !feed.local_access
                            && !feed.allow_http
                            && store::feed_url(feed.url.as_str())? == feed.url
                            && feed::clean_title(&feed.title) == feed.title,
                        "Import worker returned an invalid subscription"
                    );
                }
                Ok(feeds)
            }
            Reply::Error(message) if message.len() <= 384 => {
                bail!("{}", feed::clean_title(&message))
            }
            _ => bail!("Import worker returned an unexpected response"),
        }
    }

    fn request(&mut self, request: &[u8], timeout: Duration, max_reply: usize) -> Result<Vec<u8>> {
        ensure!(
            self.usable,
            "Worker service stopped. Restart Plain RSS to use it again."
        );
        let deadline = Instant::now() + timeout;
        let mut memory = self.monitor_memory.then(|| MemoryMonitor {
            status: PathBuf::from(format!("/proc/{}/status", self.child.id())),
            next_sample: Instant::now(),
        });
        let writer = TimedWriter {
            output: &mut self.input,
            deadline,
            memory: memory.as_mut(),
        };
        let result = write_message(writer, request)
            .context("Sending request to the isolated process")
            .and_then(|()| self.receive(deadline, max_reply, memory.as_mut()));
        if result.is_err() {
            self.stop();
        }
        result
    }

    fn receive(
        &mut self,
        deadline: Instant,
        maximum: usize,
        memory: Option<&mut MemoryMonitor>,
    ) -> Result<Vec<u8>> {
        let source = TimedReader {
            input: &mut self.output,
            deadline,
            memory,
        };
        read_message(source, maximum)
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

struct TimedReader<'a> {
    input: &'a mut ChildStdout,
    deadline: Instant,
    memory: Option<&'a mut MemoryMonitor>,
}

impl Read for TimedReader<'_> {
    fn read(&mut self, target: &mut [u8]) -> io::Result<usize> {
        wait_for_pipe(
            self.input.as_raw_fd(),
            libc::POLLIN,
            self.deadline,
            self.memory.as_deref_mut(),
        )?;
        self.input.read(target)
    }
}

struct TimedWriter<'a> {
    output: &'a mut ChildStdin,
    deadline: Instant,
    memory: Option<&'a mut MemoryMonitor>,
}

impl Write for TimedWriter<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        loop {
            wait_for_pipe(
                self.output.as_raw_fd(),
                libc::POLLOUT,
                self.deadline,
                self.memory.as_deref_mut(),
            )?;
            match self.output.write(bytes) {
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => continue,
                result => return result,
            }
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        self.output.flush()
    }
}

struct MemoryMonitor {
    status: PathBuf,
    next_sample: Instant,
}

impl MemoryMonitor {
    fn sample(&mut self, now: Instant) -> io::Result<()> {
        if now < self.next_sample {
            return Ok(());
        }
        self.next_sample = now + MEMORY_SAMPLE_INTERVAL;
        let status = match std::fs::read_to_string(&self.status) {
            Ok(status) => status,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error),
        };
        // Exited children can have a status entry without resident pages.
        let rss = status
            .lines()
            .find_map(|line| line.strip_prefix("VmRSS:"))
            .and_then(|line| line.split_whitespace().next())
            .and_then(|value| value.parse::<u64>().ok());
        if rss.is_some_and(|rss| rss > WORKER_RSS_LIMIT_KIB) {
            return Err(io::Error::other(
                "Isolated worker exceeded its resident memory budget",
            ));
        }
        Ok(())
    }
}

fn wait_for_pipe(
    descriptor: libc::c_int,
    events: libc::c_short,
    deadline: Instant,
    mut memory: Option<&mut MemoryMonitor>,
) -> io::Result<()> {
    loop {
        let now = Instant::now();
        let mut remaining = deadline.saturating_duration_since(now);
        if remaining.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "Isolated worker timed out",
            ));
        }
        if let Some(monitor) = memory.as_deref_mut() {
            monitor.sample(now)?;
            remaining = remaining.min(monitor.next_sample.saturating_duration_since(now));
        }
        let mut poll = libc::pollfd {
            fd: descriptor,
            events,
            revents: 0,
        };
        // SAFETY: poll points to a single live pollfd for the duration of the call.
        match unsafe { libc::poll(&mut poll, 1, remaining.as_millis() as libc::c_int + 1) } {
            -1 => return Err(io::Error::last_os_error()),
            0 => continue,
            _ => return Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resident_memory_budget_rejects_an_over_budget_sample() -> io::Result<()> {
        let mut status = tempfile::NamedTempFile::new()?;
        writeln!(status, "VmRSS:\t{} kB", WORKER_RSS_LIMIT_KIB + 1)?;
        status.flush()?;
        let now = Instant::now();
        let mut monitor = MemoryMonitor {
            status: status.path().to_path_buf(),
            next_sample: now,
        };
        assert_eq!(
            monitor.sample(now).unwrap_err().to_string(),
            "Isolated worker exceeded its resident memory budget"
        );
        Ok(())
    }
}
