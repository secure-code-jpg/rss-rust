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
use crate::feed::{Feed, clean_title, profile_feed_url};
use crate::{worker::Client, xml};

pub const MAX_FEEDS: usize = 1_000;
pub const MAX_URL: usize = 2_048;
const MAX_OPML: u64 = xml::MAX_BYTES as u64;
const MAX_ARTICLE_FILE: u64 = 4 * 1024 * 1024;
const MAX_ARTICLE_CACHE: u64 = 64 * 1024 * 1024;

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Subscription {
    pub title: String,
    pub url: Url,
    #[serde(default)]
    pub local_access: bool,
    #[serde(default)]
    pub allow_http: bool,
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
                            local_access: false,
                            allow_http: false,
                        });
                    }
                }
                if matches!(event, Event::Start(_)) {
                    ensure!(stack.len() < 64, "OPML nesting is too deep");
                    stack.push(name.to_owned());
                }
            }
            Event::End(_) => {
                ensure!(stack.pop().is_some(), "Unexpected closing tag in OPML");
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
    for feed in feeds {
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

    pub fn save_cache(&self, url: &Url, feed: &CachedFeed) -> Result<()> {
        self.save_cache_tracking_growth(url, feed, &mut None)
            .map(drop)
    }

    /// Returns true when the cache writer may have evicted other feeds.
    pub fn save_cache_tracking_growth(
        &self,
        url: &Url,
        feed: &CachedFeed,
        selected: &mut Option<CacheStamp>,
    ) -> Result<bool> {
        let path = self.article_path(url);
        // A selected feed was already decoded. Reject stale edits without
        // parsing the whole file on every mark-read or delete.
        let previous = if let Some(stamp) = *selected {
            Self::check_cache(&path, stamp)?;
            stamp.size
        } else {
            Self::read_cache_file(&path)?.map_or(0, |(_, stamp)| stamp.size)
        };
        let data = cache_bytes(feed)?;
        let growing = previous < data.len() as u64;
        let saved = if growing {
            self.cache_writer()?.save_cache_data(path, &data)?
        } else {
            self.replace(&path, |file| Ok(file.write_all(&data)?))?
        };
        // The rename has committed. If stat fails, revalidate on the next edit.
        *selected = saved.metadata().ok().map(|meta| CacheStamp::new(&meta));
        Ok(growing)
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
                bytes = bytes.saturating_add(metadata.len());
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
            .map(|(_, path, size)| (path, size))
            .collect();
        Ok(CacheWriter {
            store: self,
            files,
            bytes,
        })
    }

    fn check_cache(path: &Path, expected: CacheStamp) -> Result<()> {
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
    ) -> Result<()> {
        // Only roll back a file we created. A retained or more recent cache
        // belongs to the user even if saving the subscription list fails.
        let mut created = None;
        if let RemovedCache::Saved(cache) = cache {
            let path = self.article_path(url);
            if Self::read_cache_file(&path)?.is_none() {
                let file = self
                    .cache_writer()?
                    .save_cache_data(path, &cache_bytes(cache)?)?;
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
        let mut temp =
            tempfile::NamedTempFile::new_in(path.parent().context("Missing data directory")?)?;
        write(temp.as_file_mut())?;
        temp.as_file().sync_all()?;
        Ok(temp.persist(path)?)
    }
}

fn remove_if_present(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => {
            Err(error).with_context(|| format!("Removing cached articles from {}", path.display()))
        }
    }
}

fn cache_bytes(feed: &CachedFeed) -> Result<Vec<u8>> {
    feed.validate()?;
    let data = serde_json::to_vec(feed)?;
    ensure!(
        data.len() as u64 <= MAX_ARTICLE_FILE,
        "Feed exceeds the article cache limit"
    );
    Ok(data)
}

pub enum RemovedCache {
    Missing,
    Saved(CachedFeed),
    Retained(anyhow::Error),
}

pub struct CacheWriter<'a> {
    store: &'a Store,
    files: VecDeque<(PathBuf, u64)>,
    bytes: u64,
}

impl CacheWriter<'_> {
    pub fn save_feed(&mut self, url: &Url, feed: Feed) -> Result<()> {
        let mut cached = self.store.load_cache(url)?;
        cached.refresh(feed);
        self.save_cache_data(self.store.article_path(url), &cache_bytes(&cached)?)
            .map(drop)
    }

    fn save_cache_data(&mut self, path: PathBuf, data: &[u8]) -> Result<File> {
        let size = data.len() as u64;
        let previous = self
            .files
            .iter()
            .find(|(file, _)| file == &path)
            .map_or(0, |(_, size)| *size);

        // If oversized files alone fill the budget, evicting healthy feeds
        // cannot make this write fit. Still allow non-growing replacements.
        let growth = size.saturating_sub(previous);
        if growth > 0 && self.bytes.saturating_add(growth) > MAX_ARTICLE_CACHE {
            let reserved = self
                .files
                .iter()
                .filter(|(_, len)| *len > MAX_ARTICLE_FILE)
                .fold(size, |total, (_, len)| total.saturating_add(*len));
            ensure!(
                reserved <= MAX_ARTICLE_CACHE,
                "Article cache is full. Reset oversized caches to free space."
            );
        }
        let mut index = 0;
        while growth > 0 && self.bytes.saturating_add(growth) > MAX_ARTICLE_CACHE {
            let (old_path, old_size) = self.files.get(index).context("Article cache is full")?;
            if old_path == &path {
                index += 1;
                continue;
            }
            let Ok(Some((mut older, stamp))) = Store::read_cache_file(old_path) else {
                // Keep the full size charged. Never evict unreadable history.
                index += 1;
                continue;
            };
            if stamp.size != *old_size || Store::check_cache(old_path, stamp).is_err() {
                index += 1;
                continue;
            }
            if older.has_history() {
                if !older.articles.is_empty() {
                    older.articles.clear();
                    let metadata = serde_json::to_vec(&older)?;
                    let metadata_size = metadata.len() as u64;
                    if metadata_size < *old_size {
                        self.store
                            .replace(old_path, |file| Ok(file.write_all(&metadata)?))?;
                        self.bytes -= old_size - metadata_size;
                        self.files[index].1 = metadata_size;
                    }
                }
                index += 1;
            } else {
                remove_if_present(old_path)?;
                self.bytes = self.bytes.saturating_sub(*old_size);
                self.files.remove(index);
            }
        }

        let saved = self
            .store
            .replace(&path, |file| Ok(file.write_all(data)?))?;
        if let Some(index) = self.files.iter().position(|(file, _)| file == &path) {
            self.files.remove(index);
        }
        self.bytes = self.bytes.saturating_sub(previous).saturating_add(size);
        self.files.push_back((path, size));
        Ok(saved)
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
        let input = br#"<opml version="2.0"><body><outline text="Folder">
          <outline xmlUrl="https://example.org/rss?a=1&amp;b=2" text="News &amp; notes"/>
          <outline xmlUrl="https://example.org/rss?a=1&amp;b=2#duplicate" text="Duplicate"/>
        </outline></body></opml>"#;
        let feeds = parse_opml(input)?;
        assert_eq!(feeds.len(), 1);
        assert_eq!(feeds[0].title, "News & notes");
        let mut output = Vec::new();
        write_opml(&mut output, &feeds)?;
        assert_eq!(parse_opml(&output)?, feeds);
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
                    video_id: None,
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

    fn numbered_feed(numbers: std::ops::Range<usize>) -> Feed {
        Feed {
            title: String::new(),
            articles: numbers
                .map(|number| crate::feed::Article {
                    id: format!("{number:064x}"),
                    title: number.to_string(),
                    date: None,
                    text: String::new(),
                    video_id: None,
                })
                .collect(),
        }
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
        cache.mark_read(0, true, |_| Ok(()))?;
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
            video_id: None,
        };
        let incoming = |ids: &[&str]| Feed {
            title: "Example".to_owned(),
            articles: ids.iter().map(|id| article(id)).collect(),
        };
        assert_eq!(store.load_cache(&url)?.new_count(), 0);
        store.cache_writer()?.save_feed(&url, incoming(&["1", "2"]))?;
        let mut cache = store.load_cache(&url)?;
        assert_eq!(cache.new_count(), 2);
        assert!(cache.mark_read(0, true, |_| anyhow::bail!("Saving failed")).is_err());
        assert_eq!(cache.new_count(), 2);
        cache.mark_read(0, true, |cache| store.save_cache(&url, cache))?;
        assert_eq!(store.load_cache(&url)?.new_count(), 1);
        cache.mark_read(0, false, |cache| store.save_cache(&url, cache))?;
        assert_eq!(cache.new_count(), 1);
        let deleted = cache.delete(&std::collections::BTreeSet::from([1]))?;
        store.save_cache(&url, &cache)?;
        assert_eq!(store.load_cache(&url)?.new_count(), 0);
        cache.restore(&deleted);
        store.save_cache(&url, &cache)?;
        assert_eq!(store.load_cache(&url)?.new_count(), 1);
        store.cache_writer()?.save_feed(&url, incoming(&["1", "2", "3"]))?;
        assert_eq!(store.load_cache(&url)?.new_count(), 1);
        store.cache_writer()?.save_feed(&url, incoming(&["1", "2", "3"]))?;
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
            video_id: None,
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
                .mark_read(0, true, |_| anyhow::bail!("Saving failed"))
                .is_err()
        );
        assert!(matches!(cache.status(0), crate::articles::Status::New));
        cache.mark_read(0, true, |cache| store.save_cache(&url, cache))?;
        cache.mark_read(0, false, |cache| store.save_cache(&url, cache))?;
        assert!(matches!(
            store.load_cache(&url)?.status(0),
            crate::articles::Status::Unread
        ));
        cache.mark_read(0, true, |cache| store.save_cache(&url, cache))?;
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
