#![forbid(unsafe_code)]

use jiff::civil::DateTime;
use serde::{Deserialize, Serialize};
use ureq::http::HeaderMap;
use url::Url;

// Store a digest rather than duplicating potentially sensitive redirect URLs.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Validator {
    resource: String,
    condition: Condition,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
enum Condition {
    Etag(String),
    Modified(String),
}

fn etag(tag: &str) -> bool {
    tag.len() <= 256
        && tag
            .strip_prefix("W/")
            .unwrap_or(tag)
            .strip_prefix('"')
            .and_then(|s| s.strip_suffix('"'))
            .is_some_and(|s| s.bytes().all(|b| matches!(b, b'!' | b'#'..=b'~')))
}

fn modified(value: &str) -> bool {
    const FORMAT: &str = "%a, %d %b %Y %H:%M:%S GMT";
    value.len() == 29
        && value.is_ascii()
        && DateTime::strptime(FORMAT, value)
            .is_ok_and(|date| date.strftime(FORMAT).to_string() == value)
}

fn single<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    let mut values = headers.get_all(name).iter();
    let value = values.next()?.to_str().ok()?;
    values.next().is_none().then_some(value)
}

impl Validator {
    fn resource(original: &Url, url: &Url) -> String {
        super::fields_hash(&["feed-validator", original.as_str(), url.as_str()])
    }

    pub fn from_headers(original: &Url, url: &Url, headers: &HeaderMap) -> Option<Self> {
        // Only reuse representations with stable request headers.
        for value in headers.get_all("cache-control") {
            if value
                .to_str()
                .ok()?
                .split(',')
                .any(|s| s.trim().eq_ignore_ascii_case("no-store"))
            {
                return None;
            }
        }
        for value in headers.get_all("vary") {
            if !value.to_str().ok()?.split(',').map(str::trim).all(|name| {
                name.eq_ignore_ascii_case("accept-encoding") || name.eq_ignore_ascii_case("accept")
            }) {
                return None;
            }
        }
        let condition = if let Some(value) = single(headers, "etag").filter(|v| etag(v)) {
            Condition::Etag(value.to_owned())
        } else {
            let value = single(headers, "last-modified").filter(|v| modified(v))?;
            Condition::Modified(value.to_owned())
        };
        Some(Self {
            resource: Self::resource(original, url),
            condition,
        })
    }

    pub fn valid(&self) -> bool {
        super::valid_id(&self.resource)
            && match &self.condition {
                Condition::Etag(tag) => etag(tag),
                Condition::Modified(date) => modified(date),
            }
    }

    // Every redirect hop gets a new request, including new DNS and policy checks.
    pub fn header(&self, original: &Url, url: &Url) -> Option<(&'static str, &str)> {
        if self.resource != Self::resource(original, url) {
            return None;
        }
        Some(match &self.condition {
            Condition::Etag(tag) => ("If-None-Match", tag),
            Condition::Modified(date) => ("If-Modified-Since", date),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::{Context, Result};

    #[test]
    fn conditions_are_bounded_and_match_only_the_same_resource() -> Result<()> {
        let original = Url::parse("https://example.org/feed")?;
        let url = original.join("/rss?edition=1")?;
        let mut headers = HeaderMap::new();
        let date = "Wed, 21 Oct 2015 07:28:00 GMT";
        headers.insert("last-modified", date.parse()?);
        let read = |headers: &HeaderMap| Validator::from_headers(&original, &url, headers);
        let condition = read(&headers).context("missing date")?;
        assert_eq!(
            condition.header(&original, &url),
            Some(("If-Modified-Since", date))
        );
        headers.insert("etag", "W/\"abc\"".parse()?);
        let condition = read(&headers).context("missing tag")?;
        assert_eq!(
            condition.header(&original, &url),
            Some(("If-None-Match", "W/\"abc\""))
        );
        assert!(
            condition
                .header(&original, &url.join("?edition=2")?)
                .is_none()
        );
        assert!(condition.header(&original, &original).is_none());
        assert!(condition.header(&url, &url).is_none());
        headers.remove("last-modified");
        headers.insert("vary", "*".parse()?);
        assert!(read(&headers).is_none());
        headers.remove("vary");
        headers.append("etag", "\"other\"".parse()?);
        assert!(read(&headers).is_none());
        assert!(!etag(&format!("\"{}\"", "x".repeat(255))));
        assert!(!etag("\"bad\r\nvalue\""));
        assert!(!modified("Wed, 31 Feb 2015 07:28:00 GMT"));
        Ok(())
    }
}
