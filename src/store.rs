#![forbid(unsafe_code)]

use std::collections::{HashSet, VecDeque};
use std::fmt::Write as _;
use std::fs::{self, File};
use std::io::{self, BufWriter, Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, bail, ensure};
use quick_xml::events::{BytesDecl, BytesEnd, BytesStart, BytesText, Event};
use quick_xml::{Reader, Writer};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use url::Url;

use crate::articles::CachedFeed;
#[cfg(test)]
use crate::feed::Feed;
use crate::feed::{Update, Validator, clean_title, profile_feed_url};
use crate::{worker::Client, xml};

pub const MAX_FEEDS: usize = 1_000;
pub const MAX_FOLDER_CHARS: usize = 64;
pub const MAX_URL: usize = 2_048;
const MAX_OPML: u64 = xml::MAX_BYTES as u64;
const MAX_ARTICLE_FILE: u64 = 4 * 1024 * 1024;
pub(crate) const MAX_ARTICLE_CACHE: u64 = 64 * 1024 * 1024;

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Subscription {
    pub title: String,
    pub url: Url,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub folder: String,
    #[serde(default)]
    pub local_access: bool,
    #[serde(default)]
    pub allow_http: bool,
}

// A folder is a display label, never a path. Apply the same control and
// bidirectional character restrictions as feed titles.
pub fn folder_name(value: &str) -> String {
    let mut name = clean_title(value);
    if let Some((end, _)) = name.char_indices().nth(MAX_FOLDER_CHARS) {
        name.truncate(end);
        name.truncate(name.trim_end().len());
    }
    name
}

pub fn feed_url(value: &str) -> Result<Url> {
    let value = value.trim();
    ensure!(value.len() <= MAX_URL, "Feed URL is too long");
    let mut url = Url::parse(value).context("Enter a complete feed URL")?;
    ensure!(
        matches!(url.scheme(), "https" | "http") && url.host().is_some(),
        "Feed URLs must use HTTP or HTTPS"
    );
    ensure!(
        url.username().is_empty() && url.password().is_none(),
        "Feed URL contains credentials"
    );
    url.set_fragment(None);
    ensure!(url.as_str().len() <= MAX_URL, "Feed URL is too long");
    Ok(url)
}

pub fn read_opml_bytes(path: &Path) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    let mut file = File::options()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
        .context("opening subscription file")?;
    ensure!(
        file.metadata()?.is_file(),
        "Choose a regular subscription file"
    );
    Read::by_ref(&mut file)
        .take(MAX_OPML + 1)
        .read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() as u64 <= MAX_OPML,
        "Subscription file is too large"
    );
    Ok(bytes)
}

pub fn parse_opml(bytes: &[u8]) -> Result<Vec<Subscription>> {
    let text = xml::utf8(bytes).context("Decoding OPML XML")?;
    let mut reader = Reader::from_reader(text.as_bytes());
    reader.config_mut().check_comments = true;
    let mut stack: Vec<String> = Vec::new();
    let mut folders: Vec<(usize, String)> = Vec::new();
    let mut saw_root = false;
    let mut saw_body = false;
    let mut feeds = Vec::new();
    let mut seen = HashSet::new();

    loop {
        let event = reader.read_event().context("Malformed OPML")?;
        xml::check_declaration(&event, reader.buffer_position())?;
        match event {
            Event::Start(ref tag) | Event::Empty(ref tag) => {
                let name = tag.local_name();
                let name = name.as_ref();
                if stack.is_empty() {
                    ensure!(
                        !saw_root && name == "opml",
                        "Expected an OPML subscription list"
                    );
                    saw_root = true;
                }
                if stack.as_slice() == ["opml"] && name == "body" {
                    ensure!(!saw_body, "OPML contains more than one body");
                    saw_body = true;
                }
                let is_outline =
                    stack.get(1).is_some_and(|name| name == "body") && name == "outline";
                let mut url = None;
                let mut title = None;
                let mut text = None;
                for (index, attribute) in tag.attributes().enumerate() {
                    ensure!(
                        index < xml::MAX_ATTRIBUTES,
                        "Too many attributes on an OPML element"
                    );
                    let attribute = attribute?;
                    if is_outline {
                        let target = match attribute.key.as_ref() {
                            "xmlUrl" => &mut url,
                            "title" => &mut title,
                            "text" => &mut text,
                            _ => continue,
                        };
                        *target = Some(
                            attribute
                                .normalized_value(quick_xml::XmlVersion::Implicit1_0)?
                                .into_owned(),
                        );
                    }
                }
                if let Some(address) = url {
                    let url = feed_url(&address)
                        .and_then(profile_feed_url)
                        .with_context(|| format!("Invalid URL in outline {}", feeds.len() + 1))?;
                    if seen.insert(url.clone()) {
                        ensure!(
                            feeds.len() < MAX_FEEDS,
                            "OPML contains too many subscriptions"
                        );
                        let title = title
                            .filter(|value| !value.trim().is_empty())
                            .or_else(|| {
                                text.filter(|label| label != &address && label != url.as_str())
                            })
                            .unwrap_or_default();
                        feeds.push(Subscription {
                            title: clean_title(&title),
                            url,
                            folder: folders
                                .last()
                                .map(|(_, name)| name.clone())
                                .unwrap_or_default(),
                            local_access: false,
                            allow_http: false,
                        });
                    }
                } else if is_outline && matches!(event, Event::Start(_)) {
                    // The sidebar has one level. Use the closest named parent.
                    let label = title.filter(|v| !v.trim().is_empty()).or(text);
                    if let Some(label) = label {
                        let folder = folder_name(&label);
                        if !folder.is_empty() {
                            folders.push((stack.len(), folder));
                        }
                    }
                }
                if matches!(event, Event::Start(_)) {
                    ensure!(stack.len() < 64, "OPML nesting is too deep");
                    stack.push(name.to_owned());
                }
            }
            Event::End(_) => {
                ensure!(stack.pop().is_some(), "Unexpected closing tag in OPML");
                if folders
                    .last()
                    .is_some_and(|(depth, _)| *depth == stack.len())
                {
                    folders.pop();
                }
            }
            Event::DocType(_) => bail!("OPML document types are disabled"),
            Event::Text(text) if stack.is_empty() => {
                ensure!(
                    text.as_ref().bytes().all(|byte| byte.is_ascii_whitespace()),
                    "Text outside the OPML document"
                );
            }
            Event::CData(_) | Event::GeneralRef(_) if stack.is_empty() => {
                bail!("Content outside the OPML document")
            }
            Event::Eof => break,
            _ => {}
        }
    }

    ensure!(
        saw_root && saw_body && stack.is_empty(),
        "Incomplete OPML subscription list"
    );
    Ok(feeds)
}

pub fn export_opml(path: &Path, feeds: &[Subscription]) -> Result<()> {
    let mut bytes = Vec::new();
    write_opml(&mut bytes, feeds)?;
    ensure!(
        bytes.len() as u64 <= MAX_OPML,
        "Subscription export is too large"
    );

    let mut file = File::options()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .context("opening export file")?;
    let metadata = file.metadata()?;
    ensure!(metadata.is_file(), "Choose a regular file for export");
    ensure!(
        metadata.nlink() == 1,
        "Choose an export file without hard links"
    );
    if metadata.permissions().mode() & 0o077 != 0 {
        file.set_permissions(fs::Permissions::from_mode(0o600))
            .context("making the export readable by its owner only")?;
    }
    file.write_all(&bytes)?;
    file.set_len(bytes.len() as u64)?;
    file.sync_all().context("saving OPML export")
}

fn write_opml(output: impl Write, feeds: &[Subscription]) -> Result<()> {
    let mut writer = Writer::new_with_indent(output, b' ', 2);
    writer.write_event(Event::Decl(BytesDecl::new("1.0", Some("UTF-8"), None)))?;
    let opml = BytesStart::new("opml").with_attributes([("version", "2.0")]);
    writer.write_event(Event::Start(opml))?;
    writer.write_event(Event::Start(BytesStart::new("head")))?;
    writer
        .create_element("title")
        .write_text_content(BytesText::new("Plain RSS subscriptions"))?;
    writer.write_event(Event::End(BytesEnd::new("head")))?;
    writer.write_event(Event::Start(BytesStart::new("body")))?;
    // Emit a single outline per folder, retaining feed order inside each.
    let mut ordered: Vec<_> = feeds.iter().collect();
    ordered.sort_by_key(|feed| &feed.folder);
    let mut parent = "";
    for feed in ordered {
        if parent != feed.folder {
            if !parent.is_empty() {
                writer.write_event(Event::End(BytesEnd::new("outline")))?;
            }
            parent = &feed.folder;
            if !parent.is_empty() {
                let group = BytesStart::new("outline").with_attributes([("text", parent)]);
                writer.write_event(Event::Start(group))?;
            }
        }
        let url = profile_feed_url(feed.url.clone())?;
        let title = if feed.title.is_empty() {
            url.as_str()
        } else {
            &feed.title
        };
        let mut outline = BytesStart::new("outline").with_attributes([
            ("type", "rss"),
            ("text", title),
            ("xmlUrl", url.as_str()),
        ]);
        if !feed.title.is_empty() {
            outline.push_attribute(("title", feed.title.as_str()));
        }
        writer.write_event(Event::Empty(outline))?;
    }
    if !parent.is_empty() {
        writer.write_event(Event::End(BytesEnd::new("outline")))?;
    }
    writer.write_event(Event::End(BytesEnd::new("body")))?;
    writer.write_event(Event::End(BytesEnd::new("opml")))?;
    writer.into_inner().write_all(b"\n")?;
    Ok(())
}

