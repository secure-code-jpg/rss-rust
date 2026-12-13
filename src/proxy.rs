#![forbid(unsafe_code)]

use std::ffi::{OsStr, OsString};
use std::fmt;

use ureq::{Proxy, ProxyProtocol, http::Uri};
use url::{Host, Url};

#[derive(Clone, Copy, Debug)]
pub enum ProxyError {
    Invalid,
    Unsupported,
    RequestFailed,
}

impl fmt::Display for ProxyError {
    fn fmt(&self, output: &mut fmt::Formatter<'_>) -> fmt::Result {
        output.write_str(match self {
            Self::Invalid => "Invalid proxy configuration. Check the proxy environment variables.",
            Self::Unsupported => "Unsupported proxy protocol. Use an HTTP or HTTPS proxy.",
            Self::RequestFailed => "Feed request through proxy failed",
        })
    }
}

impl std::error::Error for ProxyError {}

pub struct ProxyRoutes {
    http: Result<Option<Proxy>, ProxyError>,
    https: Result<Option<Proxy>, ProxyError>,
    bypass: Option<Proxy>,
}

fn parse_proxy(value: &OsStr) -> Result<Proxy, ProxyError> {
    let value = value.to_str().ok_or(ProxyError::Invalid)?;
    // http::Uri drops fragments, which could hide part of a mistyped endpoint.
    if value.contains('#') {
        return Err(ProxyError::Invalid);
    }
    let proxy = Proxy::new(value).map_err(|_| ProxyError::Invalid)?;
    if !matches!(proxy.protocol(), ProxyProtocol::Http | ProxyProtocol::Https) {
        return Err(ProxyError::Unsupported);
    }
    // ureq supplies HTTP for bare authorities but can default an invalid port.
    let uri = proxy.uri();
    let url = Url::parse(&uri.to_string()).map_err(|_| ProxyError::Invalid)?;
    if !matches!(url.host(), Some(Host::Domain(_) | Host::Ipv4(_)))
        || url.port_or_known_default() != Some(proxy.port())
        || proxy.port() == 0
        || uri.path() != "/"
        || uri.query().is_some()
    {
        return Err(ProxyError::Invalid);
    }
    Ok(proxy)
}

impl ProxyRoutes {
    const DIRECT: Self = Self {
        http: Ok(None),
        https: Ok(None),
        bypass: None,
    };
    const INVALID: Self = Self {
        http: Err(ProxyError::Invalid),
        https: Err(ProxyError::Invalid),
        bypass: None,
    };

    pub fn load(get: impl Fn(&str) -> Option<OsString>) -> Self {
        let setting = |upper: &str, lower: &str| get(upper).or_else(|| get(lower));
        let http = setting("HTTP_PROXY", "http_proxy");
        let https = setting("HTTPS_PROXY", "https_proxy");
        let all = setting("ALL_PROXY", "all_proxy");
        let Some(fallback) = all.as_deref().or(http.as_deref()).or(https.as_deref()) else {
            return Self::DIRECT;
        };

        // ureq exposes its NO_PROXY matcher only on Proxy. This object is never
        // used as a connection endpoint, even when a selected route is invalid.
        let mut bypass = None;
        if let Some(list) = setting("NO_PROXY", "no_proxy") {
            let Some(list) = list.to_str() else {
                return Self::INVALID;
            };
            let mut matcher = Proxy::builder(ProxyProtocol::Http);
            for pattern in list.split(',') {
                if pattern == "*" {
                    return Self::DIRECT;
                }
                matcher = matcher.no_proxy(pattern);
            }
            let Ok(matcher) = matcher.build() else {
                return Self::INVALID;
            };
            bypass = Some(matcher);
        }

        // Select before parsing. Only absence allows fallback, and a broken
        // setting for the other scheme must not block this request.
        let plain = http.as_deref().unwrap_or(fallback);
        let secure = https.as_deref().unwrap_or(fallback);
        let http = parse_proxy(plain).map(Some);
        let https = if plain == secure {
            http.clone()
        } else {
            parse_proxy(secure).map(Some)
        };
        Self {
            http,
            https,
            bypass,
        }
    }

    pub fn select(&self, uri: &Uri, approved_local: bool) -> Result<Option<&Proxy>, ProxyError> {
        if approved_local
            || self
                .bypass
                .as_ref()
                .is_some_and(|proxy| proxy.is_no_proxy(uri))
        {
            return Ok(None);
        }
        let route = match uri.scheme_str() {
            Some("http") => &self.http,
            Some("https") => &self.https,
            _ => return Err(ProxyError::Unsupported),
        };
        route.as_ref().map(Option::as_ref).map_err(|&error| error)
    }

