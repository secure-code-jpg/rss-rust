// Extract text in the offline parser. No DOM, external resources or script engine.
use super::{decode_gzip, display_character, line_break, plain, public_ip};
use crate::{store, xml};
use anyhow::{Context, Result, ensure};
use html5gum::{DefaultEmitter, Token, Tokenizer};
use serde::{Deserialize, Serialize};
use url::{Host, Url};

const MAX_FULL_TEXT: usize = 128 * 1024;

pub fn eligible(url: &Url) -> bool {
    url.scheme() == "https"
        && url.as_str().len() <= store::MAX_URL
        && url.username().is_empty()
        && url.password().is_none()
        && url.fragment().is_none()
        && !super::local_candidate(url)
        && match url.host() {
            Some(Host::Ipv4(ip)) => public_ip(ip.into()),
            Some(Host::Domain(name)) => {
                let name = name.trim_end_matches('.');
                name.contains('.')
                    && !name.ends_with(".localhost")
                    && !matches!(name, "home.arpa" | "youtube.com" | "youtu.be")
                    && !name.ends_with(".youtube.com")
            }
            _ => false,
        }
}

pub fn html_type(value: &str) -> bool {
    let mime = value.split(';').next().unwrap_or_default().trim();
    mime.eq_ignore_ascii_case("text/html") || mime.eq_ignore_ascii_case("application/xhtml+xml")
}

pub(super) fn link(base: &Url, link: &feed_rs::model::Link) -> Option<Url> {
    if link.rel.as_deref().is_some_and(|rel| rel != "alternate")
        || link.media_type.as_deref().is_some_and(|s| !html_type(s))
        || link.href.trim().is_empty()
        || link.href.trim_start().starts_with('#')
        || link.href.len() > store::MAX_URL
    {
        return None;
    }
    let mut url = base.join(&link.href).ok()?;
    url.set_fragment(None);
    (url != *base && eligible(&url)).then_some(url)
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Content {
    pub text: String,
    pub truncated: bool,
}

impl Content {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.text.len() <= MAX_FULL_TEXT && plain(&self.text) && useful(&self.text),
            "No readable article text found"
        );
        Ok(())
    }
}

fn useful(text: &str) -> bool {
    text.chars()
        .filter(|c| c.is_alphanumeric())
        .take(24)
        .count()
        >= 24
}

// Keep one extra character to distinguish truncation from an exact fit.
fn append(out: &mut String, text: &str) {
    for ch in text.chars() {
        if out.len() > MAX_FULL_TEXT {
            break;
        }
        if ch.is_whitespace() {
            if !out.is_empty() && !out.ends_with([' ', '\n']) {
                out.push(' ');
            }
        } else if display_character(ch) {
            out.push(ch);
        }
    }
}

fn skip(name: &[u8]) -> bool {
    matches!(
        name,
        b"head"
            | b"script"
            | b"style"
            | b"noscript"
            | b"template"
            | b"iframe"
            | b"svg"
            | b"canvas"
            | b"audio"
            | b"video"
            | b"object"
            | b"nav"
            | b"aside"
            | b"footer"
            | b"form"
            | b"button"
    )
}