fn write_subscriptions(file: &mut File, feeds: &[Subscription]) -> Result<()> {
    let mut writer = BufWriter::new(file);
    serde_json::to_writer(&mut writer, feeds)?;
    writer.flush()?;
    Ok(())
}

// Bind a destructive action to the regular file that was actually read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CacheStamp {
    device: u64,
    inode: u64,
    size: u64,
    changed: (i64, i64),
}

impl CacheStamp {
    fn new(meta: &fs::Metadata) -> Self {
        Self {
            device: meta.dev(),
            inode: meta.ino(),
            size: meta.len(),
            changed: (meta.ctime(), meta.ctime_nsec()),
        }
    }
}

#[derive(Debug)]
pub enum CacheError {
    Malformed(CacheStamp),
    Invalid(CacheStamp),
    Oversized(CacheStamp),
    UnsafeType,
    Permission,
    Filesystem(io::Error),
}

impl CacheError {
    pub fn damage(&self) -> Option<CacheStamp> {
        match self {
            Self::Malformed(file) | Self::Invalid(file) | Self::Oversized(file) => Some(*file),
            _ => None,
        }
    }
}

impl From<io::Error> for CacheError {
    fn from(error: io::Error) -> Self {
        match error.raw_os_error() {
            Some(libc::ELOOP | libc::ENXIO) => Self::UnsafeType,
            _ if error.kind() == io::ErrorKind::PermissionDenied => Self::Permission,
            _ => Self::Filesystem(error),
        }
    }
}

impl std::fmt::Display for CacheError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Malformed(_) => "The article cache is incomplete or malformed.",
            Self::Invalid(_) => "The cache contains invalid articles or history.",
            Self::Oversized(_) => "The article cache exceeds 4 MiB.",
            Self::UnsafeType => "The cache must be a regular file. Links and devices are blocked.",
            Self::Permission => "Permission denied while reading the article cache.",
            Self::Filesystem(error) => {
                return write!(f, "Could not read the article cache · {error}");
            }
        })
    }
}

impl std::error::Error for CacheError {}

#[derive(Clone)]
pub struct Store {
    directory: PathBuf,
    _lock: Arc<File>,
}

impl Store {
    pub fn open() -> Result<Self> {
        let directory = std::env::var_os("XDG_DATA_HOME")
            .filter(|value| Path::new(value).is_absolute())
            .map(PathBuf::from)
            .or_else(|| {
                std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/share"))
            })
            .context("No data directory is available")?
            .join("plain-rss");
        Self::open_in(directory)
    }

    pub(crate) fn open_in(directory: PathBuf) -> Result<Self> {
        fs::create_dir_all(directory.join("articles"))?;
        let lock = File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(directory.join("lock"))?;
        lock.try_lock()
            .context("Plain RSS is already open for this data directory")?;
        Ok(Self {
            directory,
            _lock: Arc::new(lock),
        })
    }

    pub fn subscriptions(&self, client: Option<&mut Client>) -> Result<Vec<Subscription>> {
        let path = self.directory.join("subscriptions.json");
        match File::open(path) {
            Ok(file) => {
                let mut bytes = Vec::new();
                file.take(MAX_OPML + 1).read_to_end(&mut bytes)?;
                ensure!(
                    bytes.len() as u64 <= MAX_OPML,
                    "Subscription list is too large"
                );
                let feeds: Vec<Subscription> = serde_json::from_slice(&bytes)?;
                ensure!(feeds.len() <= MAX_FEEDS, "Too many saved subscriptions");
                for feed in &feeds {
                    ensure!(
                        folder_name(&feed.folder) == feed.folder,
                        "Invalid saved folder name"
                    );
                    ensure!(
                        feed_url(feed.url.as_str())? == feed.url,
                        "Invalid saved feed URL"
                    );
                }
                Ok(feeds)
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                // Older releases stored subscriptions as OPML. No local approvals
                // can be inferred from those files.
                let legacy_path = self.directory.join("subscriptions.xml");
                if !legacy_path.try_exists()? {
                    return Ok(Vec::new());
                }
                client
                    .context("The isolated import service is required to read older subscriptions")?
                    .import_opml(&read_opml_bytes(&legacy_path)?)
            }
            Err(error) => Err(error.into()),
        }
    }

    pub fn save_subscriptions(&self, feeds: &[Subscription]) -> Result<()> {
        self.replace(&self.directory.join("subscriptions.json"), |file| {
            write_subscriptions(file, feeds)?;
            ensure!(
                file.metadata()?.len() <= MAX_OPML,
                "Subscription list is too large"
            );
            Ok(())
        })
        .map(drop)
    }

    pub(crate) fn article_path(&self, url: &Url) -> PathBuf {
        let digest = Sha256::digest(url.as_str().as_bytes());
        let mut name = String::with_capacity(69);
        for byte in digest {
            write!(name, "{byte:02x}").expect("writing to a String cannot fail");
        }
        name.push_str(".json");
        self.directory.join("articles").join(name)
    }

    pub fn load_cache(&self, url: &Url) -> Result<CachedFeed, CacheError> {
        Self::read_cache(&self.article_path(url))
    }

    pub fn load_selection(
        &self,
        url: &Url,
    ) -> Result<(CachedFeed, Option<CacheStamp>), CacheError> {
        Ok(Self::read_cache_file(&self.article_path(url))?
            .map(|(feed, stamp)| (feed, Some(stamp)))
            .unwrap_or_default())
    }

    #[cfg(test)]
    pub fn save_cache(&self, url: &Url, feed: &CachedFeed) -> Result<()> {
        self.save_cache_with_evictions(url, feed, &mut None, |_| {})
    }

    pub fn save_cache_with_evictions(
        &self,
        url: &Url,
        feed: &CachedFeed,
        selected: &mut Option<CacheStamp>,
        evicted: impl FnMut(&Path),
    ) -> Result<()> {
        let path = self.article_path(url);
        // A selected feed was already decoded. Reject stale edits without
        // parsing the whole file on every mark-read or delete.
        let expected = if let Some(stamp) = *selected {
            Self::check_cache(&path, stamp)?;
            Some(stamp)
        } else {
            Self::read_cache_file(&path)?.map(|(_, stamp)| stamp)
        };
        let data = cache_bytes(feed)?;
        let growing = expected.map_or(0, |stamp| stamp.size) < u64::try_from(data.len())?;
        let saved = if growing {
            self.cache_writer()?
                .save_cache_data(path, expected, &data, evicted)?
        } else {
            self.replace(&path, |file| Ok(file.write_all(&data)?))?
        };
        // The rename has committed. If stat fails, revalidate on the next edit.
        *selected = saved.metadata().ok().map(|meta| CacheStamp::new(&meta));
        Ok(())
    }

    fn read_cache(path: &Path) -> Result<CachedFeed, CacheError> {
        Ok(Self::read_cache_file(path)?
            .map(|(feed, _)| feed)
            .unwrap_or_default())
    }