    pub fn https_port(&self) -> Option<u16> {
        self.https.as_ref().ok()?.as_ref().map(Proxy::port)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn routes(settings: &[(&str, &str)]) -> ProxyRoutes {
        ProxyRoutes::load(|name| {
            settings
                .iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| OsString::from(value))
        })
    }

    #[test]
    fn selects_specific_then_general_then_single_proxy() -> anyhow::Result<()> {
        let http: Uri = "http://news.invalid/".parse()?;
        let https: Uri = "https://news.invalid/".parse()?;
        let ports = |settings: &[(&str, &str)]| -> anyhow::Result<_> {
            let routes = routes(settings);
            Ok((
                routes.select(&http, false)?.map(Proxy::port),
                routes.select(&https, false)?.map(Proxy::port),
            ))
        };
        let plain = ("HTTP_PROXY", "proxy.invalid:8123");
        let secure = ("https_proxy", "https://proxy.invalid:9443");
        let general = ("all_proxy", "http://proxy.invalid:8080");
        assert_eq!(ports(&[])?, (None, None));
        assert_eq!(ports(&[plain])?, (Some(8123), Some(8123)));
        assert_eq!(ports(&[secure])?, (Some(9443), Some(9443)));
        assert_eq!(ports(&[general])?, (Some(8080), Some(8080)));
        assert_eq!(ports(&[general, secure])?, (Some(8080), Some(9443)));
        assert_eq!(ports(&[plain, secure, general])?, (Some(8123), Some(9443)));
        assert_eq!(
            ports(&[plain, ("http_proxy", "other.invalid:3128")])?,
            (Some(8123), Some(8123))
        );
        Ok(())
    }

    #[test]
    fn invalid_settings_fail_only_when_selected_and_hide_credentials() -> anyhow::Result<()> {
        let http: Uri = "http://news.invalid/".parse()?;
        let https: Uri = "https://news.invalid/".parse()?;
        let mixed = routes(&[
            ("ALL_PROXY", "socks5://user:secret@other.invalid:1080"),
            ("HTTPS_PROXY", "http://secure.invalid:8012"),
        ]);
        assert_eq!(mixed.select(&https, false)?.map(Proxy::port), Some(8012));
        assert!(matches!(
            mixed.select(&http, false),
            Err(ProxyError::Unsupported)
        ));
        for invalid in [
            "",
            "bad uri",
            "http://user:secret@proxy.invalid:99999",
            "http://proxy.invalid:bad",
            "http://proxy.invalid:0",
            "http://proxy.invalid/#fragment",
        ] {
            let config = routes(&[
                ("https_proxy", invalid),
                ("ALL_PROXY", "fallback.invalid:80"),
            ]);
            let error = config.select(&https, false).unwrap_err();
            assert!(matches!(error, ProxyError::Invalid));
            assert_eq!(
                error.to_string(),
                "Invalid proxy configuration. Check the proxy environment variables."
            );
            assert_eq!(config.https_port(), None);
        }
        Ok(())
    }

    #[test]
    fn bypass_is_per_host_and_local_approval_stays_direct() -> anyhow::Result<()> {
        let config = routes(&[
            ("HTTP_PROXY", "http://proxy.invalid"),
            ("no_proxy", "direct.invalid,*.private.invalid"),
        ]);
        for target in ["https://direct.invalid/", "http://news.private.invalid/"] {
            assert!(config.select(&target.parse()?, false)?.is_none());
        }
        let target = "https://news.invalid/".parse()?;
        assert!(config.select(&target, false)?.is_some());
        assert!(
            config
                .select(&"http://localhost/".parse()?, true)?
                .is_none()
        );
        let selected = routes(&[
            ("HTTPS_PROXY", "invalid setting"),
            ("NO_PROXY", "direct.invalid"),
            ("no_proxy", "*"),
        ]);
        assert!(
            selected
                .select(&"https://direct.invalid/".parse()?, false)?
                .is_none()
        );
        assert!(selected.select(&target, false).is_err());
        let all = routes(&[("ALL_PROXY", "unsupported://invalid"), ("NO_PROXY", "*")]);
        assert!(all.select(&target, false)?.is_none());
        Ok(())
    }
}