pub fn parse(bytes: &[u8], gzip: bool) -> Result<Content> {
    ensure!(
        bytes.len() <= xml::MAX_BYTES,
        "Article exceeds download limit"
    );
    let decoded;
    let bytes = if gzip {
        decoded = decode_gzip(bytes)?;
        &decoded[..]
    } else {
        bytes
    };
    let html = std::str::from_utf8(bytes).context("Article is not UTF-8")?;
    let mut emitter = DefaultEmitter::<()>::default();
    emitter.naively_switch_states(true);
    let mut ignored = Vec::new();
    let mut article = String::new();
    let mut best = String::new();
    let mut main = String::new();
    let mut paragraphs = String::new();
    let mut in_article = 0usize;
    let mut in_main = 0usize;
    let mut in_p = false;
    for token in Tokenizer::new_with_emitter(html, emitter) {
        let token = token.unwrap_or_else(|never| match never {});
        let (name, opening) = match token {
            Token::StartTag(tag) => {
                if skip(tag.name.as_ref()) {
                    if !tag.self_closing {
                        ensure!(ignored.len() < 64, "HTML nesting limit exceeded");
                        ignored.push(tag.name);
                    }
                    continue;
                }
                (tag.name, true)
            }
            Token::EndTag(tag) => {
                if ignored.last() == Some(&tag.name) {
                    ignored.pop();
                    continue;
                }
                (tag.name, false)
            }
            Token::String(value) if ignored.is_empty() => {
                let text = String::from_utf8_lossy(value.value.as_ref());
                if in_article > 0 {
                    append(&mut article, &text);
                }
                if in_main > 0 {
                    append(&mut main, &text);
                }
                if in_p {
                    append(&mut paragraphs, &text);
                }
                continue;
            }
            _ => continue,
        };
        if !ignored.is_empty() {
            continue;
        }
        let tag: &[u8] = name.as_ref();
        if in_article > 0 {
            line_break(&mut article, tag);
        }
        if in_main > 0 {
            line_break(&mut main, tag);
        }
        if in_p {
            line_break(&mut paragraphs, tag);
        }
        match (tag, opening) {
            (b"article", true) => in_article += 1,
            (b"article", false) if in_article > 0 => {
                in_article -= 1;
                if in_article == 0 {
                    if article.len() > best.len() {
                        std::mem::swap(&mut best, &mut article);
                    }
                    article.clear();
                }
            }
            (b"main", true) => in_main += 1,
            (b"main", false) => in_main = in_main.saturating_sub(1),
            (b"p", start) => in_p = start,
            _ => {}
        }
    }
    if article.len() > best.len() {
        best = article;
    }
    let text = [best, main, paragraphs]
        .into_iter()
        .find(|s| useful(s))
        .context("No readable article text found")?;
    let text = text.trim();
    let content = Content {
        text: text[..text.floor_char_boundary(MAX_FULL_TEXT)]
            .trim_end()
            .to_owned(),
        truncated: text.len() > MAX_FULL_TEXT,
    };
    content.validate()?;
    Ok(content)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefers_article_over_main_and_ignores_boilerplate() -> Result<()> {
        let html = br#"<main><p>Whatever came before the news story.</p>
            <article><p>Plain text &amp; <b>inline</b> words.</p>
            <nav>menu</nav><iframe>embed</iframe><form>Subscribe</form>
            <script>track()</script><footer>links</footer><img src="pixel">
            <p>A second paragraph ends here.</p></article></main>"#;
        let result = parse(html, false)?;
        assert_eq!(
            result.text,
            "Plain text & inline words.\n\nA second paragraph ends here."
        );
        assert!(!result.truncated);
        assert!(parse(b"<nav>Only navigation</nav><p>Sign in</p>", false).is_err());
        Ok(())
    }

    #[test]
    fn main_and_paragraph_fallback_preserve_long_utf8_text() -> Result<()> {
        let body = "é".repeat(10_000);
        let html = format!("<p>{body}</p>");
        assert_eq!(parse(html.as_bytes(), false)?.text, body);
        let html = format!("<main>x{}</main>", body.repeat(8));
        let result = parse(html.as_bytes(), false)?;
        assert!(result.truncated);
        assert_eq!(result.text.len(), MAX_FULL_TEXT - 1);
        assert!(parse(&vec![0; xml::MAX_BYTES + 1], false).is_err());
        Ok(())
    }

    #[test]
    fn article_urls_and_redirects_must_stay_public_and_secure() -> Result<()> {
        let base = Url::parse("https://example.org/news")?;
        assert!(eligible(&base));
        for target in [
            "http://example.org/page",
            "https://user@example.org/",
            "https://localhost/",
            "https://10.1.2.3/",
            "https://127.0.0.1/",
            "https://169.254.169.254/",
            "https://[::1]/",
            "https://www.youtube.com/watch?v=AbCdEf_12-3",
        ] {
            assert!(!eligible(&Url::parse(target)?));
            assert!(!super::super::redirect_url(&base, target).is_ok_and(|url| eligible(&url)));
        }
        assert!(html_type("text/html; charset=UTF-8"));
        assert!(!html_type("image/png"));
        Ok(())
    }
}
