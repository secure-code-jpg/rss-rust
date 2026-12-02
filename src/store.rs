use std::collections::HashSet;
use std::fmt::Write as _;
use std::fs::{self, File};
use std::io::{BufRead, Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, bail, ensure};
use quick_xml::events::{BytesDecl, BytesEnd, BytesStart, BytesText, Event};
use quick_xml::{Reader, Writer};
use sha2::{Digest, Sha256};
use url::Url;

use crate::feed::{Article, Feed};

pub const MAX_FEEDS: usize = 1_000;
pub const MAX_URL: usize = 2_048;
const MAX_OPML: u64 = 4 * 1024 * 1024;
const MAX_ARTICLE_FILE: u64 = 4 * 1024 * 1024;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Subscription {
    pub title: String,
    pub url: Url,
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

pub fn read_opml(path: &Path) -> Result<Vec<Subscription>> {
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
    parse_opml(&bytes)
}

fn parse_opml(bytes: &[u8]) -> Result<Vec<Subscription>> {
    let mut reader = Reader::from_reader(bytes);
    reader.config_mut().check_comments = true;
    let mut stack: Vec<String> = Vec::new();
    let mut saw_root = false;
    let mut saw_body = false;
    let mut feeds = Vec::new();
    let mut seen = HashSet::new();

    loop {
        let event = reader.read_event().context("Malformed OPML")?;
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
                if stack.get(1).is_some_and(|name| name == "body") && name == "outline" {
                    let mut url = None;
                    let mut title = None;
                    let mut text = None;
                    for attribute in tag.attributes() {
                        let attribute = attribute?;
                        let target = match attribute.key.local_name().as_ref() {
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
                    if let Some(url) = url {
                        let url = feed_url(&url).with_context(|| {
                            format!("Invalid URL in outline {}", feeds.len() + 1)
                        })?;
                        if seen.insert(url.clone()) {
                            ensure!(
                                feeds.len() < MAX_FEEDS,
                                "OPML contains too many subscriptions"
                            );
                            let title = title
                                .filter(|value| !value.trim().is_empty())
                                .or_else(|| text.filter(|label| label != url.as_str()))
                                .unwrap_or_default();
                            feeds.push(Subscription {
                                title: crate::feed::clean_title(&title),
                                url,
                            });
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
    let mut file = File::create(path).context("opening export file")?;
    write_opml(&mut file, feeds)?;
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
        let title = if feed.title.is_empty() {
            feed.url.as_str()
        } else {
            &feed.title
        };
        let mut outline = BytesStart::new("outline").with_attributes([
            ("type", "rss"),
            ("text", title),
            ("xmlUrl", feed.url.as_str()),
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

    pub fn subscriptions(&self) -> Result<Vec<Subscription>> {
        let path = self.directory.join("subscriptions.xml");
        if !path.try_exists()? {
            return Ok(Vec::new());
        }
        read_opml(&path)
    }

    pub fn save_subscriptions(&self, feeds: &[Subscription]) -> Result<()> {
        self.replace(&self.directory.join("subscriptions.xml"), |file| {
            write_opml(&mut *file, feeds)?;
            ensure!(
                file.metadata()?.len() <= MAX_OPML,
                "Subscription list is too large"
            );
            Ok(())
        })
    }

    fn article_path(&self, url: &Url) -> PathBuf {
        let digest = Sha256::digest(url.as_str().as_bytes());
        let mut name = String::with_capacity(69);
        for byte in digest {
            write!(name, "{byte:02x}").expect("writing to a String cannot fail");
        }
        name.push_str(".json");
        self.directory.join("articles").join(name)
    }

    pub fn articles(&self, url: &Url) -> Result<Vec<Article>> {
        let path = self.article_path(url);
        let file = match File::open(path) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error.into()),
        };
        let mut reader = std::io::BufReader::new(file.take(MAX_ARTICLE_FILE + 1));
        let feed = serde_json::from_reader::<_, Feed>(&mut reader)?;
        feed.validate()?;
        ensure!(
            reader.fill_buf()?.is_empty(),
            "Unexpected data in article cache"
        );
        Ok(feed.articles)
    }

    pub fn save_feed(&self, url: &Url, feed: &Feed) -> Result<()> {
        self.replace(&self.article_path(url), |file| {
            let mut writer = std::io::BufWriter::new(file);
            serde_json::to_writer(&mut writer, feed)?;
            writer.flush()?;
            Ok(())
        })
    }

    pub fn remove_feed(&self, url: &Url) {
        let _ = fs::remove_file(self.article_path(url));
    }

    fn replace(&self, path: &Path, write: impl FnOnce(&mut File) -> Result<()>) -> Result<()> {
        let mut temp =
            tempfile::NamedTempFile::new_in(path.parent().context("Missing data directory")?)?;
        write(temp.as_file_mut())?;
        temp.as_file().sync_all()?;
        temp.persist(path)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