    fn read_cache_file(path: &Path) -> Result<Option<(CachedFeed, CacheStamp)>, CacheError> {
        let mut file = match File::options()
            .read(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
            .open(path)
        {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        let metadata = file.metadata()?;
        if !metadata.is_file() {
            return Err(CacheError::UnsafeType);
        }
        let stamp = CacheStamp::new(&metadata);
        if stamp.size > MAX_ARTICLE_FILE {
            return Err(CacheError::Oversized(stamp));
        }
        let size = usize::try_from(stamp.size).map_err(io::Error::other)?;
        let mut bytes = vec![0; size];
        file.read_exact(&mut bytes)?;
        if CacheStamp::new(&file.metadata()?) != stamp {
            return Err(io::Error::other("Cache changed while reading").into());
        }
        let mut feed: CachedFeed =
            serde_json::from_slice(&bytes).map_err(|_| CacheError::Malformed(stamp))?;
        drop(bytes);
        feed.validate().map_err(|_| CacheError::Invalid(stamp))?;
        feed.migrate();
        Ok(Some((feed, stamp)))
    }

    // Retain only the condition and file identity for an in-flight request.
    pub fn condition(&self, url: &Url) -> Option<(Validator, CacheStamp)> {
        let (feed, stamp) = Self::read_cache_file(&self.article_path(url)).ok()??;
        Some((feed.validator?, stamp))
    }

    pub fn cache_writer(&self) -> Result<CacheWriter<'_>> {
        let mut files = Vec::new();
        let mut bytes = 0u64;
        for entry in fs::read_dir(self.directory.join("articles"))? {
            let entry = entry?;
            let path = entry.path();
            let is_cache_file = path
                .file_stem()
                .and_then(std::ffi::OsStr::to_str)
                .is_some_and(|stem| {
                    stem.len() == 64 && stem.bytes().all(|byte| byte.is_ascii_hexdigit())
                })
                && path.extension().is_some_and(|ext| ext == "json");
            if is_cache_file && entry.file_type()?.is_file() {
                let metadata = entry.metadata()?;
                bytes = bytes
                    .checked_add(metadata.len())
                    .context("Article cache size overflow")?;
                files.push((
                    metadata.modified().unwrap_or(std::time::UNIX_EPOCH),
                    path,
                    metadata.len(),
                ));
            }
        }
        files.sort_unstable_by_key(|(time, _, _)| *time);
        let files = files
            .into_iter()
            .map(|(_, path, size)| CacheFile::new(path, size))
            .collect();
        Ok(CacheWriter {
            store: self,
            files,
            bytes,
            needs_rescan: false,
            #[cfg(test)]
            inspections: 0,
        })
    }

    pub(crate) fn check_cache(path: &Path, expected: CacheStamp) -> Result<()> {
        let meta = fs::symlink_metadata(path)?;
        ensure!(
            meta.is_file() && CacheStamp::new(&meta) == expected,
            "The cache changed. Select the feed again."
        );
        Ok(())
    }

    fn remove_cache(&self, url: &Url, expected: CacheStamp) -> Result<()> {
        let path = self.article_path(url);
        Self::check_cache(&path, expected)?;
        fs::remove_file(path)?;
        Ok(())
    }

    pub fn reset_damaged_cache(&self, url: &Url, expected: CacheStamp) -> Result<()> {
        // Recheck after confirmation. A repaired, replaced or inaccessible file
        // must never be removed under an earlier diagnosis.
        match self.load_cache(url) {
            Err(error) if error.damage() == Some(expected) => self.remove_cache(url, expected),
            Err(error) => Err(error.into()),
            Ok(_) => bail!("The cache changed. Select the feed again."),
        }
    }

    // The subscription list is the commit point. A read or cleanup failure
    // leaves the file in place and undo will reconnect it without writing.
    pub fn remove_subscription(
        &self,
        url: &Url,
        remaining: &[Subscription],
    ) -> Result<RemovedCache> {
        let cache = Self::read_cache_file(&self.article_path(url));
        self.save_subscriptions(remaining)?;
        Ok(match cache {
            Ok(None) => RemovedCache::Missing,
            Ok(Some((cache, stamp))) => match self.remove_cache(url, stamp) {
                Ok(()) => RemovedCache::Saved(cache),
                Err(error) => RemovedCache::Retained(error),
            },
            Err(error) => RemovedCache::Retained(error.into()),
        })
    }

    pub fn restore_subscription(
        &self,
        url: &Url,
        cache: &RemovedCache,
        feeds: Option<&[Subscription]>,
        evicted: impl FnMut(&Path),
    ) -> Result<()> {
        // Only roll back a file we created. A retained or more recent cache
        // belongs to the user even if saving the subscription list fails.
        let mut created = None;
        if let RemovedCache::Saved(cache) = cache {
            let path = self.article_path(url);
            if Self::read_cache_file(&path)?.is_none() {
                let file = self.cache_writer()?.save_cache_data(
                    path,
                    None,
                    &cache_bytes(cache)?,
                    evicted,
                )?;
                created = Some(CacheStamp::new(&file.metadata().context(
                    "Restored cache retained because its identity could not be checked",
                )?));
            }
        }
        if let Some(feeds) = feeds
            && let Err(error) = self.save_subscriptions(feeds)
        {
            if let Some(stamp) = created {
                self.remove_cache(url, stamp)
                    .context("Subscription save failed and the restored cache was retained")?;
            }
            return Err(error);
        }
        Ok(())
    }

    fn replace(&self, path: &Path, write: impl FnOnce(&mut File) -> Result<()>) -> Result<File> {
        Ok(Self::prepare(path, write)?.persist(path)?)
    }

    fn prepare(
        path: &Path,
        write: impl FnOnce(&mut File) -> Result<()>,
    ) -> Result<tempfile::NamedTempFile> {
        let mut temp =
            tempfile::NamedTempFile::new_in(path.parent().context("Missing data directory")?)?;
        write(temp.as_file_mut())?;
        temp.as_file().sync_all()?;
        Ok(temp)
    }

    fn stage_cache(path: &Path, data: &[u8]) -> Result<(tempfile::NamedTempFile, CacheStamp)> {
        let temp = Self::prepare(path, |file| Ok(file.write_all(data)?))?;
        let stamp = CacheStamp::new(&temp.as_file().metadata()?);
        ensure!(
            stamp.size == u64::try_from(data.len())?,
            "Incomplete cache replacement"
        );
        Ok((temp, stamp))
    }
}

fn cache_bytes(feed: &CachedFeed) -> Result<Vec<u8>> {
    feed.validate()?;
    let data = serde_json::to_vec(feed)?;
    ensure!(
        u64::try_from(data.len())? <= MAX_ARTICLE_FILE,
        "Feed exceeds the article cache limit"
    );
    Ok(data)
}

pub enum RemovedCache {
    Missing,
    Saved(CachedFeed),
    Retained(anyhow::Error),
}

struct CacheFile {
    path: PathBuf,
    size: u64,
    // This exact version has no safely reclaimable bytes. It still counts
    // against the budget and keeps its place in oldest-first order.
    protected: Option<CacheStamp>,
}

impl CacheFile {
    fn new(path: PathBuf, size: u64) -> Self {
        Self {
            path,
            size,
            protected: None,
        }
    }
}

pub struct CacheWriter<'a> {
    store: &'a Store,
    files: VecDeque<CacheFile>,
    bytes: u64,
    needs_rescan: bool,
    #[cfg(test)]
    inspections: usize,
}

struct Eviction {
    index: usize,
    original: CacheStamp,
    retained: u64,
    replacement: Option<(tempfile::TempPath, CacheStamp)>,
}

