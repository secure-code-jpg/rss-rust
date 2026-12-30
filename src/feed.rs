#![forbid(unsafe_code)]

pub mod full;
mod validator;
pub use validator::Validator;

use std::fmt::Write as _;
use std::fs::File;
use std::io::Read;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use flate2::read::MultiGzDecoder;
use html5gum::{DefaultEmitter, Token, Tokenizer};
use quick_xml::{Reader, events::Event};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use ureq::http::{
    StatusCode, Uri,
    header::{ACCEPT_ENCODING, CONTENT_ENCODING, LOCATION},
};
use ureq::tls::{PemItem, RootCerts, TlsConfig, parse_pem};
use ureq::unversioned::resolver::{ResolvedSocketAddrs, Resolver};

use crate::{dns::SystemDns, proxy::ProxyRoutes, xml};
use ureq::unversioned::transport::{DefaultConnector, NextTimeout};
use url::{Host, Url};

const MAX_FEED_BYTES: u64 = xml::MAX_BYTES as u64;
pub const MAX_ARTICLES: usize = 60;
const MAX_TITLE: usize = 384;
const MAX_TEXT: usize = 12 * 1024;

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Article {
    #[serde(default)]
    pub id: String,
    pub title: String,
    pub date: Option<String>,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title_is_preview: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub video_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub article_url: Option<Url>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Feed {
    pub title: String,
    pub articles: Vec<Article>,
}

impl Feed {
    pub fn validate(&self) -> Result<()> {
        validate_articles(&self.title, &self.articles)
    }
}

pub fn valid_id(id: &str) -> bool {
    id.len() == 64
        && id
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

impl Article {
    pub fn profile_title_is_preview(&mut self) -> bool {
        // Older caches lack the source flag. Compare once, using the same
        // whitespace normalization and byte limit as the list preview.
        !self.text.is_empty()
            && *self.title_is_preview.get_or_insert_with(|| {
                self.title == self.text || self.title == clean_title(&self.text)
            })
    }

    /// Build a link only from a validated YouTube ID, never a feed-supplied URL.
    pub fn video_url(&self) -> Option<String> {
        let id = self.video_id.as_deref().filter(|id| valid_video_id(id))?;
        Some(format!("https://www.youtube.com/watch?v={id}"))
    }

    pub fn fingerprint(&self) -> String {
        fields_hash(&[
            "content",
            &self.title,
            self.date.as_deref().unwrap_or(""),
            &self.text,
        ])
    }
}

fn fields_hash(fields: &[&str]) -> String {
    let mut hash = Sha256::new();
    for field in fields {
        hash.update((field.len() as u64).to_be_bytes());
        hash.update(field.as_bytes());
    }
    let mut id = String::with_capacity(64);
    for byte in hash.finalize() {
        write!(&mut id, "{byte:02x}").expect("writing to a String cannot fail");
    }
    id
}

pub fn validate_articles(title: &str, articles: &[Article]) -> Result<()> {
    ensure!(
        title.len() <= MAX_TITLE && plain(title),
        "Invalid feed title"
    );
    ensure!(articles.len() <= MAX_ARTICLES, "Too many articles");
    for article in articles {
        ensure!(
            (article.id.is_empty() || valid_id(&article.id))
                && article.title.len() <= MAX_TITLE
                && plain(&article.title)
                && article.video_id.as_deref().is_none_or(valid_video_id)
                && article.article_url.as_ref().is_none_or(|url| {
                    article.video_id.is_none()
                        && article.title_is_preview.is_none()
                        && full::eligible(url)
                })
                && article.text.len() <= MAX_TEXT
                && plain(&article.text)
                && article
                    .date
                    .as_ref()
                    .is_none_or(|date| date.len() <= 32 && plain(date)),
            "Invalid article data"
        );
    }
    Ok(())
}

fn display_character(character: char) -> bool {
    !character.is_control()
        && !matches!(character, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' | '\u{fffe}' | '\u{ffff}')
}

fn plain(text: &str) -> bool {
    if text.is_ascii() {
        // A non-short-circuiting scan lets the compiler check several bytes at once.
        return text
            .bytes()
            .fold(true, |ok, b| ok & (b == b'\n' || !b.is_ascii_control()));
    }
    text.chars()
        .all(|character| character == '\n' || display_character(character))
}

pub fn clean_title(title: &str) -> String {
    let mut result = String::with_capacity(title.len().min(MAX_TITLE));
    for word in title.split_whitespace() {
        let before_word = result.len();
        if !result.is_empty() && result.len() < MAX_TITLE {
            result.push(' ');
        }
        let start = result.len();
        push_chars(&mut result, word, MAX_TITLE, false);
        if result.len() == start {
            result.truncate(before_word);
        }
        if result.len() >= MAX_TITLE.saturating_sub(3) {
            break;
        }
    }
    result
}

fn push_chars(output: &mut String, text: &str, limit: usize, allow_lines: bool) {
    for character in text.chars() {
        if output.len() + character.len_utf8() > limit {
            break;
        }
        if display_character(character) || (allow_lines && character == '\n') {
            output.push(character);
        } else if character == '\t' {
            output.push(' ');
        }
    }
}

fn visible_html(html: &str) -> String {
    let mut emitter = DefaultEmitter::<()>::default();
    emitter.naively_switch_states(true);
    let mut output = String::new();
    let mut ignored = Vec::new();

    for token in Tokenizer::new_with_emitter(html, emitter)
        .map(|token| token.unwrap_or_else(|never| match never {}))
    {
        match token {
            Token::StartTag(tag) => {
                let name: &[u8] = tag.name.as_ref();
                if matches!(
                    name,
                    b"script"
                        | b"style"
                        | b"template"
                        | b"iframe"
                        | b"svg"
                        | b"audio"
                        | b"video"
                        | b"noscript"
                ) && (!tag.self_closing || matches!(name, b"script" | b"style" | b"iframe"))
                {
                    if ignored.len() == 32 {
                        break;
                    }
                    ignored.push(tag.name);
                } else if ignored.is_empty() {
                    line_break(&mut output, name);
                }
            }
            Token::EndTag(tag) => {
                if ignored.last() == Some(&tag.name) {
                    ignored.pop();
                } else if ignored.is_empty() {
                    line_break(&mut output, tag.name.as_ref());
                }
            }
            Token::String(text) if ignored.is_empty() => {
                let text = String::from_utf8_lossy(text.value.as_ref());
                for (index, paragraph) in text.split("\n\n").enumerate() {
                    if index != 0 {
                        line_break(&mut output, b"p");
                    }
                    for character in paragraph.chars() {
                        if output.len() + character.len_utf8() > MAX_TEXT {
                            break;
                        }
                        if character.is_whitespace() {
                            if !output.is_empty() && !output.ends_with([' ', '\n']) {
                                output.push(' ');
                            }
                        } else if display_character(character) {
                            output.push(character);
                        }
                    }
                    if output.len() >= MAX_TEXT.saturating_sub(3) {
                        break;
                    }
                }
            }
            _ => {}
        }
        if output.len() >= MAX_TEXT.saturating_sub(3) {
            break;
        }
    }
    output.trim().to_owned()
}

fn line_break(output: &mut String, name: &[u8]) {
    let count = match name {
        b"br" | b"li" | b"tr" => 1,
        b"p" | b"div" | b"blockquote" | b"pre" | b"h1" | b"h2" | b"h3" | b"h4" => 2,
        _ => return,
    };
    if output.ends_with(' ') {
        output.pop();
    }
    if !output.is_empty() {
        let trailing = output
            .bytes()
            .rev()
            .take_while(|byte| *byte == b'\n')
            .count();
        for _ in trailing..count {
            output.push('\n');
        }
    }
}

fn text_content(value: &str, kind: &str) -> String {
    match kind.split(';').next().unwrap_or("").trim() {
        "text/html" | "application/xhtml+xml" => visible_html(value),
        "text/plain" => {
            let mut plain = String::with_capacity(value.len().min(MAX_TEXT));
            push_chars(&mut plain, value, MAX_TEXT, true);
            plain.trim().to_owned()
        }
        _ => String::new(),
    }
}

fn feed_title(value: &feed_rs::model::Text) -> String {
    clean_title(&text_content(&value.content, value.content_type.as_ref()))
}

fn validate_xml(body: &[u8]) -> Result<()> {
    let mut reader = Reader::from_reader(body);
    let mut depth = 0;
    let mut elements = 0;
    let mut saw_root = false;

    loop {
        let event = reader.read_event().context("Malformed feed XML")?;
        xml::check_declaration(&event, reader.buffer_position())?;
        match event {
            Event::Start(ref tag) | Event::Empty(ref tag) => {
                for (index, attribute) in tag.attributes().enumerate() {
                    ensure!(
                        index < xml::MAX_ATTRIBUTES,
                        "Too many attributes on a feed element"
                    );
                    attribute.context("Invalid feed XML attribute")?;
                }
                if depth == 0 {
                    ensure!(
                        !saw_root && matches!(tag.local_name().as_ref(), "rss" | "RDF" | "feed"),
                        "Response is not an RSS or Atom feed"
                    );
                    saw_root = true;
                }
                elements += 1;
                ensure!(elements <= 100_000, "Feed has too many XML elements");
                if matches!(event, Event::Start(_)) {
                    depth += 1;
                    ensure!(depth <= 64, "Feed XML nesting is too deep");
                }
            }
            Event::End(_) => {
                ensure!(depth > 0, "Invalid feed XML end tag");
                depth -= 1;
            }
            Event::DocType(_) => bail!("Feed document types are disabled"),
            Event::Text(text) if depth == 0 => {
                ensure!(
                    text.as_ref().bytes().all(|byte| byte.is_ascii_whitespace()),
                    "Text outside the feed"
                );
            }
            Event::CData(_) | Event::GeneralRef(_) if depth == 0 => {
                bail!("Content outside the feed")
            }
            Event::Eof => break,
            _ => {}
        }
    }
    ensure!(saw_root && depth == 0, "Incomplete feed XML");
    Ok(())
}

fn valid_youtube_id(value: &str, length: usize) -> bool {
    value.len() == length
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

fn valid_video_id(value: &str) -> bool {
    valid_youtube_id(value, 11)
}

fn valid_channel_id(value: &str) -> bool {
    value.starts_with("UC") && valid_youtube_id(value, 24)
}

fn youtube_host(url: &Url) -> bool {
    matches!(url.host_str(), Some("www.youtube.com" | "youtube.com"))
}

// The feed identifies Shorts with a /shorts/ link. Use the link only as
// metadata: never follow it, and require the validated entry's own video ID.
fn youtube_shorts_link(href: &str, video_id: &str) -> bool {
    let Ok(url) = Url::parse(href) else {
        return false;
    };
    youtube_host(&url)
        && matches!(url.scheme(), "http" | "https")
        && url.port().is_none()
        && url.username().is_empty()
        && url.password().is_none()
        && url
            .path()
            .strip_prefix("/shorts/")
            .is_some_and(|path| path.strip_suffix('/').unwrap_or(path) == video_id)
}

/// Recognize channel URLs and feed URLs, including legacy saved HTTP URLs.
/// Fetching always normalizes these to the public HTTPS feed endpoint.
pub fn youtube_channel_id(url: &Url) -> Option<&str> {
    if !youtube_host(url)
        || !matches!(url.scheme(), "http" | "https")
        || url.port().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some()
    {
        return None;
    }
    let path = url.path().strip_suffix('/').unwrap_or(url.path());
    let id = if url.path() == "/feeds/videos.xml" {
        url.query()?.strip_prefix("channel_id=")?
    } else if url.query().is_none() {
        path.strip_prefix("/channel/")?
    } else {
        return None;
    };
    valid_channel_id(id).then_some(id)
}

fn youtube_feed_channel_id(url: &Url) -> Option<&str> {
    if url.scheme() != "https" || url.path() != "/feeds/videos.xml" {
        return None;
    }
    youtube_channel_id(url)
}

/// Reject unsupported channel inputs when adding a new subscription. Keep
/// normalization of existing subscriptions and OPML non-destructive.
pub fn new_subscription_url(url: Url) -> Result<Url> {
    if youtube_host(&url) && youtube_channel_id(&url).is_none() {
        let path = url.path();
        let playlist = path == "/feeds/videos.xml"
            && url
                .query()
                .is_some_and(|query| query.starts_with("playlist_id="));
        ensure!(
            playlist,
            "Use a YouTube channel ID URL or its Atom feed (handles are not resolved)"
        );
    }
    profile_feed_url(url)
}

fn parse(body: &[u8], url: &Url) -> Result<Feed> {
    let body = xml::utf8(body).context("Decoding feed XML")?;
    validate_xml(body.as_bytes())?;
    let parsed = feed_rs::parser::Builder::new()
        .base_uri(Some(url.as_str()))
        // Missing IDs fall back to a stable article link or the displayed content.
        .id_generator(|_, _, _| String::new())
        .build()
        .parse(body.as_bytes())
        .context("Reading RSS or Atom feed")?;
    let channel = youtube_feed_channel_id(url);
    if let Some(channel) = channel {
        // Public YouTube Atom feeds have used both full and shortened channel IDs.
        let id = parsed.id.strip_prefix("yt:channel:");
        ensure!(
            id == Some(channel) || id == channel.strip_prefix("UC"),
            "YouTube feed channel ID does not match the subscription"
        );
    }
    let title = parsed.title.as_ref().map(feed_title).unwrap_or_default();
    let youtube = channel.is_some();
    let profile = is_profile_feed(url);
    let had_entries = !parsed.entries.is_empty();
    let mut valid_youtube_entry = false;
    let articles: Vec<_> = parsed
        .entries
        .into_iter()
        .take(MAX_ARTICLES)
        .filter_map(|entry| {
            let video_id = if youtube {
                // The Atom entry ID is stable across title and metadata edits.
                // Discard malformed entries instead of trusting arbitrary links.
                let id = entry
                    .id
                    .strip_prefix("yt:video:")
                    .filter(|id| valid_video_id(id))?;
                valid_youtube_entry = true;
                if entry.links.iter().any(|link| {
                    link.rel.as_deref().is_none_or(|rel| rel == "alternate")
                        && youtube_shorts_link(&link.href, id)
                }) {
                    return None;
                }
                Some(id.to_owned())
            } else {
                None
            };
            let id = if !entry.id.is_empty() {
                fields_hash(&["entry", &entry.id])
            } else if let Some(link) = entry
                .links
                .iter()
                .find(|link| link.rel.as_deref().is_none_or(|rel| rel == "alternate"))
            {
                fields_hash(&["link", &link.href])
            } else {
                String::new()
            };
            let title = entry.title.as_ref().map(feed_title).unwrap_or_default();
            let date = entry
                .published
                .or(entry.updated)
                .map(|date| date.strftime("%Y-%m-%d").to_string());
            let text = if youtube {
                String::new()
            } else {
                entry
                    .content
                    .and_then(|content| {
                        let body = content.body?;
                        let text = text_content(&body, content.content_type.as_ref());
                        (!text.is_empty()).then_some(text)
                    })
                    .or_else(|| {
                        entry.summary.map(|summary| {
                            text_content(&summary.content, summary.content_type.as_ref())
                        })
                    })
                    .unwrap_or_default()
            };
            let title_is_preview = profile.then_some(title.is_empty() && !text.is_empty());
            let title = if title.is_empty() {
                let preview = clean_title(&text);
                if preview.is_empty() {
                    if youtube {
                        "Untitled video".to_owned()
                    } else {
                        "Untitled article".to_owned()
                    }
                } else {
                    preview
                }
            } else {
                title
            };
            let article_url = if youtube || profile {
                None
            } else {
                entry.links.iter().find_map(|link| full::link(url, link))
            };
            let mut article = Article {
                article_url,
                id,
                title,
                date,
                text,
                title_is_preview,
                video_id,
            };
            if article.id.is_empty() {
                article.id = article.fingerprint();
            }
            Some(article)
        })
        .collect();
    ensure!(
        !youtube || !had_entries || valid_youtube_entry,
        "YouTube feed contains no valid video IDs"
    );
    let feed = Feed { title, articles };
    feed.validate()?;
    Ok(feed)
}

fn public_ip(address: IpAddr) -> bool {
    match address {
        IpAddr::V4(address) => {
            let [a, b, c, _] = address.octets();
            !address.is_private()
                && !address.is_loopback()
                && !address.is_link_local()
                && !address.is_documentation()
                && !matches!(
                    (a, b, c),
                    (0, _, _)
                        | (100, 64..=127, _)
                        | (192, 0, 0)
                        | (192, 88, 99)
                        | (198, 18..=19, _)
                        | (224..=255, _, _)
                )
        }
        IpAddr::V6(_) => false,
    }
}

pub fn local_candidate(url: &Url) -> bool {
    match url.host() {
        Some(Host::Ipv4(address)) => local_ip(address.into()),
        Some(Host::Domain(name)) => {
            let name = name.trim_end_matches('.');
            name == "localhost" || name.ends_with(".local") || name.ends_with(".home.arpa")
        }
        Some(Host::Ipv6(_)) | None => false,
    }
}

fn local_ip(address: IpAddr) -> bool {
    match address {
        IpAddr::V4(address) => address.is_private() || address.is_loopback(),
        IpAddr::V6(_) => false,
    }
}

fn profile_path(path: &str) -> bool {
    path.strip_prefix("/@").is_some_and(|name| {
        !name.is_empty()
            && name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
    })
}

pub fn is_profile_feed(url: &Url) -> bool {
    let path = url.path().strip_suffix('/').unwrap_or(url.path());
    !youtube_host(url)
        && url.query().is_none()
        && profile_path(path.strip_suffix(".rss").unwrap_or(path))
}

pub fn profile_feed_url(mut url: Url) -> Result<Url> {
    if let Some(channel) = youtube_channel_id(&url) {
        return crate::store::feed_url(&format!(
            "https://www.youtube.com/feeds/videos.xml?channel_id={channel}"
        ));
    }
    // Never treat a YouTube handle as a Mastodon profile. Preserve other
    // existing YouTube feed URLs, including playlists, during OPML round trips.
    if youtube_host(&url) {
        return Ok(url);
    }
    let path = url.path().strip_suffix('/').unwrap_or(url.path());
    if url.query().is_some() || !profile_path(path) {
        return Ok(url);
    }
    url.set_path(&format!("{path}.rss"));
    crate::store::feed_url(url.as_str())
}

pub fn public_http_candidate(url: &Url) -> bool {
    url.scheme() == "http"
        && youtube_channel_id(url).is_none()
        && matches!(url.host(), Some(Host::Domain(_) | Host::Ipv4(_)))
        && !local_candidate(url)
}

fn initial_fetch_url(original: &Url, allow_http: bool) -> Result<Url> {
    let mut url = profile_feed_url(original.clone())?;
    if public_http_candidate(original) && !allow_http {
        url.set_scheme("https")
            .map_err(|()| anyhow::anyhow!("Could not upgrade feed URL to HTTPS"))?;
    }
    Ok(url)
}

fn http_permitted(original: &Url, current: &Url, allow_local: bool, allow_http: bool) -> bool {
    current.scheme() == "https"
        || (current.origin() == original.origin() && (allow_local || allow_http))
}

fn redirect_url(current: &Url, location: &str) -> Result<Url> {
    let next = current.join(location).context("Invalid feed redirect")?;
    let next = crate::store::feed_url(next.as_str())?;
    ensure!(
        current.scheme() != "https" || next.scheme() == "https",
        "HTTPS feed attempted to redirect to HTTP"
    );
    Ok(next)
}

fn decode_gzip(bytes: &[u8]) -> Result<Vec<u8>> {
    let mut decoded = Vec::new();
    MultiGzDecoder::new(bytes)
        .take(MAX_FEED_BYTES + 1)
        .read_to_end(&mut decoded)
        .context("Decoding gzip feed")?;
    ensure!(
        decoded.len() as u64 <= MAX_FEED_BYTES,
        "Decoded feed is too large"
    );
    Ok(decoded)
}

pub enum Update {
    Fresh(Feed, Option<Validator>),
    Unchanged,
}

pub struct Download {
    pub validator: Option<Validator>,
    pub url: Url,
    pub gzip: bool,
    pub bytes: Vec<u8>,
}

pub fn parse_download(bytes: &[u8], url: &Url, gzip: bool) -> Result<Feed> {
    if gzip {
        parse(&decode_gzip(bytes)?, url)
    } else {
        parse(bytes, url)
    }
}

pub enum Target {
    Feed {
        local_access: bool,
        allow_http: bool,
        validator: Option<Validator>,
    },
    Article,
}

pub struct Network {
    dns: Arc<SystemDns>,
    proxies: ProxyRoutes,
    tls: TlsConfig,
}

impl Network {
    pub fn load() -> Self {
        Self {
            dns: Arc::new(SystemDns::load()),
            proxies: ProxyRoutes::load(|name| std::env::var_os(name)),
            tls: load_tls(),
        }
    }

    pub fn download(&self, original: &Url, target: Target) -> Result<Option<Download>> {
        let (local_access, allow_http, article, validator) = match target {
            Target::Article => {
                ensure!(full::eligible(original), "Invalid article URL");
                (false, false, true, None)
            }
            Target::Feed {
                local_access,
                allow_http,
                validator,
            } => (local_access, allow_http, false, validator),
        };
        let deadline = Instant::now() + Duration::from_secs(22);
        let allow_http = allow_http && public_http_candidate(original);
        let mut url = if article {
            original.clone()
        } else {
            initial_fetch_url(original, allow_http)?
        };
        let initial_port = url
            .port_or_known_default()
            .context("Feed URL has no port")?;
        let feed_ports = [80, 443, initial_port];
        for hop in 0..=4 {
            ensure!(
                !matches!(url.host(), Some(Host::Ipv6(_))),
                "IPv6 feed addresses are disabled"
            );
            let allow_local =
                local_access && local_candidate(original) && url.origin() == original.origin();
            ensure!(
                !local_candidate(&url) || allow_local,
                "This local feed requires approval"
            );
            ensure!(
                http_permitted(original, &url, allow_local, allow_http),
                "Unencrypted redirects to another origin are blocked"
            );
            let host = url.host_str().context("Feed URL has no host")?;
            let port = url
                .port_or_known_default()
                .context("Feed URL has no port")?;
            ensure!(
                feed_ports.contains(&port),
                "Redirect uses a different nonstandard port"
            );
            let uri: Uri = url.as_str().parse().context("Invalid HTTP feed URL")?;
            let proxy = self.proxies.select(&uri, allow_local)?;
            if hop == 0 {
                // Landlock cannot be widened later. HTTP is confined to the
                // initial origin, but HTTPS redirects may leave NO_PROXY.
                let mut ports = std::collections::BTreeSet::from([80, 443, initial_port, 53]);
                ports.extend(proxy.map(ureq::Proxy::port));
                if youtube_channel_id(original).is_none() {
                    ports.extend(self.proxies.https_port());
                }
                crate::sandbox::restrict_download_ports(ports);
            }
            let lookup_deadline = deadline.min(Instant::now() + Duration::from_secs(6));
            let addresses: Vec<SocketAddr> = self
                .dns
                .resolve(host, lookup_deadline)
                .into_iter()
                .filter(|address| public_ip(*address) || (allow_local && local_ip(*address)))
                .take(16)
                .map(|address| SocketAddr::new(address, port))
                .collect();
            ensure!(
                !addresses.is_empty(),
                "No permitted IPv4 address for {host}"
            );

            let remaining = deadline.saturating_duration_since(Instant::now());
            ensure!(!remaining.is_zero(), "Feed request timed out");
            let config = ureq::Agent::config_builder()
                .proxy(proxy.cloned())
                .tls_config(self.tls.clone())
                .https_only(url.scheme() == "https")
                .max_redirects(0)
                .max_redirects_will_error(false)
                .max_response_header_size(48 * 1024)
                .max_idle_connections(0)
                .timeout_global(Some(remaining))
                .timeout_connect(Some(Duration::from_secs(8)))
                .user_agent(concat!("Plain RSS/", env!("CARGO_PKG_VERSION")))
                .build();
            let agent = ureq::Agent::with_parts(
                config,
                DefaultConnector::default(),
                RequestResolver {
                    addresses,
                    dns: self.dns.clone(),
                    deadline,
                },
            );
            let accept = if article {
                "text/html, application/xhtml+xml"
            } else {
                "application/rss+xml, application/atom+xml, application/xml, text/xml, */*;q=0.1"
            };
            let request = agent
                .get(uri)
                .header("Accept", accept)
                .header(ACCEPT_ENCODING, "gzip, identity");
            let condition = validator.as_ref().and_then(|v| v.header(original, &url));
            let response = match condition {
                Some((name, value)) => request.header(name, value),
                None => request,
            }
            .call();
            let mut response = if proxy.is_some() {
                response.map_err(|error| match error {
                    ureq::Error::StatusCode(code) => anyhow::anyhow!("Feed returned HTTP {code}"),
                    _ => crate::proxy::ProxyError::RequestFailed.into(),
                })?
            } else {
                response.context("Fetching feed")?
            };
            if matches!(
                response.status(),
                StatusCode::MOVED_PERMANENTLY
                    | StatusCode::FOUND
                    | StatusCode::SEE_OTHER
                    | StatusCode::TEMPORARY_REDIRECT
                    | StatusCode::PERMANENT_REDIRECT
            ) {
                ensure!(hop < 4, "Too many feed redirects");
                let location = response
                    .headers()
                    .get(LOCATION)
                    .context("Redirect has no destination")?;
                let next = redirect_url(&url, location.to_str()?)?;
                if article {
                    ensure!(full::eligible(&next), "Blocked article redirect");
                }
                if let Some(channel) = youtube_channel_id(original) {
                    ensure!(
                        youtube_feed_channel_id(&next) == Some(channel)
                            && next.origin() == url.origin(),
                        "YouTube channel feed redirect leaves its endpoint"
                    );
                }
                url = next;
                continue;
            }

            if response.status() == StatusCode::NOT_MODIFIED {
                ensure!(condition.is_some(), "Unexpected HTTP 304");
                return Ok(None);
            }
            ensure!(
                response.status().is_success(),
                "Feed returned HTTP {}",
                response.status()
            );
            if article {
                let mut types = response.headers().get_all("Content-Type").iter();
                let mime = types.next().context("Missing article content type")?;
                ensure!(
                    types.next().is_none() && full::html_type(mime.to_str()?),
                    "The publisher did not return HTML"
                );
            }
            let mut encodings = response.headers().get_all(CONTENT_ENCODING).iter();
            let encoding = encodings.next().map(|value| value.to_str()).transpose()?;
            ensure!(
                encodings.next().is_none(),
                "Multiple feed content encodings"
            );
            let gzip = match encoding.map(str::trim) {
                Some(encoding) if encoding.eq_ignore_ascii_case("gzip") => true,
                Some(encoding) if !encoding.eq_ignore_ascii_case("identity") => {
                    bail!("Unsupported feed content encoding")
                }
                _ => false,
            };
            let bytes = response
                .body_mut()
                .with_config()
                .limit(MAX_FEED_BYTES)
                .read_to_vec()
                .context("Reading feed response")?;
            let validator = if !article && response.status() == StatusCode::OK {
                Validator::from_headers(original, &url, response.headers())
            } else {
                None
            };
            return Ok(Some(Download {
                url,
                gzip,
                bytes,
                validator,
            }));
        }
        unreachable!("the redirect limit is enforced in the loop")
    }
}

fn load_tls() -> TlsConfig {
    // Certificates are read at worker startup, before the file-open syscall filter.
    let requested = std::env::var_os("SSL_CERT_FILE").map(std::path::PathBuf::from);
    let system = [
        std::path::PathBuf::from("/etc/ssl/certs/ca-certificates.crt"),
        std::path::PathBuf::from("/etc/pki/tls/certs/ca-bundle.crt"),
    ];
    for path in requested.into_iter().chain(system) {
        let Ok(file) = File::open(path) else { continue };
        let mut pem = Vec::new();
        if file.take(1024 * 1024 + 1).read_to_end(&mut pem).is_err() || pem.len() > 1024 * 1024 {
            continue;
        }
        let certs: Vec<_> = parse_pem(&pem)
            .filter_map(|item| match item {
                Ok(PemItem::Certificate(cert)) => Some(cert),
                _ => None,
            })
            .collect();
        if !certs.is_empty() {
            return TlsConfig::builder()
                .root_certs(RootCerts::from(certs))
                .build();
        }
    }
    TlsConfig::default()
}

#[derive(Debug)]
struct RequestResolver {
    addresses: Vec<SocketAddr>,
    dns: Arc<SystemDns>,
    deadline: Instant,
}

impl Resolver for RequestResolver {
    fn resolve(
        &self,
        uri: &Uri,
        config: &ureq::config::Config,
        timeout: NextTimeout,
    ) -> Result<ResolvedSocketAddrs, ureq::Error> {
        let mut result = self.empty();
        if let Some(proxy) = config.proxy() {
            if proxy.uri() != uri {
                return Err(ureq::Error::HostNotFound);
            }
            let host = proxy.host();
            let port = proxy.port();
            let budget = self
                .deadline
                .saturating_duration_since(Instant::now())
                .min(*timeout.after);
            let deadline = Instant::now() + budget;
            for address in self.dns.resolve(host, deadline).into_iter().take(16) {
                result.push(SocketAddr::new(address, port));
            }
        } else {
            for address in &self.addresses {
                result.push(*address);
            }
        }
        if result.is_empty() {
            Err(ureq::Error::HostNotFound)
        } else {
            Ok(result)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proxy_follows_upgrades_and_redirects() -> Result<()> {
        let routes = ProxyRoutes::load(|name| match name {
            "HTTP_PROXY" => Some("plain.invalid:8001".into()),
            "HTTPS_PROXY" => Some("secure.invalid:8002".into()),
            "NO_PROXY" => Some("direct.invalid".into()),
            _ => None,
        });
        let port = |url: &Url| -> Result<Option<u16>> {
            let uri = url.as_str().parse()?;
            Ok(routes.select(&uri, false)?.map(ureq::Proxy::port))
        };
        let original = Url::parse("http://news.invalid/feed")?;
        assert_eq!(port(&initial_fetch_url(&original, false)?)?, Some(8002));
        let http = initial_fetch_url(&original, true)?;
        assert_eq!(port(&http)?, Some(8001));
        let https = redirect_url(&http, "https://next.invalid/feed")?;
        assert_eq!(port(&https)?, Some(8002));
        let direct = redirect_url(&https, "https://direct.invalid/feed")?;
        assert_eq!(port(&direct)?, None);
        assert_eq!(port(&redirect_url(&direct, https.as_str())?)?, Some(8002));
        Ok(())
    }

    #[test]
    fn public_http_upgrades_and_exceptions_stay_on_the_original_origin() -> Result<()> {
        let public = Url::parse("http://example.org/feed")?;
        let upgraded = initial_fetch_url(&public, false)?;
        assert_eq!(upgraded.as_str(), "https://example.org/feed");
        assert_eq!(initial_fetch_url(&public, true)?, public);
        assert!(http_permitted(&public, &upgraded, false, false));
        assert!(!http_permitted(&public, &public, false, false));
        assert!(http_permitted(&public, &public.join("/next")?, false, true));
        assert!(!http_permitted(
            &public,
            &public.join("http://example.org:8080/next")?,
            false,
            true
        ));

        let local = Url::parse("http://localhost:9000/feed")?;
        assert_eq!(initial_fetch_url(&local, false)?, local);
        assert!(http_permitted(&local, &local, true, false));
        Ok(())
    }

    #[test]
    fn profile_previews_keep_list_text_and_distinguish_supplied_titles() -> Result<()> {
        let url = Url::parse("https://example.org/@writer.rss")?;
        let mut feed = parse(
            br#"<rss version="2.0"><channel><title>Posts</title>
            <item><description>Post text</description></item>
            <item><title>Headline</title><description>Headline</description></item>
            </channel></rss>"#,
            &url,
        )?;
        let post = &mut feed.articles[0];
        assert_eq!(post.title, "Post text");
        assert!(post.profile_title_is_preview());
        assert_eq!(post.text, "Post text");
        assert!(!feed.articles[1].profile_title_is_preview());

        let mut old: Article =
            serde_json::from_str(r#"{"title":"Two lines","text":"Two\nlines"}"#)?;
        let id = old.fingerprint();
        assert!(old.profile_title_is_preview());
        assert_eq!(old.fingerprint(), id);
        assert!(!is_profile_feed(&Url::parse(
            "https://example.org/news.rss"
        )?));
        Ok(())
    }

    #[test]
    fn mastodon_profile_changes_only_the_path() -> Result<()> {
        let profile = Url::parse("https://example.org:8443/@Account_Name/")?;
        let rss = profile_feed_url(profile.clone())?;
        assert_eq!(rss.path(), "/@Account_Name.rss");
        assert_eq!(rss.origin(), profile.origin());
        for value in [
            "https://example.org/@name.rss",
            "https://example.org/@name/123",
            "https://example.org/@name?feed=rss",
            "https://example.org/feed",
        ] {
            let url = Url::parse(value)?;
            assert_eq!(profile_feed_url(url.clone())?, url);
        }
        Ok(())
    }

    #[test]
    fn normalizes_youtube_channel_subscriptions() -> Result<()> {
        let expected = Url::parse(
            "https://www.youtube.com/feeds/videos.xml?channel_id=UCabcdefghijklmnopqrstuv",
        )?;
        for input in [
            "https://youtube.com/channel/UCabcdefghijklmnopqrstuv/",
            "http://www.youtube.com/channel/UCabcdefghijklmnopqrstuv",
            expected.as_str(),
        ] {
            assert_eq!(profile_feed_url(Url::parse(input)?)?, expected);
        }
        assert_eq!(
            youtube_channel_id(&expected),
            Some("UCabcdefghijklmnopqrstuv")
        );
        for input in [
            "https://www.youtube.com/@example",
            "https://www.youtube.com/channel/UCshort",
            "https://www.youtube.com:8443/channel/UCabcdefghijklmnopqrstuv",
            "https://www.youtube.com/feeds/videos.xml?channel_id=UCabcdefghijklmnopqrstuv&other=1",
        ] {
            let url = Url::parse(input)?;
            assert!(new_subscription_url(url.clone()).is_err());
            assert_eq!(profile_feed_url(url.clone())?, url);
        }
        let other = Url::parse(
            "https://youtube.com.example.org/feeds/videos.xml?channel_id=UCabcdefghijklmnopqrstuv",
        )?;
        assert!(youtube_channel_id(&other).is_none());
        let legacy =
            Url::parse("http://youtube.com/feeds/videos.xml?channel_id=UCabcdefghijklmnopqrstuv")?;
        assert_eq!(youtube_channel_id(&legacy), youtube_channel_id(&expected));
        assert!(!public_http_candidate(&legacy));
        assert_eq!(initial_fetch_url(&legacy, true)?, expected);
        Ok(())
    }

    #[test]
    fn youtube_shorts_links_require_the_matching_id_and_host() {
        let id = "AbCdEf_12-3";
        for href in [
            "https://www.youtube.com/shorts/AbCdEf_12-3",
            "https://youtube.com/shorts/AbCdEf_12-3/?feature=share",
        ] {
            assert!(youtube_shorts_link(href, id), "{href}");
        }
        for href in [
            "https://www.youtube.com/watch?v=AbCdEf_12-3",
            "https://www.youtube.com/shorts/ZbCdEf_12-3",
            "https://youtube.com.example.org/shorts/AbCdEf_12-3",
            "https://youtube.com:8443/shorts/AbCdEf_12-3",
            "https://user@youtube.com/shorts/AbCdEf_12-3",
            "https://youtube.com/shorts/AbCdEf_12-3/extra",
            "not a URL",
        ] {
            assert!(!youtube_shorts_link(href, id), "{href}");
        }
    }

    #[test]
    fn youtube_feed_filters_shorts_without_rejecting_empty_results() -> Result<()> {
        let url = Url::parse(
            "https://www.youtube.com/feeds/videos.xml?channel_id=UCabcdefghijklmnopqrstuv",
        )?;
        let shorts = r#"<entry><id>yt:video:AbCdEf_12-3</id><title>Short</title>
            <updated>2026-01-02T00:00:00Z</updated>
            <link rel="alternate" href="https://www.youtube.com/shorts/AbCdEf_12-3"/>
          </entry>"#;
        let regular = r#"<entry><id>yt:video:ZbCdEf_12-3</id><title>Regular #shorts</title>
            <updated>2026-01-02T00:00:00Z</updated>
            <link rel="alternate" href="https://www.youtube.com/watch?v=ZbCdEf_12-3"/>
          </entry>"#;
        let xml = |entries: &str| {
            format!(
                r#"<feed xmlns="http://www.w3.org/2005/Atom">
                <id>yt:channel:abcdefghijklmnopqrstuv</id><title>Channel</title>
                <updated>2026-01-02T00:00:00Z</updated>{entries}</feed>"#
            )
        };
        let feed = parse(xml(&format!("{shorts}{regular}")).as_bytes(), &url)?;
        assert_eq!(feed.articles.len(), 1);
        assert_eq!(feed.articles[0].video_id.as_deref(), Some("ZbCdEf_12-3"));
        assert!(parse(xml(shorts).as_bytes(), &url)?.articles.is_empty());
        let invalid = shorts.replace("yt:video:AbCdEf_12-3", "yt:video:invalid");
        assert!(parse(xml(&invalid).as_bytes(), &url).is_err());
        // Ordinary RSS/Atom subscriptions are not filtered by YouTube rules.
        let ordinary = Url::parse("https://example.org/feed")?;
        assert_eq!(parse(xml(shorts).as_bytes(), &ordinary)?.articles.len(), 1);
        Ok(())
    }

    #[test]
    fn youtube_feed_keeps_only_valid_video_links() -> Result<()> {
        let bytes = br#"<feed xmlns="http://www.w3.org/2005/Atom"
          xmlns:yt="http://www.youtube.com/xml/schemas/2015"
          xmlns:media="http://search.yahoo.com/mrss/">
          <id>yt:channel:abcdefghijklmnopqrstuv</id><title>Channel</title>
          <yt:channelId>abcdefghijklmnopqrstuv</yt:channelId>
          <updated>2026-01-02T00:00:00Z</updated>
          <entry><id>yt:video:AbCdEf_12-3</id><title>Video</title>
            <published>2026-01-01T00:00:00Z</published>
            <updated>2026-01-02T00:00:00Z</updated>
            <link rel="alternate" href="https://example.org/untrusted"/>
            <summary>Do not retain this description.</summary>
            <media:group><media:thumbnail url="https://example.org/thumbnail"/>
              <media:description>Ignore media description</media:description>
            </media:group>
          </entry>
          <entry><id>yt:video:invalid</id><title>Bad ID</title>
            <updated>2026-01-02T00:00:00Z</updated>
          </entry>
        </feed>"#;
        let url = Url::parse(
            "https://www.youtube.com/feeds/videos.xml?channel_id=UCabcdefghijklmnopqrstuv",
        )?;
        let feed = parse(bytes, &url)?;
        assert_eq!(feed.articles.len(), 1);
        let article = &feed.articles[0];
        assert_eq!(article.title, "Video");
        assert_eq!(article.date.as_deref(), Some("2026-01-01"));
        assert!(article.text.is_empty());
        assert_eq!(
            article.video_url().as_deref(),
            Some("https://www.youtube.com/watch?v=AbCdEf_12-3")
        );
        assert_eq!(article.id, fields_hash(&["entry", "yt:video:AbCdEf_12-3"]));
        let full_id = std::str::from_utf8(bytes)?.replace(
            "yt:channel:abcdefghijklmnopqrstuv",
            "yt:channel:UCabcdefghijklmnopqrstuv",
        );
        assert_eq!(parse(full_id.as_bytes(), &url)?.articles.len(), 1);
        let mismatch = full_id.replace(
            "yt:channel:UCabcdefghijklmnopqrstuv",
            "yt:channel:UCzyxwvutsrqponmlkjihgfe",
        );
        assert!(parse(mismatch.as_bytes(), &url).is_err());
        let invalid_entries = full_id.replace("AbCdEf_12-3", "invalid");
        assert!(parse(invalid_entries.as_bytes(), &url).is_err());
        let ordinary = parse(bytes, &Url::parse("https://example.org/feed")?)?;
        assert!(
            ordinary
                .articles
                .iter()
                .all(|article| article.video_id.is_none())
        );
        let mut invalid = feed;
        invalid.articles[0].video_id = Some("bad".to_owned());
        assert!(invalid.validate().is_err());
        Ok(())
    }

    #[test]
    fn old_article_cache_has_no_video_link() -> Result<()> {
        let article: Article =
            serde_json::from_str(r#"{"title":"Old article","date":null,"text":"Text"}"#)?;
        assert!(article.video_id.is_none());
        assert!(article.article_url.is_none());
        assert!(article.video_url().is_none());
        assert!(!serde_json::to_string(&article)?.contains("video_id"));
        Ok(())
    }

    #[test]
    fn redirects_preserve_secure_transport() -> Result<()> {
        let http = Url::parse("http://example.org/rss")?;
        let https = Url::parse("https://example.org/rss")?;
        assert_eq!(redirect_url(&http, https.as_str())?, https);
        assert_eq!(redirect_url(&https, "/atom")?.scheme(), "https");
        assert!(redirect_url(&https, http.as_str()).is_err());
        Ok(())
    }

    #[test]
    fn converts_rss_html_to_visible_text() -> Result<()> {
        let bytes = br#"<rss version="2.0"><channel><title>News</title><link>https://example.org</link>
        <description>News</description><item><title>A &amp; B</title><description><![CDATA[
        <p>Hi &amp; bye</p><img src="https://elsewhere.org/pixel"><script>hidden</script><video>hidden</video>
        <p><a href="https://elsewhere.org">Read this</a></p>]]></description></item></channel></rss>"#;
        let result = parse(bytes, &Url::parse("https://example.org/rss")?)?;
        assert_eq!(result.title, "News");
        assert_eq!(result.articles[0].title, "A & B");
        assert_eq!(result.articles[0].text, "Hi & bye\n\nRead this");
        Ok(())
    }

    #[test]
    fn rejects_dtd_and_non_feed_responses() {
        for bytes in [
            b"<!DOCTYPE rss><rss/>".as_slice(),
            b"<html>not a feed</html>",
            b"<rss><channel>",
        ] {
            assert!(validate_xml(bytes).is_err());
        }
    }

    #[test]
    fn stores_only_eligible_article_links() -> Result<()> {
        let url = Url::parse("https://example.org/news/feed")?;
        let rss = br#"<rss version="2.0"><channel><title>News</title>
            <link>https://example.org/</link><description>News</description>
            <item><title>One</title><link>story#more</link></item>
            <item><title>Two</title><link>http://localhost/private</link></item>
            </channel></rss>"#;
        let feed = parse(rss, &url)?;
        assert_eq!(feed.articles[0].article_url, Some(url.join("story")?));
        assert!(feed.articles[1].article_url.is_none());
        let atom = br#"<feed xmlns="http://www.w3.org/2005/Atom"><title>News</title>
            <id>urn:feed</id><updated>2026-01-01T00:00:00Z</updated>
            <entry><id>urn:item</id><title>One</title><updated>2026-01-01T00:00:00Z</updated>
            <link rel="enclosure" href="/movie"/>
            <link rel="alternate" type="application/pdf" href="/paper"/>
            <link rel="alternate" type="text/html" href="/story"/>
            </entry></feed>"#;
        let mut feed = parse(atom, &url)?;
        let article = &mut feed.articles[0];
        assert_eq!(article.article_url, Some(url.join("/story")?));
        let fingerprint = article.fingerprint();
        article.article_url = Some(Url::parse("https://127.0.0.1/")?);
        assert_eq!(article.fingerprint(), fingerprint);
        assert!(feed.validate().is_err());
        let profile = parse(rss, &url.join("/@example.rss")?)?;
        assert!(profile.articles[0].article_url.is_none());
        Ok(())
    }
}
