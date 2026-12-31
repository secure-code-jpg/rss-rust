#![forbid(unsafe_code)]

mod downloads;
mod pipe;

use std::io::{self, Read, Write};
use std::os::fd::AsFd;
use std::path::PathBuf;
use std::process::{Child, ChildStdout, Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use url::Url;

use crate::{feed, sandbox, store, xml};
use downloads::Downloads;
pub use downloads::MAX_ACTIVE;
use pipe::{Pipe, nonblocking, poll_until, timeout};

const MAX_FEED_REPLY: usize = 2 * 1024 * 1024;
// Bounded JSON metadata plus a NUL separator. Neither encoded URLs nor
// serialized JSON can contain a raw NUL. Feed bodies remain arbitrary bytes.
const MAX_VALIDATOR: usize = 768;
const MAX_DOWNLOAD: usize = 4 + store::MAX_URL + MAX_VALIDATOR + 1 + xml::MAX_BYTES;
const DOWNLOAD_UNCHANGED: u8 = 2;
const HAS_VALIDATOR: u8 = 4;
const DOWNLOAD_OK: u8 = 1;
const DOWNLOAD_ERROR: u8 = 0;
const MAX_FETCH_REQUEST: usize = store::MAX_URL + 2 + MAX_VALIDATOR;
const MAX_IMPORT_REQUEST: usize = xml::MAX_BYTES + 1;
const MAX_IMPORT_REPLY: usize = xml::MAX_BYTES;
const IMPORT_OPML: u8 = 2;
const ALLOW_LOCAL: u8 = 1;
const ALLOW_HTTP: u8 = 4;
const FETCH_ARTICLE: u8 = 8;
// START returns QUEUED or one completion. NEXT waits for a completion.
// A completion begins with a slot in 0..MAX_ACTIVE, never the QUEUED tag.
const START_FEED: u8 = 16;
const NEXT_FEED: u8 = 32;
const QUEUED: u8 = u8::MAX;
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
    Validated(feed::Feed, feed::Validator),
    Unchanged,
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
    let mut launcher = Client::start_role("--worker-launcher", &mut Downloads::default())?;
    sandbox::restrict_supervisor(launcher.child.id())?;
    let mut input = io::stdin().lock();
    let mut output = io::stdout().lock();
    write_message(&mut output, READY)?;

    while let Some(request) = read_message(&mut input, MAX_IMPORT_REQUEST)? {
        let reply_limit = match request[0] {
            IMPORT_OPML => MAX_IMPORT_REPLY,
            START_FEED | NEXT_FEED => MAX_FEED_REPLY + 1,
            _ => MAX_FEED_REPLY,
        };
        let response = launcher
            .request(
                &request,
                SUPERVISOR_TIMEOUT - Duration::from_secs(1),
                reply_limit,
            )
            .or_else(error_frame)?;
        write_message(&mut output, &response)?;
        if !launcher.is_usable() {
            break;
        }
    }
    Ok(())
}

pub fn serve_launcher() -> Result<()> {
    sandbox::restrict_launcher()?;
    let input = io::stdin();
    let output = io::stdout();
    nonblocking(&input)?;
    nonblocking(&output)?;
    let mut downloads = Downloads::default();
    write_message(Pipe::launcher(&output, &mut downloads, true), READY)?;

    while let Some(request) = read_message(
        Pipe::launcher(&input, &mut downloads, false),
        MAX_IMPORT_REQUEST,
    )? {
        let mut tag = None;
        let result = match request[0] {
            START_FEED | NEXT_FEED => downloads.command(&request).map(|(slot, body)| {
                tag = Some(slot);
                body
            }),
            _ if !downloads.is_empty() => Err(anyhow::anyhow!("Feed fetches still active")),
            IMPORT_OPML => Client::start_role("--opml-worker", &mut downloads)
                .and_then(|mut worker| worker.request(&request, WORKER_TIMEOUT, MAX_IMPORT_REPLY)),
            _ if request.len() <= MAX_FETCH_REQUEST => fetch_and_parse(&request),
            _ => Err(anyhow::anyhow!("Feed request is too large")),
        };
        let response = result.or_else(error_frame)?;
        write_message_parts(
            Pipe::launcher(&output, &mut downloads, true),
            &[tag.as_slice(), &response],
        )?;
    }
    Ok(())
}

