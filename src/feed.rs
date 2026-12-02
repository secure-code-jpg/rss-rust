use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use html5gum::{DefaultEmitter, Token, Tokenizer};
use quick_xml::{Reader, events::Event};
use serde::{Deserialize, Serialize};
use ureq::unversioned::resolver::{ResolvedSocketAddrs, Resolver};

use crate::dns::SystemDns;
use ureq::unversioned::transport::{DefaultConnector, NextTimeout};
use url::{Host, Url};

const MAX_FEED_BYTES: u64 = 4 * 1024 * 1024;
const MAX_ARTICLES: usize = 60;
const MAX_TITLE: usize = 384;
const MAX_TEXT: usize = 12 * 1024;

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Article {
    pub title: String,
    pub date: Option<String>,
    pub text: String,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Feed {
    pub title: String,
    pub articles: Vec<Article>,
}

impl Feed {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.title.len() <= MAX_TITLE && plain(&self.title),
            "Invalid feed title"
        );
        ensure!(self.articles.len() <= MAX_ARTICLES, "Too many articles");
        for article in &self.articles {
            ensure!(
                article.title.len() <= MAX_TITLE
                    && plain(&article.title)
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
}

fn display_character(character: char) -> bool {
    !character.is_control()
        && !matches!(character, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' | '\u{fffe}' | '\u{ffff}')
}

fn plain(text: &str) -> bool {
    text.chars()
        .all(|character| character == '\n' || display_character(character))
}

pub fn clean_title(title: &str) -> String {
    let mut result = String::new();
    for word in title.split_whitespace() {
        if !result.is_empty() && result.len() < MAX_TITLE {
            result.push(' ');
        }
        push_chars(&mut result, word, MAX_TITLE, false);
        if result.len() >= MAX_TITLE.saturating_sub(3) {
            break;
        }
    }
    result.trim_end().to_owned()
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
            let mut plain = String::new();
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
        match event {
            Event::Start(ref tag) | Event::Empty(ref tag) => {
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

fn parse(body: &[u8], url: &Url) -> Result<Feed> {
    validate_xml(body)?;
    let parsed = feed_rs::parser::Builder::new()
        .base_uri(Some(url.as_str()))
        .build()
        .parse(body)
        .context("Reading RSS or Atom feed")?;
    let title = parsed.title.as_ref().map(feed_title).unwrap_or_default();
    let articles = parsed
        .entries
        .into_iter()
        .take(MAX_ARTICLES)
        .map(|entry| {
            let title = entry
                .title
                .as_ref()
                .map(feed_title)
                .filter(|title| !title.is_empty())
                .unwrap_or_else(|| "Untitled article".to_owned());
            let date = entry
                .published
                .or(entry.updated)
                .map(|date| date.strftime("%Y-%m-%d").to_string());
            let text = entry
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
                .unwrap_or_default();
            Article { title, date, text }
        })
        .collect();
    let feed = Feed { title, articles };
    feed.validate()?;
    Ok(feed)
}

#[derive(Debug)]
struct BlockingDns {
    // A user can subscribe directly to a private feed. Public feeds and their redirects
    // cannot reach private addresses even when an untrusted DNS server returns one.
    local_origin: Option<(String, u16)>,
    dns: Arc<SystemDns>,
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
        IpAddr::V6(address) => {
            if let Some(mapped) = address.to_ipv4_mapped() {
                return public_ip(mapped.into());
            }
            let [first, second, ..] = address.segments();
            matches!(first, 0x2000..=0x3fff)
                && !matches!(
                    (first, second),
                    (0x2001, 0..=0x01ff | 0x0db8) | (0x2002, _) | (0x3fff, 0..=0x0fff)
                )
        }
    }
}

fn local_origin(url: &Url) -> Option<(String, u16)> {
    let host = url.host()?;
    let local = match host {
        Host::Ipv4(address) => !public_ip(address.into()) && !address.is_link_local(),
        Host::Ipv6(address) => !public_ip(address.into()) && !address.is_unicast_link_local(),
        Host::Domain(name) => {
            matches!(name, "localhost" | "localhost.")
                || name.ends_with(".local")
                || name.ends_with(".home.arpa")
        }
    };
    if !local {
        return None;
    }
    Some((url.host_str()?.to_owned(), url.port_or_known_default()?))
}

impl Resolver for BlockingDns {
    fn resolve(
        &self,
        uri: &ureq::http::Uri,
        _: &ureq::config::Config,
        _: NextTimeout,
    ) -> Result<ResolvedSocketAddrs, ureq::Error> {
        let scheme = uri.scheme().ok_or(ureq::Error::HostNotFound)?;
        let authority = uri.authority().ok_or(ureq::Error::HostNotFound)?;
        if !matches!(scheme.as_str(), "http" | "https") || authority.as_str().contains('@') {
            return Err(ureq::Error::HostNotFound);
        }
        let port = authority
            .port_u16()
            .unwrap_or(if scheme == &ureq::http::uri::Scheme::HTTPS {
                443
            } else {
                80
            });
        let explicit_local = self
            .local_origin
            .as_ref()
            .is_some_and(|(host, origin_port)| {
                host.eq_ignore_ascii_case(authority.host()) && *origin_port == port
            });
        let mut result = self.empty();
        // The parent enforces the deadline and can kill this process during a stuck DNS lookup.
        for address in self
            .dns
            .resolve(authority.host())
            .into_iter()
            .filter(|address| public_ip(*address) || (explicit_local && local_ip(*address)))
            .take(16)
        {
            result.push(SocketAddr::new(address, port));
        }
        if result.is_empty() {
            Err(ureq::Error::HostNotFound)
        } else {
            Ok(result)
        }
    }
}

fn local_ip(address: IpAddr) -> bool {
    match address {
        IpAddr::V4(address) => address.is_private() || address.is_loopback(),
        IpAddr::V6(address) => address.to_ipv4_mapped().map_or_else(
            || address.is_unique_local() || address.is_loopback(),
            |mapped| local_ip(mapped.into()),
        ),
    }
}

pub fn fetch(url: &Url, dns: Arc<SystemDns>) -> Result<Feed> {
    let config = ureq::Agent::config_builder()
        .proxy(None)
        .https_only(url.scheme() == "https")
        .max_redirects(4)
        .max_response_header_size(48 * 1024)
        .max_idle_connections(0)
        .timeout_global(Some(Duration::from_secs(22)))
        .timeout_connect(Some(Duration::from_secs(8)))
        .user_agent("Plain RSS/0.1")
        .build();
    let agent = ureq::Agent::with_parts(
        config,
        DefaultConnector::default(),
        BlockingDns {
            local_origin: local_origin(url),
            dns,
        },
    );
    let mut response = agent
        .get(url.as_str())
        .header(
            "Accept",
            "application/rss+xml, application/atom+xml, application/xml, text/xml, */*;q=0.1",
        )
        .call()
        .context("Fetching feed")?;
    let bytes = response
        .body_mut()
        .with_config()
        .limit(MAX_FEED_BYTES)
        .read_to_vec()
        .context("Reading feed response")?;
    parse(&bytes, url)
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