impl CacheWriter<'_> {
    #[cfg(test)]
    pub fn save_feed(&mut self, url: &Url, feed: Feed) -> Result<()> {
        self.save_feed_with_evictions(url, Update::Fresh(feed, None), None, |_| {})
            .map(drop)
    }

    /// None means the cache changed while a conditional fetch was in flight.
    /// Retry once without a validator. Report each committed eviction
    /// immediately, even if a later rename fails and the save returns an error.
    pub fn save_feed_with_evictions(
        &mut self,
        url: &Url,
        update: Update,
        expected: Option<CacheStamp>,
        evicted: impl FnMut(&Path),
    ) -> Result<Option<(usize, String)>> {
        let (mut cached, stamp) = self.store.load_selection(url)?;
        match update {
            Update::Fresh(feed, validator) => {
                cached.refresh(feed);
                if !cached.articles.is_empty() {
                    cached.validator = validator;
                }
            }
            Update::Unchanged => {
                ensure!(expected.is_some(), "Unexpected unchanged feed");
                if stamp != expected || cached.articles.is_empty() || cached.validator.is_none() {
                    self.needs_rescan = true;
                    return Ok(None);
                }
                cached.unchanged();
            }
        }
        let data = cache_bytes(&cached)?;
        let count = cached.new_count();
        let protected = cached.has_history() && cached.articles.is_empty();
        let title = std::mem::take(&mut cached.title);
        drop(cached);
        let saved = self.save_cache_data(self.store.article_path(url), stamp, &data, evicted)?;
        if protected
            && let Some(entry) = self.files.back_mut()
            && let Ok(meta) = saved.metadata()
        {
            if meta.len() == entry.size {
                entry.protected = Some(CacheStamp::new(&meta));
            } else {
                self.needs_rescan = true;
            }
        }
        Ok(Some((count, title)))
    }

    fn destination(&self, path: &Path) -> Option<usize> {
        // Both paths come from the same articles directory and generated name.
        self.files
            .iter()
            .position(|file| file.path.as_os_str() == path.as_os_str())
    }

    fn save_cache_data(
        &mut self,
        path: PathBuf,
        expected: Option<CacheStamp>,
        data: &[u8],
        evicted: impl FnMut(&Path),
    ) -> Result<File> {
        if self.needs_rescan {
            *self = self.store.cache_writer()?;
        }
        let size = u64::try_from(data.len())?;
        ensure!(
            size <= MAX_ARTICLE_FILE,
            "Feed exceeds the article cache limit"
        );
        let mut destination = self.destination(&path);
        let previous = expected.map_or(0, |stamp| stamp.size);
        if destination.map(|i| self.files[i].size) != expected.map(|stamp| stamp.size) {
            self.needs_rescan = true;
            bail!("Article cache changed before saving");
        }
        let mut total = self
            .bytes
            .checked_sub(previous)
            .and_then(|bytes| bytes.checked_add(size))
            .context("Invalid article cache total")?;

        // Even if damaged files put us over budget, a non-growing write is safe.
        let saved = if size <= previous || total <= MAX_ARTICLE_CACHE {
            self.store
                .replace(&path, |file| Ok(file.write_all(data)?))?
        } else {
            let required = total
                .checked_sub(MAX_ARTICLE_CACHE)
                .context("Invalid cache deficit")?;
            let mut scratch = Vec::new();
            let (mut plan, reclaimed) = self.plan_evictions(destination, required, &mut scratch)?;
            total = total
                .checked_sub(reclaimed)
                .context("Invalid eviction total")?;
            ensure!(total <= MAX_ARTICLE_CACHE, "Article cache is full");
            let incoming = Store::stage_cache(&path, data)?;
            self.prepare_evictions(&mut plan, &mut scratch)?;
            let saved = self
                .commit_with_evictions(&path, expected, plan, incoming, evicted)
                .context("Could not finish saving the feed. Earlier evictions may remain")?;
            // Removed entries may have shifted the destination.
            destination = self.destination(&path);
            saved
        };
        if let Some(index) = destination {
            self.files.remove(index);
        }
        self.bytes = total;
        self.files.push_back(CacheFile::new(path, size));
        self.needs_rescan = false;
        Ok(saved)
    }

    // No writes until the oldest eligible candidates can cover the entire deficit.
    fn plan_evictions(
        &mut self,
        destination: Option<usize>,
        required: u64,
        scratch: &mut Vec<u8>,
    ) -> Result<(Vec<Eviction>, u64)> {
        let mut plan = Vec::new();
        let mut reclaimed = 0u64;
        for (index, entry) in self.files.iter_mut().enumerate() {
            let CacheFile {
                path,
                size,
                protected,
            } = entry;
            if Some(index) == destination || *size == 0 || *size > MAX_ARTICLE_FILE {
                continue;
            }
            if protected.is_some_and(|stamp| Store::check_cache(path, stamp).is_ok()) {
                continue;
            }
            *protected = None;
            #[cfg(test)]
            {
                self.inspections += 1;
            }
            let (mut feed, original) = match Store::read_cache_file(path) {
                Ok(Some(entry)) if entry.1.size == *size => entry,
                // Unreadable files stay charged in full. A different observed
                // length invalidates the batch's accounting, even for bad JSON.
                Err(error) if error.damage().is_none_or(|stamp| stamp.size == *size) => {
                    // Do not remember transient read failures.
                    *protected = error.damage();
                    continue;
                }
                _ => {
                    self.needs_rescan = true;
                    bail!("Article cache changed during eviction planning");
                }
            };
            let retained = if feed.has_history() {
                if feed.articles.is_empty() {
                    *protected = Some(original);
                    continue;
                }
                feed.validator = None;
                feed.articles.clear();
                scratch.clear();
                serde_json::to_writer(&mut *scratch, &feed)?;
                u64::try_from(scratch.len())?
            } else {
                0
            };
            if retained >= *size {
                *protected = Some(original);
                continue;
            }
            let saving = size
                .checked_sub(retained)
                .context("Invalid eviction size")?;
            reclaimed = reclaimed
                .checked_add(saving)
                .context("Invalid eviction total")?;
            ensure!(
                plan.len() < MAX_FEEDS,
                "Too many cache files to evict in one save"
            );
            plan.push(Eviction {
                index,
                original,
                retained,
                replacement: None,
            });
            if reclaimed >= required {
                return Ok((plan, reclaimed));
            }
        }
        bail!("Article cache is full. Not enough offline content can be evicted")
    }

    fn prepare_evictions(&mut self, plan: &mut [Eviction], scratch: &mut Vec<u8>) -> Result<()> {
        // A fetch batch reuses this writer. If preparation or commit fails,
        // rebuild from disk before another save, even after a partial commit.
        self.needs_rescan = true;
        // The last candidate's serialization is still in scratch. In the common
        // single-eviction case we need no second read or serialization.
        for (offset, entry) in plan.iter_mut().rev().enumerate() {
            if entry.retained == 0 {
                continue;
            }
            let path = &self.files[entry.index].path;
            if offset != 0 {
                let (mut feed, stamp) =
                    Store::read_cache_file(path)?.context("Eviction candidate disappeared")?;
                ensure!(stamp == entry.original, "Eviction candidate changed");
                feed.validator = None;
                feed.articles.clear();
                scratch.clear();
                serde_json::to_writer(&mut *scratch, &feed)?;
            }
            ensure!(
                u64::try_from(scratch.len())? == entry.retained,
                "Eviction size changed"
            );
            let (temp, stamp) = Store::stage_cache(path, scratch)?;
            // Keep the private temporary path and close its file descriptor.
            entry.replacement = Some((temp.into_temp_path(), stamp));
        }
        Ok(())
    }

    fn commit_with_evictions(
        &mut self,
        path: &Path,
        expected: Option<CacheStamp>,
        plan: Vec<Eviction>,
        incoming: (tempfile::NamedTempFile, CacheStamp),
        mut evicted: impl FnMut(&Path),
    ) -> Result<File> {
        let check_destination = || match expected {
            Some(stamp) => Store::check_cache(path, stamp),
            None => match fs::symlink_metadata(path) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
                Err(error) => Err(error.into()),
                Ok(_) => bail!("Destination cache appeared during eviction"),
            },
        };
        check_destination()?;
        let (incoming, incoming_stamp) = incoming;
        Store::check_cache(incoming.path(), incoming_stamp)?;
        let mut removed = 0usize;
        for entry in plan {
            let index = entry
                .index
                .checked_sub(removed)
                .context("Invalid eviction index")?;
            let file = self
                .files
                .get_mut(index)
                .context("Missing eviction candidate")?;
            Store::check_cache(&file.path, entry.original)?;
            let total = self
                .bytes
                .checked_sub(file.size)
                .and_then(|bytes| bytes.checked_add(entry.retained))
                .context("Invalid eviction total")?;
            if let Some((temp, stamp)) = entry.replacement {
                Store::check_cache(&temp, stamp)?;
                temp.persist(&file.path)?;
                self.bytes = total;
                file.size = entry.retained;
                evicted(&file.path);
                // Rename may change ctime. Only memoize the file we installed.
                let meta = fs::symlink_metadata(&file.path)?;
                ensure!(
                    meta.is_file()
                        && meta.dev() == stamp.device
                        && meta.ino() == stamp.inode
                        && meta.len() == file.size,
                    "Evicted cache changed after replacement"
                );
                file.protected = Some(CacheStamp::new(&meta));
            } else {
                ensure!(entry.retained == 0, "Missing history replacement");
                removed = removed.checked_add(1).context("Too many evictions")?;
                fs::remove_file(&file.path)?;
                self.bytes = total;
                evicted(&file.path);
                self.files.remove(index);
            }
        }
        check_destination()?;
        Store::check_cache(incoming.path(), incoming_stamp)?;
        Ok(incoming.persist(path)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn subscription_store(root: &Path) -> Result<Store> {
        Ok(Store {
            directory: root.to_owned(),
            _lock: Arc::new(File::create(root.join("lock"))?),
        })
    }

    #[test]
    fn subscription_saves_preserve_json_and_round_trip() -> Result<()> {
        let root = tempfile::tempdir()?;
        let store = subscription_store(root.path())?;
        let mut feeds = (0..MAX_FEEDS)
            .map(|number| {
                Ok(Subscription {
                    title: format!("Feed {number}"),
                    url: feed_url(&format!("https://example.org/feed/{number}"))?,
                    folder: String::new(),
                    local_access: false,
                    allow_http: false,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        for count in [MAX_FEEDS, 1, 0] {
            if count == 1 {
                feeds[0].title = "Café \"世界\" \\ news\n".to_owned();
            }
            let subscriptions = &feeds[..count];
            store.save_subscriptions(subscriptions)?;
            let saved = fs::read(root.path().join("subscriptions.json"))?;
            assert_eq!(saved, serde_json::to_vec(subscriptions)?);
            assert_eq!(store.subscriptions(None)?, subscriptions);
        }
        Ok(())
    }

    #[test]
    fn subscription_flush_propagates_write_errors() -> Result<()> {
        let mut full = File::options().write(true).open("/dev/full")?;
        let error = write_subscriptions(&mut full, &[]).unwrap_err();
        let cause = error.downcast::<io::Error>()?;
        assert_eq!(cause.raw_os_error(), Some(libc::ENOSPC));
        Ok(())
    }

    #[test]
    fn oversized_subscription_save_preserves_previous_file() -> Result<()> {
        let root = tempfile::tempdir()?;
        let store = subscription_store(root.path())?;
        store.save_subscriptions(&[])?;
        let oversized = Subscription {
            title: "x".repeat(xml::MAX_BYTES - 32),
            url: feed_url("https://example.org/feed")?,
            folder: String::new(),
            local_access: false,
            allow_http: false,
        };
        let error = store.save_subscriptions(&[oversized]).unwrap_err();
        assert_eq!(error.to_string(), "Subscription list is too large");
        assert_eq!(fs::read(root.path().join("subscriptions.json"))?, b"[]");
        Ok(())
    }

    #[test]
    fn imports_nested_opml_and_exports_only_subscriptions() -> Result<()> {
        let input = br#"<opml version="2.0"><body><outline text="Outer"><outline text="A &amp; B">
          <outline xmlUrl="https://example.org/rss?a=1&amp;b=2" text="News &amp; notes"/>
          <outline xmlUrl="https://example.org/rss?a=1&amp;b=2#duplicate" text="Duplicate"/>
        </outline><outline xmlUrl="https://example.org/other"/></outline>
        <outline xmlUrl="https://example.org/root"/></body></opml>"#;
        let feeds = parse_opml(input)?;
        assert_eq!(feeds.len(), 3);
        assert_eq!(feeds[0].title, "News & notes");
        assert_eq!(feeds[0].folder, "A & B");
        assert_eq!(feeds[1].folder, "Outer");
        assert!(feeds[2].folder.is_empty());
        let mut output = Vec::new();
        write_opml(&mut output, &feeds)?;
        assert_eq!(parse_opml(&output)?, [&feeds[2..], &feeds[..2]].concat());
        Ok(())
    }

    #[test]
    fn opml_uses_the_canonical_feed_url_and_ignores_extension_attributes() -> Result<()> {
        let input = br#"<opml version="2.0" xmlns:custom="urn:example"><body>
            <outline xmlUrl="https://example.org/@name" custom:xmlUrl="https://example.org/other"/>
            <outline xmlUrl="https://example.org/@name.rss"/>
        </body></opml>"#;
        let feeds = parse_opml(input)?;
        assert_eq!(feeds.len(), 1);
        assert_eq!(feeds[0].url.as_str(), "https://example.org/@name.rss");
        Ok(())
    }

    #[test]
    fn exports_private_files_and_excludes_local_approval() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("subscriptions.xml");
        fs::write(&path, "old content")?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644))?;
        let feed = Subscription {
            title: "Local feed".to_owned(),
            url: feed_url("http://localhost:9000/feed.xml")?,
            folder: String::new(),
            local_access: true,
            allow_http: true,
        };
        export_opml(&path, std::slice::from_ref(&feed))?;
        assert_eq!(path.metadata()?.permissions().mode() & 0o777, 0o600);
        assert_eq!(
            parse_opml(&read_opml_bytes(&path)?)?,
            [Subscription {
                local_access: false,
                allow_http: false,
                ..feed
            }]
        );
        Ok(())
    }

    #[test]
    fn export_preserves_an_existing_file_with_multiple_names() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let first = directory.path().join("first.xml");
        let second = directory.path().join("second.xml");
        fs::write(&first, "existing content")?;
        fs::hard_link(&first, &second)?;
        assert!(export_opml(&second, &[]).is_err());
        assert_eq!(fs::read_to_string(&first)?, "existing content");
        Ok(())
    }

    #[test]
    fn cache_reader_handles_missing_empty_and_legacy_data() -> Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("feed.json");
        assert!(Store::read_cache(&path)?.articles.is_empty());
        fs::write(&path, br#"{"title":"","articles":[]}"#)?;
        assert!(Store::read_cache(&path)?.articles.is_empty());

        let legacy = br#"{"title":"Feed","articles":[{"title":"Old","text":"Body"}]}"#;
        fs::write(&path, legacy)?;
        let feed = Store::read_cache(&path)?;
        assert_eq!(feed.articles.len(), 1);
        assert_eq!(feed.articles[0].id, feed.articles[0].fingerprint());
        assert!(feed.has_history());
        Ok(())
    }

    #[test]
    fn cache_reader_rejects_invalid_data() -> Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("feed.json");
        for invalid in [
            r#"{"title":"","articles":["#,
            "invalid",
            r#"{"title":"","articles":[]} {}"#,
            r#"{"title":"","articles":[]} garbage"#,
            r#"{"title":"","articles":[],"extra":1}"#,
        ] {
            fs::write(&path, invalid)?;
            assert!(
                matches!(Store::read_cache(&path), Err(CacheError::Malformed(_))),
                "{invalid}"
            );
        }
        for invalid in [
            r#"{"title":"","articles":[{"id":"bad","title":"Bad","text":""}]}"#,
            r#"{"title":"","articles":[],"history":{"bad":{"read":true,"new":false,"last_seen":1}}}"#,
        ] {
            fs::write(&path, invalid)?;
            assert!(matches!(
                Store::read_cache(&path),
                Err(CacheError::Invalid(_))
            ));
        }
        Ok(())
    }

    #[test]
    fn cache_reader_enforces_size_and_file_type() -> Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("feed.json");
        let mut data = cache_bytes(&CachedFeed::default())?;
        data.resize(usize::try_from(MAX_ARTICLE_FILE)?, b' ');
        fs::write(&path, &data)?;
        Store::read_cache(&path)?;

        let link = root.path().join("link.json");
        std::os::unix::fs::symlink(&path, &link)?;
        assert!(matches!(
            Store::read_cache(&link),
            Err(CacheError::UnsafeType)
        ));
        assert!(matches!(
            Store::read_cache(root.path()),
            Err(CacheError::UnsafeType)
        ));

        File::options().append(true).open(&path)?.write_all(b" ")?;
        assert!(matches!(
            Store::read_cache(&path),
            Err(CacheError::Oversized(_))
        ));
        Ok(())
    }

    #[test]
    fn reset_rejects_changed_files_and_io_failures() -> Result<()> {
        let root = tempfile::tempdir()?;
        let store = Store::open_in(root.path().to_owned())?;
        let url = feed_url("https://bad.example/rss")?;
        let path = store.article_path(&url);
        fs::write(&path, b"{")?;
        let stamp = store
            .load_cache(&url)
            .err()
            .and_then(|e| e.damage())
            .context("missing diagnosis")?;
        fs::write(&path, b"{changed")?;
        assert!(store.reset_damaged_cache(&url, stamp).is_err());
        assert!(store.save_cache(&url, &CachedFeed::default()).is_err());
        assert_eq!(fs::read(&path)?, b"{changed");
        let target = root.path().join("target");
        fs::rename(&path, &target)?;
        std::os::unix::fs::symlink(&target, &path)?;
        assert!(store.reset_damaged_cache(&url, stamp).is_err());
        assert!(path.is_symlink());
        assert_eq!(fs::read(target)?, b"{changed");
        let denied = CacheError::from(io::Error::from(io::ErrorKind::PermissionDenied));
        assert!(matches!(denied, CacheError::Permission));
        assert!(denied.damage().is_none());
        let io = CacheError::from(io::Error::from(io::ErrorKind::UnexpectedEof));
        assert!(matches!(io, CacheError::Filesystem(_)));
        assert!(io.damage().is_none());
        Ok(())
    }

    #[test]
    fn article_cache_evicts_old_files_when_it_fills() -> Result<()> {
        let root = tempfile::tempdir()?;
        let directory = root.path().to_path_buf();
        fs::create_dir(directory.join("articles"))?;
        let store = Store {
            _lock: Arc::new(File::create(directory.join("lock"))?),
            directory,
        };
        let old_url = feed_url("https://old.example/rss")?;
        let old_path = store.article_path(&old_url);
        let mut writer = store.cache_writer()?;
        writer.save_feed(
            &old_url,
            Feed {
                title: "Older".to_owned(),
                articles: vec![crate::feed::Article {
                    id: "1".repeat(64),
                    title: "Older article".to_owned(),
                    date: None,
                    text: "Cached text".to_owned(),
                    title_is_preview: None,
                    video_id: None,
                    article_url: None,
                }],
            },
        )?;
        writer.bytes = MAX_ARTICLE_CACHE;
        let current = feed_url("https://example.org/rss")?;
        let feed = Feed {
            title: "Current".to_owned(),
            articles: vec![],
        };

        writer.save_feed(&current, feed)?;
        assert!(old_path.try_exists()?);
        let older = store.load_cache(&old_url)?;
        assert!(older.articles.is_empty());
        assert_eq!(older.new_count(), 0);
        assert!(older.has_history());
        assert!(store.article_path(&current).try_exists()?);
        Ok(())
    }

    #[test]
    fn damaged_cache_does_not_block_other_evictions() -> Result<()> {
        let root = tempfile::tempdir()?;
        let store = subscription_store(root.path())?;
        fs::create_dir(root.path().join("articles"))?;
        let bad = feed_url("https://bad.example/rss")?;
        let good = feed_url("https://good.example/rss")?;
        let other = feed_url("https://other.example/rss")?;
        let path = store.article_path(&bad);
        fs::write(&path, b"{")?;
        let mut writer = store.cache_writer()?;
        assert_eq!(writer.bytes, 1);
        assert!(store.load_cache(&bad).is_err());
        assert!(writer.save_feed(&bad, numbered_feed(0..1)).is_err());
        writer.save_feed(&good, numbered_feed(0..3))?;
        writer.bytes = MAX_ARTICLE_CACHE;
        writer.save_feed(&other, numbered_feed(0..1))?;
        assert_eq!(fs::read(&path)?, b"{");
        assert_eq!(store.load_cache(&other)?.new_count(), 1);
        assert!(store.load_cache(&good)?.has_history());

        File::options()
            .write(true)
            .open(&path)?
            .set_len(MAX_ARTICLE_CACHE)?;
        let mut writer = store.cache_writer()?;
        assert!(writer.bytes > MAX_ARTICLE_CACHE);
        assert!(writer.save_feed(&bad, numbered_feed(0..1)).is_err());
        assert!(
            writer
                .save_feed(&feed_url("https://new.example/")?, numbered_feed(0..1))
                .is_err()
        );
        assert_eq!(store.load_cache(&other)?.new_count(), 1);
        assert_eq!(fs::metadata(path)?.len(), MAX_ARTICLE_CACHE);
        Ok(())
    }

    #[test]
    fn insufficient_capacity_keeps_offline_content() -> Result<()> {
        let root = tempfile::tempdir()?;
        let store = Store::open_in(root.path().to_owned())?;
        let old = feed_url("https://old.example/feed")?;
        let new = feed_url("https://new.example/feed")?;
        store.cache_writer()?.save_feed(&old, numbered_feed(0..1))?;
        let path = store.article_path(&old);
        let before = fs::read(&path)?;
        leave_free(&store, 0)?;
        let mut writer = store.cache_writer()?;
        // The incoming file is as large as the old file. Counting its
        // entire size would work only by discarding the old history too.
        let error = writer
            .save_feed(&new, numbered_feed(0..1))
            .err()
            .context("unexpected save")?;
        assert!(error.to_string().contains("Article cache is full"));
        assert_eq!(store.load_cache(&old)?.articles.len(), 1);
        assert_eq!(fs::read(path)?, before);
        assert_eq!(writer.bytes, MAX_ARTICLE_CACHE);
        assert!(!store.article_path(&new).try_exists()?);
        Ok(())
    }

    // A sparse damaged file reserves real on-disk budget without building
    // hundreds of history-only feeds for every boundary test.
    fn leave_free(store: &Store, free: u64) -> Result<()> {
        let used = store.cache_writer()?.bytes;
        let padding = MAX_ARTICLE_CACHE
            .checked_sub(used)
            .and_then(|n| n.checked_sub(free))
            .context("Invalid fixture size")?;
        assert!(padding > MAX_ARTICLE_FILE);
        File::create(store.article_path(&feed_url("https://reserved.example/")?))?
            .set_len(padding)?;
        Ok(())
    }

    #[test]
    fn replacement_accounts_for_destination_and_never_evicts_it() -> Result<()> {
        let root = tempfile::tempdir()?;
        let store = Store::open_in(root.path().to_owned())?;
        let url = feed_url("https://current.example/")?;
        let path = store.article_path(&url);
        let mut writer = store.cache_writer()?;
        assert_eq!(writer.bytes, 0);
        writer.save_feed(&url, numbered_feed(0..1))?;
        assert_eq!(writer.bytes, fs::metadata(&path)?.len());
        leave_free(&store, 0)?;
        let mut writer = store.cache_writer()?;
        let mut cache = store.load_cache(&url)?;
        cache.articles[0].text.push('x');
        let before = fs::read(&path)?;
        assert!(
            writer
                .save_cache_data(
                    path.clone(),
                    store.load_selection(&url)?.1,
                    &cache_bytes(&cache)?,
                    |_| {},
                )
                .is_err()
        );
        assert_eq!(fs::read(&path)?, before);
        cache.articles[0].text.clear();
        for (title, free) in [("a", 0), ("", 1), ("b", 0)] {
            cache.articles[0].title = title.to_owned();
            let stamp = store.load_selection(&url)?.1;
            writer.save_cache_data(path.clone(), stamp, &cache_bytes(&cache)?, |_| {})?;
            assert_eq!(writer.bytes, MAX_ARTICLE_CACHE - free);
            assert_eq!(writer.bytes, store.cache_writer()?.bytes);
            assert_eq!(store.load_cache(&url)?.articles.len(), 1);
        }
        Ok(())
    }

    #[test]
    fn multiple_evictions_preserve_read_history_and_saved_deletions() -> Result<()> {
        use crate::articles::Status;
        use std::collections::BTreeSet;
        let root = tempfile::tempdir()?;
        let store = Store::open_in(root.path().to_owned())?;
        let mut cached = CachedFeed::default();
        cached.refresh(numbered_feed(0..2));
        cached.mark_read(0..1, true, |_| Ok(()))?;
        cached.delete(&BTreeSet::from([1]))?;
        let populated = cache_bytes(&cached)?;
        cached.articles.clear();
        let compact = cache_bytes(&cached)?;
        let mut only_deleted = CachedFeed::default();
        only_deleted.refresh(numbered_feed(0..1));
        only_deleted.delete(&BTreeSet::from([0]))?;
        let mut only_read = CachedFeed::default();
        only_read.refresh(numbered_feed(0..1));
        only_read.articles.clear();
        let protected = [
            cache_bytes(&only_read)?,
            cache_bytes(&only_deleted)?,
            br#"{"title":"Legacy","articles":[{"title":"A","text":"B"}]}"#.to_vec(),
            b"{".to_vec(),
        ];
        for (i, bytes) in protected.iter().enumerate() {
            fs::write(
                store.article_path(&feed_url(&format!("https://protected.example/{i}"))?),
                bytes,
            )?;
        }
        let mut incoming = CachedFeed::default();
        incoming.refresh(numbered_feed(10..14));
        let data = cache_bytes(&incoming)?;
        // Leave exactly enough for the incoming file and two compact histories.
        leave_free(&store, u64::try_from(data.len() + 2 * compact.len())?)?;
        let mut writer = store.cache_writer()?;
        let empty = feed_url("https://empty.example/")?;
        writer.save_feed(&empty, numbered_feed(0..0))?;
        let urls = [
            feed_url("https://first.example/")?,
            feed_url("https://second.example/")?,
        ];
        for url in &urls {
            writer.save_cache_data(store.article_path(url), None, &populated, |_| {})?;
        }
        let new = feed_url("https://incoming.example/")?;
        writer.save_feed(&new, numbered_feed(10..14))?;
        assert_eq!(writer.bytes, MAX_ARTICLE_CACHE);
        assert!(!store.article_path(&empty).try_exists()?);
        assert_eq!(writer.bytes, store.cache_writer()?.bytes);
        for url in &urls {
            assert_eq!(fs::read(store.article_path(url))?, compact);
            let mut restored = store.load_cache(url)?;
            restored.refresh(numbered_feed(0..2));
            assert_eq!(restored.articles.len(), 1);
            assert!(matches!(restored.status(0), Status::Read));
        }
        for (i, bytes) in protected.iter().enumerate() {
            assert_eq!(
                &fs::read(
                    store.article_path(&feed_url(&format!("https://protected.example/{i}"))?)
                )?,
                bytes
            );
        }
        assert_eq!(fs::read(store.article_path(&new))?, data);
        Ok(())
    }

    #[test]
    fn invalid_input_and_failed_preparation_leave_offline_files_untouched() -> Result<()> {
        let root = tempfile::tempdir()?;
        let store = Store::open_in(root.path().to_owned())?;
        let url = feed_url("https://old.example/")?;
        store.cache_writer()?.save_feed(&url, numbered_feed(0..4))?;
        leave_free(&store, 0)?;
        let mut writer = store.cache_writer()?;
        let path = store.article_path(&url);
        let old = fs::read(&path)?;
        let mut invalid = numbered_feed(4..5);
        invalid.title.push('\0');
        assert!(
            writer
                .save_feed(&feed_url("https://bad.example/")?, invalid)
                .is_err()
        );
        let missing = root.path().join("missing/cache.json");
        let error = writer
            .save_cache_data(missing, None, &cache_bytes(&CachedFeed::default())?, |_| {})
            .err()
            .context("Creation should fail")?;
        assert_eq!(
            error.downcast_ref::<io::Error>().map(io::Error::kind),
            Some(io::ErrorKind::NotFound)
        );
        assert_eq!(fs::read(path)?, old);
        assert_eq!(writer.bytes, MAX_ARTICLE_CACHE);
        Ok(())
    }

    #[test]
    fn partial_eviction_and_failed_destination_keep_accurate_totals() -> Result<()> {
        for fail_eviction in [true, false] {
            let root = tempfile::tempdir()?;
            let store = Store::open_in(root.path().to_owned())?;
            let mut next = CachedFeed::default();
            next.refresh(numbered_feed(0..1));
            let before = cache_bytes(&next)?;
            let size = u64::try_from(before.len())?;
            leave_free(&store, 3 * size)?;
            let mut writer = store.cache_writer()?;
            let first = feed_url("https://first.example/")?;
            let second = feed_url("https://second.example/")?;
            let target = feed_url("https://target.example/")?;
            for url in [&first, &second, &target] {
                writer.save_feed(url, numbered_feed(0..1))?;
            }
            assert_eq!(writer.bytes, MAX_ARTICLE_CACHE);
            let path = store.article_path(&target);
            let (_, stamp) = store.load_selection(&target)?;
            let mut scratch = Vec::new();
            let article = next.articles.remove(0);
            let deficit = before.len() - cache_bytes(&next)?.len() + 1;
            next.articles.push(article);
            next.articles[0].text = "a".repeat(deficit);
            let (mut plan, _) =
                writer.plan_evictions(Some(3), u64::try_from(deficit)?, &mut scratch)?;
            assert_eq!(plan.len(), 2);
            let blocked = root.path().join("blocked");
            fs::create_dir(&blocked)?;
            let stage = blocked.join("stage");
            let incoming = Store::stage_cache(
                if fail_eviction { &path } else { &stage },
                &cache_bytes(&next)?,
            )?;
            writer.prepare_evictions(&mut plan, &mut scratch)?;
            // Revoke rename permission on just one source directory. The
            // staged file remains readable and passes the identity check.
            if fail_eviction {
                let (temp, _) = plan[1].replacement.take().context("missing staged file")?;
                temp.persist(&stage)?;
                let meta = fs::metadata(&stage)?;
                plan[1].replacement = Some((
                    tempfile::TempPath::try_from_path(stage)?,
                    CacheStamp::new(&meta),
                ));
            }
            fs::set_permissions(&blocked, fs::Permissions::from_mode(0o500))?;
            let mut committed = Vec::new();
            let result = writer.commit_with_evictions(&path, stamp, plan, incoming, |file| {
                committed.push(file.to_owned())
            });
            fs::set_permissions(&blocked, fs::Permissions::from_mode(0o700))?;
            let error = result.unwrap_err();
            if fail_eviction {
                assert!(error.is::<tempfile::PathPersistError>(), "{error}");
            } else {
                assert!(error.is::<tempfile::PersistError>(), "{error}");
            }
            drop(error);
            assert_eq!(fs::read(&path)?, before);
            assert_eq!(committed.len(), if fail_eviction { 1 } else { 2 });
            assert_eq!(committed[0], store.article_path(&first));
            assert_eq!(store.load_cache(&first)?.new_count(), 0);
            assert_eq!(
                store.load_cache(&second)?.new_count(),
                usize::from(fail_eviction)
            );
            assert_eq!(writer.bytes, store.cache_writer()?.bytes);
            assert_eq!(fs::read_dir(root.path().join("articles"))?.count(), 4);
            assert!(writer.needs_rescan);
            writer.save_feed(&target, numbered_feed(0..1))?;
            assert!(!writer.needs_rescan);
            let total = writer.bytes;
            drop(store);
            let reopened = Store::open_in(root.path().to_owned())?;
            assert_eq!(reopened.cache_writer()?.bytes, total);
            assert_eq!(reopened.load_cache(&target)?.articles.len(), 1);
        }
        Ok(())
    }

    #[test]
    fn sequential_evictions_inspect_protected_files_once() -> Result<()> {
        let root = tempfile::tempdir()?;
        let store = Store::open_in(root.path().to_owned())?;
        let mut cache = CachedFeed::default();
        cache.refresh(numbered_feed(0..1));
        let incoming = cache_bytes(&cache)?.len();
        cache.articles.clear();
        let history = cache_bytes(&cache)?;
        for i in 0..100 {
            let url = feed_url(&format!("https://history.example/{i}"))?;
            fs::write(store.article_path(&url), &history)?;
        }
        let damaged = store.article_path(&feed_url("https://damaged.example/")?);
        fs::write(&damaged, b"{")?;
        // Each populated cache releases exactly one incoming file's size.
        leave_free(&store, u64::try_from(3 * (incoming + history.len()))?)?;
        let mut writer = store.cache_writer()?;
        for i in 0..3 {
            let mut feed = numbered_feed(0..1);
            feed.articles[0].text = "a".repeat(history.len());
            writer.save_feed(&feed_url(&format!("https://old.example/{i}"))?, feed)?;
        }
        for i in 0..3 {
            let url = feed_url(&format!("https://new.example/{i}"))?;
            let old = feed_url(&format!("https://old.example/{i}"))?;
            let mut evicted = Vec::new();
            let count = writer.save_feed_with_evictions(
                &url,
                Update::Fresh(numbered_feed(0..1), None),
                None,
                |path| evicted.push(path.to_owned()),
            )?;
            assert_eq!(count.map(|v| v.0), Some(1));
            assert_eq!(evicted, [store.article_path(&old)]);
            assert_eq!(writer.inspections, 101 + i + 1);
            assert_eq!(writer.bytes, MAX_ARTICLE_CACHE);
            assert_eq!(store.cache_writer()?.bytes, writer.bytes);
            assert_eq!(fs::read(store.article_path(&old))?, history);
        }
        let mut scratch = Vec::new();
        for _ in 0..2 {
            let before = writer.inspections;
            assert!(
                writer
                    .plan_evictions(None, MAX_ARTICLE_CACHE, &mut scratch)
                    .is_err()
            );
            assert_eq!(writer.inspections - before, 3);
            assert_eq!(writer.bytes, MAX_ARTICLE_CACHE);
        }
        assert_eq!(fs::read(damaged)?, b"{");
        drop(store);
        let reopened = Store::open_in(root.path().to_owned())?;
        let writer = reopened.cache_writer()?;
        assert_eq!(writer.bytes, MAX_ARTICLE_CACHE);
        assert!(writer.files.iter().all(|file| file.protected.is_none()));
        Ok(())
    }

    #[test]
    fn replacement_and_external_change_restore_eligibility() -> Result<()> {
        let root = tempfile::tempdir()?;
        let store = Store::open_in(root.path().to_owned())?;
        let url = feed_url("https://replaced.example/")?;
        let path = store.article_path(&url);
        let mut writer = store.cache_writer()?;
        writer.save_feed(&url, numbered_feed(0..1))?;
        let populated = fs::read(&path)?;
        let mut scratch = Vec::new();
        for _ in 0..2 {
            writer.save_feed(&url, numbered_feed(0..0))?;
            let before = writer.inspections;
            assert!(writer.plan_evictions(None, 1, &mut scratch).is_err());
            assert_eq!(writer.inspections, before);
            writer.save_feed(&url, numbered_feed(0..1))?;
            assert!(writer.plan_evictions(Some(0), 1, &mut scratch).is_err());
            let (plan, _) = writer.plan_evictions(None, 1, &mut scratch)?;
            assert_eq!(plan.len(), 1);
            assert_eq!(writer.inspections, before + 1);
            assert_eq!(writer.bytes, fs::metadata(&path)?.len());
        }

        // A same-size replacement outside the writer must invalidate the stamp.
        let mut history = store.load_cache(&url)?;
        history.articles.clear();
        let mut padded = cache_bytes(&history)?;
        padded.resize(populated.len(), b' ');
        fs::write(&path, padded)?;
        let mut writer = store.cache_writer()?;
        assert!(writer.plan_evictions(None, 1, &mut scratch).is_err());
        store.replace(&path, |file| Ok(file.write_all(&populated)?))?;
        assert!(writer.plan_evictions(None, 1, &mut scratch).is_ok());
        assert_eq!(writer.inspections, 2);
        Ok(())
    }

    fn numbered_feed(numbers: std::ops::Range<usize>) -> Feed {
        Feed {
            title: String::new(),
            articles: numbers
                .map(|number| crate::feed::Article {
                    id: format!("{number:064x}"),
                    title: number.to_string(),
                    date: None,
                    text: String::new(),
                    title_is_preview: None,
                    video_id: None,
                    article_url: None,
                })
                .collect(),
        }
    }

    #[test]
    fn supplied_ids_preserve_content_based_read_and_deleted_state() -> Result<()> {
        use crate::articles::Status;

        let without_id = || {
            let mut feed = numbered_feed(0..1);
            feed.articles[0].id = feed.articles[0].fingerprint();
            feed
        };
        let mut cache = CachedFeed::default();
        cache.refresh(without_id());
        cache.mark_read(0..1, true, |_| Ok(()))?;
        cache.refresh(numbered_feed(0..1));
        assert!(matches!(cache.status(0), Status::Read));

        cache.refresh(without_id());
        cache.delete(&std::collections::BTreeSet::from([0]))?;
        cache.refresh(numbered_feed(0..1));
        assert!(cache.articles.is_empty());
        Ok(())
    }

    #[test]
    fn undo_uses_the_last_successfully_saved_generation() -> Result<()> {
        use crate::articles::Status;
        use std::collections::BTreeSet;

        let root = tempfile::tempdir()?;
        let store = subscription_store(root.path())?;
        fs::create_dir(root.path().join("articles"))?;
        let url = feed_url("https://example.org/feed")?;
        let mut cache = CachedFeed::default();
        cache.refresh(numbered_feed(1..2));
        let deleted = cache.delete(&BTreeSet::from([0]))?;
        store.save_cache(&url, &cache)?;

        let mut invalid = numbered_feed(2..3);
        invalid.title.push('\0');
        assert!(store.cache_writer()?.save_feed(&url, invalid).is_err());
        let mut unchanged = store.load_cache(&url)?;
        unchanged.restore(&deleted);
        assert!(matches!(unchanged.status(0), Status::New));

        store.cache_writer()?.save_feed(&url, numbered_feed(2..3))?;
        let mut refreshed = store.load_cache(&url)?;
        refreshed.restore(&deleted);
        store.save_cache(&url, &refreshed)?;
        let restored = store.load_cache(&url)?;
        assert_eq!(restored.new_count(), 1);
        assert!(matches!(restored.status(0), Status::Unread));
        assert!(matches!(restored.status(1), Status::New));
        Ok(())
    }

    #[test]
    fn bulk_undo_preserves_read_state_and_order_in_a_full_cache() -> Result<()> {
        use crate::articles::Status;
        use crate::feed::MAX_ARTICLES;
        use std::collections::BTreeSet;

        let mut cache = CachedFeed::default();
        cache.refresh(numbered_feed(0..2));
        cache.refresh(numbered_feed(0..4));
        cache.mark_read(0..1, true, |_| Ok(()))?;
        let bulk = cache.delete(&BTreeSet::from([0, 1, 2]))?;
        let single = cache.delete(&BTreeSet::from([0]))?;
        cache.refresh(numbered_feed(4..5));
        cache.refresh(numbered_feed(5..5 + MAX_ARTICLES));
        cache.restore(&single);
        cache.restore(&bulk);

        assert_eq!(cache.articles.len(), MAX_ARTICLES);
        assert_eq!(cache.new_count(), MAX_ARTICLES - 4);
        assert!(matches!(cache.status(0), Status::Read));
        for index in 1..4 {
            assert!(matches!(cache.status(index), Status::Unread));
        }
        for (index, article) in cache.articles[..4].iter().enumerate() {
            assert_eq!(article.title, index.to_string());
        }
        cache.validate()
    }

    #[test]
    fn new_count_tracks_read_refresh_delete_restore_and_restart() -> Result<()> {
        let root = tempfile::tempdir()?;
        let directory = root.path().to_path_buf();
        fs::create_dir(directory.join("articles"))?;
        let store = Store {
            _lock: Arc::new(File::create(directory.join("lock"))?),
            directory,
        };
        let url = feed_url("https://example.org/rss")?;
        let article = |digit: &str| crate::feed::Article {
            id: digit.repeat(64),
            title: "Headline".to_owned(),
            date: None,
            text: "Text".to_owned(),
            title_is_preview: None,
            video_id: None,
            article_url: None,
        };
        let incoming = |ids: &[&str]| Feed {
            title: "Example".to_owned(),
            articles: ids.iter().map(|id| article(id)).collect(),
        };
        assert_eq!(store.load_cache(&url)?.new_count(), 0);
        store
            .cache_writer()?
            .save_feed(&url, incoming(&["1", "2"]))?;
        let mut cache = store.load_cache(&url)?;
        assert_eq!(cache.new_count(), 2);
        assert!(
            cache
                .mark_read(0..1, true, |_| anyhow::bail!("Saving failed"))
                .is_err()
        );
        assert_eq!(cache.new_count(), 2);
        cache.mark_read(0..1, true, |cache| store.save_cache(&url, cache))?;
        assert_eq!(store.load_cache(&url)?.new_count(), 1);
        cache.mark_read(0..1, false, |cache| store.save_cache(&url, cache))?;
        assert_eq!(cache.new_count(), 1);
        let deleted = cache.delete(&std::collections::BTreeSet::from([1]))?;
        store.save_cache(&url, &cache)?;
        assert_eq!(store.load_cache(&url)?.new_count(), 0);
        cache.restore(&deleted);
        store.save_cache(&url, &cache)?;
        assert_eq!(store.load_cache(&url)?.new_count(), 1);
        store
            .cache_writer()?
            .save_feed(&url, incoming(&["1", "2", "3"]))?;
        assert_eq!(store.load_cache(&url)?.new_count(), 1);
        store
            .cache_writer()?
            .save_feed(&url, incoming(&["1", "2", "3"]))?;
        assert_eq!(store.load_cache(&url)?.new_count(), 0);
        Ok(())
    }

    #[test]
    fn deletion_removes_article_text_on_disk_and_survives_refresh() -> Result<()> {
        let root = tempfile::tempdir()?;
        let directory = root.path().to_path_buf();
        fs::create_dir(directory.join("articles"))?;
        let store = Store {
            _lock: Arc::new(File::create(directory.join("lock"))?),
            directory,
        };
        let url = feed_url("https://example.org/rss")?;
        let article = crate::feed::Article {
            id: "2".repeat(64),
            title: "Remove this headline".to_owned(),
            date: None,
            text: "Remove this article transcript".to_owned(),
            title_is_preview: None,
            video_id: None,
            article_url: None,
        };
        let incoming = || Feed {
            title: "Example".to_owned(),
            articles: vec![article.clone()],
        };
        store.cache_writer()?.save_feed(&url, incoming())?;
        let mut cache = store.load_cache(&url)?;
        assert!(matches!(cache.status(0), crate::articles::Status::New));
        assert!(
            cache
                .mark_read(0..1, true, |_| anyhow::bail!("Saving failed"))
                .is_err()
        );
        assert!(matches!(cache.status(0), crate::articles::Status::New));
        cache.mark_read(0..1, true, |cache| store.save_cache(&url, cache))?;
        cache.mark_read(0..1, false, |cache| store.save_cache(&url, cache))?;
        assert!(matches!(
            store.load_cache(&url)?.status(0),
            crate::articles::Status::Unread
        ));
        cache.mark_read(0..1, true, |cache| store.save_cache(&url, cache))?;
        store.cache_writer()?.save_feed(&url, incoming())?;
        let mut cache = store.load_cache(&url)?;
        assert!(matches!(cache.status(0), crate::articles::Status::Read));
        let deleted = cache.delete(&std::collections::BTreeSet::from([0]))?;
        store.save_cache(&url, &cache)?;
        assert!(!fs::read_to_string(store.article_path(&url))?.contains("Remove this"));
        store.cache_writer()?.save_feed(&url, incoming())?;
        let mut cache = store.load_cache(&url)?;
        assert!(cache.articles.is_empty());
        cache.restore(&deleted);
        store.save_cache(&url, &cache)?;
        let restored = store.load_cache(&url)?;
        assert!(matches!(restored.status(0), crate::articles::Status::Read));
        assert_eq!(restored.articles[0].text, article.text);
        Ok(())
    }

    #[test]
    fn youtube_opml_round_trip_preserves_other_feeds_and_deduplicates_channels() -> Result<()> {
        let bytes = br#"<opml><body>
            <outline xmlUrl="http://youtube.com/channel/UCabcdefghijklmnopqrstuv/"/>
            <outline xmlUrl="https://www.youtube.com/feeds/videos.xml?channel_id=UCabcdefghijklmnopqrstuv"/>
            <outline xmlUrl="https://www.youtube.com/feeds/videos.xml?playlist_id=PLexample"/>
            <outline xmlUrl="https://www.youtube.com/@old.rss"/>
        </body></opml>"#;
        let feeds = parse_opml(bytes)?;
        assert_eq!(feeds.len(), 3);
        assert_eq!(
            feeds[0].url.as_str(),
            "https://www.youtube.com/feeds/videos.xml?channel_id=UCabcdefghijklmnopqrstuv"
        );
        assert_eq!(
            feeds[1].url.as_str(),
            "https://www.youtube.com/feeds/videos.xml?playlist_id=PLexample"
        );
        assert_eq!(feeds[2].url.as_str(), "https://www.youtube.com/@old.rss");
        let mut exported = Vec::new();
        write_opml(&mut exported, &feeds)?;
        assert_eq!(parse_opml(&exported)?, feeds);
        Ok(())
    }

    #[test]
    fn rejects_dtd_partial_data_and_non_web_urls() {
        for input in [
            "<!DOCTYPE opml><opml><body/></opml>",
            "<opml><body>",
            "<opml><body><outline xmlUrl=\"file:///etc/passwd\"/></body></opml>",
        ] {
            assert!(parse_opml(input.as_bytes()).is_err());
        }
    }
}