fn fetch_and_parse(request: &[u8]) -> Result<Vec<u8>> {
    let deadline = Instant::now() + WORKER_TIMEOUT;
    let mut downloads = Downloads::default();
    let downloaded = Client::start_role("--fetch-worker", &mut downloads)?.exchange(
        request,
        deadline,
        MAX_DOWNLOAD,
        &mut downloads,
    )?;
    parse_download(
        downloaded,
        request[0] == FETCH_ARTICLE,
        deadline,
        &mut downloads,
    )
}

fn parse_download(
    mut downloaded: Vec<u8>,
    article: bool,
    deadline: Instant,
    downloads: &mut Downloads,
) -> Result<Vec<u8>> {
    // The launcher selects the offline parser mode from the original request.
    if !article && downloaded == [DOWNLOAD_UNCHANGED] {
        return Ok(serde_json::to_vec(&Reply::Unchanged)?);
    }
    let allowed = if article { 1 } else { 1 | HAS_VALIDATOR };
    if downloaded.first() == Some(&DOWNLOAD_OK) {
        ensure!(
            downloaded.len() >= 4 && downloaded[1] & !allowed == 0,
            "Invalid download header"
        );
        if article {
            downloaded[1] |= PARSE_ARTICLE;
        }
    }
    match downloaded.split_first() {
        Some((&DOWNLOAD_OK, payload)) if payload.len() >= 3 => {
            let mut parser = Client::start_role("--feed-parser", downloads)?;
            parser.send(payload, deadline, downloads)?;
            drop(downloaded);
            parser.receive(deadline, MAX_FEED_REPLY, downloads)
        }
        Some((&DOWNLOAD_ERROR, error)) if error.len() <= 384 => {
            bail!("{}", feed::clean_title(std::str::from_utf8(error)?))
        }
        _ => bail!("Download worker returned an invalid response"),
    }
}

fn decode_validator(bytes: &[u8]) -> Result<feed::Validator> {
    ensure!(bytes.len() <= MAX_VALIDATOR, "Oversized feed validator");
    let validator: feed::Validator = serde_json::from_slice(bytes)?;
    ensure!(validator.valid(), "Invalid feed validator");
    Ok(validator)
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
        ensure!(
            matches!(header[0] & !1, 0 | PARSE_ARTICLE | HAS_VALIDATOR),
            "Invalid download encoding"
        );
        let gzip = header[0] & 1 != 0;
        let length = usize::from(u16::from_be_bytes([header[1], header[2]]));
        ensure!(length <= store::MAX_URL, "Feed URL is too long");
        let (url, bytes) = frame[3..]
            .split_at_checked(length)
            .context("Missing feed URL")?;
        let url = store::feed_url(std::str::from_utf8(url)?)?;
        let (validator, bytes) = if header[0] & HAS_VALIDATOR != 0 {
            let mut parts = bytes.splitn(2, |b| *b == 0);
            let value = decode_validator(parts.next().context("Missing feed validator")?)?;
            (Some(value), parts.next().context("Missing feed body")?)
        } else {
            (None, bytes)
        };
        ensure!(
            bytes.len() <= xml::MAX_BYTES,
            "Feed exceeds the download limit"
        );
        if header[0] & PARSE_ARTICLE != 0 {
            ensure!(feed::full::eligible(&url), "Invalid article URL");
            feed::full::parse(bytes, gzip).map(Reply::Article)
        } else {
            let feed = feed::parse_download(bytes, &url, gzip)?;
            Ok(match validator {
                Some(value) => Reply::Validated(feed, value),
                None => Reply::Feed(feed),
            })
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
        let mut parts = address.splitn(2, |b| *b == 0);
        let address = parts.next().context("Missing feed address")?;
        ensure!(address.len() <= store::MAX_URL, "Invalid feed URL length");
        let validator = parts.next().map(decode_validator).transpose()?;
        let url = store::feed_url(std::str::from_utf8(address).context("Invalid request")?)?;
        if approval == FETCH_ARTICLE {
            ensure!(validator.is_none(), "Unexpected article validator");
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
            validator,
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
        Ok(None) => write_message(&mut output, &[DOWNLOAD_UNCHANGED])?,
        Ok(Some(downloaded)) => {
            let url = downloaded.url.as_str().as_bytes();
            ensure!(
                url.len() <= store::MAX_URL && downloaded.bytes.len() <= xml::MAX_BYTES,
                "Download reply is too large"
            );
            let [high, low] = u16::try_from(url.len())?.to_be_bytes();
            let mut header = [DOWNLOAD_OK, u8::from(downloaded.gzip), high, low];
            let mut metadata = Vec::new();
            if let Some(value) = downloaded.validator {
                header[1] |= HAS_VALIDATOR;
                serde_json::to_writer(&mut metadata, &value)?;
                ensure!(metadata.len() <= MAX_VALIDATOR, "Oversized feed validator");
                metadata.push(0);
            }
            write_message_parts(&mut output, &[&header, url, &metadata, &downloaded.bytes])?;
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
    output: ChildStdout,
    usable: bool,
    memory: Option<MemoryMonitor>,
}

impl Client {
    pub fn start() -> Result<Self> {
        Self::start_role("--fetch-supervisor", &mut Downloads::default())
    }

    fn start_role(role: &str, downloads: &mut Downloads) -> Result<Self> {
        let disposable = matches!(role, "--fetch-worker" | "--feed-parser" | "--opml-worker");
        let mut command = Command::new(std::env::current_exe()?);
        command
            .arg(role)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(if disposable {
                Stdio::inherit()
            } else {
                Stdio::null()
            })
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
        sandbox::prepare_child(&mut command);
        let mut child = command
            .spawn()
            .context("Starting the isolated fetch worker")?;
        let output = child.stdout.take().context("Missing worker output pipe")?;
        let mut client = Self {
            child,
            output,
            usable: true,
            memory: None,
        };
        nonblocking(
            client
                .child
                .stdin
                .as_ref()
                .context("Missing worker input pipe")?,
        )?;
        nonblocking(&client.output)?;
        ensure!(
            client.receive(
                Instant::now() + Duration::from_secs(3),
                READY.len(),
                downloads
            )? == READY,
            "Fetch worker did not report sandbox readiness"
        );
        if disposable {
            client.memory = Some(MemoryMonitor {
                status: PathBuf::from(format!("/proc/{}/status", client.child.id())),
                next_sample: Instant::now(),
            });
        }
        Ok(client)
    }

    pub fn process_id(&self) -> u32 {
        self.child.id()
    }

    pub fn is_usable(&self) -> bool {
        self.usable
    }

    fn decode_feed(reply: &[u8]) -> Result<feed::Update> {
        let (feed, validator) = match serde_json::from_slice::<Reply>(reply)
            .context("Invalid data from the fetch worker")?
        {
            Reply::Feed(feed) => (feed, None),
            Reply::Validated(feed, validator) if validator.valid() => (feed, Some(validator)),
            Reply::Unchanged => return Ok(feed::Update::Unchanged),
            Reply::Error(message) if message.len() <= 384 => {
                bail!("{}", feed::clean_title(&message))
            }
            _ => bail!("Fetch worker returned an unexpected response"),
        };
        feed.validate()
            .context("Fetch worker returned invalid data")?;
        Ok(feed::Update::Fresh(feed, validator))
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
                            && store::folder_name(&feed.folder) == feed.folder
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
        self.exchange(
            request,
            Instant::now() + timeout,
            max_reply,
            &mut Downloads::default(),
        )
    }

    fn exchange(
        &mut self,
        request: &[u8],
        deadline: Instant,
        max_reply: usize,
        downloads: &mut Downloads,
    ) -> Result<Vec<u8>> {
        ensure!(
            self.usable,
            "Worker service stopped. Restart Plain RSS to use it again."
        );
        let result = self
            .send(request, deadline, downloads)
            .and_then(|()| self.receive(deadline, max_reply, downloads));
        if result.is_err() {
            self.stop();
        }
        result
    }

    fn send(&mut self, request: &[u8], deadline: Instant, downloads: &mut Downloads) -> Result<()> {
        let writer = Pipe {
            fd: self
                .child
                .stdin
                .as_ref()
                .context("Missing worker input pipe")?
                .as_fd(),
            deadline: Some(deadline),
            memory: self.memory.as_mut(),
            downloads,
        };
        write_message(writer, request).context("Sending request to the isolated process")
    }

    fn receive(
        &mut self,
        deadline: Instant,
        maximum: usize,
        downloads: &mut Downloads,
    ) -> Result<Vec<u8>> {
        let source = Pipe {
            fd: self.output.as_fd(),
            deadline: Some(deadline),
            memory: self.memory.as_mut(),
            downloads,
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

pub struct FeedResult {
    pub slot: usize,
    pub result: Result<feed::Update>,
}

pub enum FeedRequest<'a> {
    Single(&'a store::Subscription, Option<&'a feed::Validator>),
    Start(usize, &'a store::Subscription, Option<&'a feed::Validator>),
    Next,
}

pub trait FeedSource {
    /// Only Start can return a queued acknowledgement or another slot's result.
    fn fetch(&mut self, request: FeedRequest<'_>) -> Result<Option<FeedResult>>;
    fn abort(&mut self);
}

fn feed_request(
    sub: &store::Subscription,
    slot: Option<usize>,
    validator: Option<&feed::Validator>,
) -> Result<Vec<u8>> {
    let url = sub.url.as_str().as_bytes();
    ensure!(url.len() <= store::MAX_URL, "Invalid feed URL length");
    let mut request = Vec::with_capacity(url.len() + 3);
    if let Some(slot) = slot {
        ensure!(slot < MAX_ACTIVE, "Invalid feed slot");
        request.extend_from_slice(&[START_FEED, u8::try_from(slot)?]);
    }
    request
        .push((u8::from(sub.local_access) * ALLOW_LOCAL) | (u8::from(sub.allow_http) * ALLOW_HTTP));
    request.extend_from_slice(url);
    if let Some(value) = validator {
        request.push(0);
        serde_json::to_writer(&mut request, value)?;
    }
    Ok(request)
}

impl FeedSource for Client {
    fn fetch(&mut self, request: FeedRequest<'_>) -> Result<Option<FeedResult>> {
        let reply = match request {
            FeedRequest::Single(sub, validator) => {
                let request = feed_request(sub, None, validator)?;
                let reply = self.request(&request, SUPERVISOR_TIMEOUT, MAX_FEED_REPLY)?;
                return Ok(Some(FeedResult {
                    slot: 0,
                    result: Self::decode_feed(&reply),
                }));
            }
            FeedRequest::Start(slot, sub, validator) => {
                let request = feed_request(sub, Some(slot), validator)?;
                let reply = self.request(&request, SUPERVISOR_TIMEOUT, MAX_FEED_REPLY + 1)?;
                if reply == [QUEUED] {
                    return Ok(None);
                }
                reply
            }
            FeedRequest::Next => {
                self.request(&[NEXT_FEED], SUPERVISOR_TIMEOUT, MAX_FEED_REPLY + 1)?
            }
        };
        let (&slot, data) = reply.split_first().context("Missing feed slot")?;
        ensure!(usize::from(slot) < MAX_ACTIVE, "Invalid feed slot");
        Ok(Some(FeedResult {
            slot: usize::from(slot),
            result: Self::decode_feed(data),
        }))
    }

    fn abort(&mut self) {
        self.stop();
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        // On orderly shutdown let the supervisor and launcher see EOF and
        // reap their own children first. Failed exchanges still stop at once.
        if self.usable && self.memory.is_none() {
            drop(self.child.stdin.take());
            pipe::wait_for_close(&self.output);
        }
        self.stop();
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
        self.usage().map(drop)
    }

    fn usage(&self) -> io::Result<u64> {
        let status = match std::fs::read_to_string(&self.status) {
            Ok(status) => status,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(0),
            Err(error) => return Err(error),
        };
        // Exited children can have a status entry without resident pages.
        let kib = |field: &str| {
            status
                .lines()
                .find_map(|line| line.strip_prefix(field))
                .and_then(|value| value.split_whitespace().next())
                .and_then(|value| value.parse::<u64>().ok())
        };
        let rss = kib("VmRSS:").unwrap_or(0);
        if rss > WORKER_RSS_LIMIT_KIB {
            return Err(io::Error::other(
                "Isolated worker exceeded its resident memory budget",
            ));
        }
        Ok(kib("RssAnon:").unwrap_or(rss))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_headers_can_be_split_but_not_truncated() -> io::Result<()> {
        let bytes = [0, 0, 0, 1, QUEUED];
        for split in 1..=4 {
            let (prefix, rest) = bytes.split_at(split);
            let mut input = prefix.chain(rest);
            assert_eq!(read_message(&mut input, 1)?, Some(vec![QUEUED]));
            assert_eq!(read_message(&mut input, 1)?, None);
            assert_eq!(
                read_message(prefix, 1).unwrap_err().kind(),
                io::ErrorKind::UnexpectedEof
            );
        }
        Ok(())
    }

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
