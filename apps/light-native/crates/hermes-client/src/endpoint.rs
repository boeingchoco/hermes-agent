//! The address of a gateway and the extra headers a proxy in front of it wants.

use crate::error::{Error, Result};
use std::fmt;
use url::Url;

#[derive(Clone, PartialEq, Eq)]
pub struct Endpoint {
    /// Normalised: no trailing slash, query or fragment; a path prefix is kept.
    pub base: String,
    /// For proxies such as Cloudflare Access. Sent to `base` only.
    pub headers: Vec<(String, String)>,
    pub accept_invalid_certs: bool,
}

impl fmt::Debug for Endpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let names: Vec<_> = self.headers.iter().map(|(name, _)| name).collect();
        f.debug_struct("Endpoint")
            .field("base", &self.base)
            .field("headers", &names)
            .field("accept_invalid_certs", &self.accept_invalid_certs)
            .finish()
    }
}

impl Endpoint {
    pub fn parse(typed: &str) -> Result<Endpoint> {
        let bad = |text: &str| Error::Address(text.to_owned());
        let typed = typed.trim();
        if typed.is_empty() {
            return Err(bad("Enter the address of the gateway."));
        }
        let full = if typed.contains("://") { typed.to_owned() } else { format!("http://{typed}") };
        let url = Url::parse(&full).map_err(|_| bad("This is not a valid address."))?;
        if !matches!(url.scheme(), "http" | "https") {
            return Err(bad("The address must start with http:// or https://."));
        }
        if !url.username().is_empty() || url.password().is_some() {
            return Err(bad("The address must not contain a user name or password."));
        }
        let host = url.host_str().ok_or_else(|| bad("The address has no host name."))?;
        let port = url.port().map(|port| format!(":{port}")).unwrap_or_default();
        let path = url.path().trim_end_matches('/');
        Ok(Endpoint {
            base: format!("{}://{host}{port}{path}", url.scheme()),
            headers: Vec::new(),
            accept_invalid_certs: false,
        })
    }

    /// Checks and sets the extra headers. Names the client sets itself are refused.
    pub fn with_headers(mut self, headers: Vec<(String, String)>) -> Result<Endpoint> {
        self.headers = headers
            .into_iter()
            .map(|(name, value)| {
                let name = name.trim().to_owned();
                let value: String = value.trim().chars().filter(|c| !matches!(c, '\r' | '\n')).collect();
                if is_reserved(&name) || reqwest::header::HeaderName::from_bytes(name.as_bytes()).is_err() {
                    return Err(Error::Address(format!("The header name \"{name}\" cannot be used.")));
                }
                if reqwest::header::HeaderValue::from_str(&value).is_err() {
                    return Err(Error::Address(format!("The value of the header \"{name}\" cannot be used.")));
                }
                Ok((name, value))
            })
            .collect::<Result<_>>()?;
        Ok(self)
    }

    /// `path` starts with a slash. Joining as URLs would lose the path prefix.
    pub fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base)
    }

    pub fn ws_url(&self, path: &str) -> String {
        // http -> ws, https -> wss
        format!("ws{}{path}", self.base.strip_prefix("http").unwrap_or(&self.base))
    }

    /// Host, port and prefix without the scheme, for labels.
    pub fn host(&self) -> &str {
        self.base.split_once("://").map_or(self.base.as_str(), |(_, host)| host)
    }

    pub(crate) fn is_loopback(&self) -> bool {
        match Url::parse(&self.base).ok().as_ref().and_then(Url::host) {
            Some(url::Host::Domain(name)) => name == "localhost" || name.ends_with(".localhost"),
            Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
            Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
            None => false,
        }
    }
}

fn is_reserved(name: &str) -> bool {
    const RESERVED: [&str; 14] = [
        "authorization",
        "connection",
        "content-length",
        "content-type",
        "cookie",
        "host",
        "origin",
        "referer",
        "te",
        "trailer",
        "transfer-encoding",
        "upgrade",
        "x-hermes-session-token",
        "sec-websocket-key",
    ];
    RESERVED.iter().any(|reserved| name.eq_ignore_ascii_case(reserved))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base(typed: &str) -> String {
        Endpoint::parse(typed).map(|e| e.base).unwrap_or_else(|e| format!("error: {e}"))
    }

    #[test]
    fn normalises_what_people_type() {
        assert_eq!(base(" 192.168.0.5:9119 "), "http://192.168.0.5:9119");
        assert_eq!(base("https://Hermes.Example:443/hermes///?x=1#top"), "https://hermes.example/hermes");
        assert_eq!(base("http://[::1]:9119/"), "http://[::1]:9119");
        assert_eq!(base("home-server"), "http://home-server");
    }

    #[test]
    fn refuses_what_cannot_work() {
        for typed in ["", "   ", "ftp://host", "https://user:secret@host", "http://", "http://a b"] {
            assert!(Endpoint::parse(typed).is_err(), "{typed:?}");
        }
        let error = Endpoint::parse("https://me:hunter2@host").map(|_| ()).unwrap_err().to_string();
        assert!(!error.contains("hunter2"));
    }

    #[test]
    fn urls_keep_the_prefix() {
        let endpoint = Endpoint::parse("https://hln.test:18773/hermes/").unwrap();
        assert_eq!(endpoint.url("/api/status"), "https://hln.test:18773/hermes/api/status");
        assert_eq!(endpoint.ws_url("/api/ws"), "wss://hln.test:18773/hermes/api/ws");
        assert_eq!(Endpoint::parse("host:1").unwrap().ws_url("/x"), "ws://host:1/x");
        assert_eq!(endpoint.host(), "hln.test:18773/hermes");
    }

    #[test]
    fn headers_are_checked_and_not_printed() {
        let endpoint = Endpoint::parse("https://host").unwrap();
        let with = |name: &str, value: &str| endpoint.clone().with_headers(vec![(name.into(), value.into())]);
        let good = with(" CF-Access-Client-Secret ", "s3cret\r\n").unwrap();
        assert_eq!(good.headers, [("CF-Access-Client-Secret".to_owned(), "s3cret".to_owned())]);
        assert!(!format!("{good:?}").contains("s3cret"));
        for name in ["Host", "authorization", "bad name", ""] {
            assert!(with(name, "x").is_err(), "{name:?}");
        }
    }

    #[test]
    fn loopback_is_recognised() {
        for (typed, expected) in
            [("127.0.0.1:1", true), ("localhost", true), ("[::1]:2", true), ("10.0.0.1", false), ("a.b", false)]
        {
            assert_eq!(Endpoint::parse(typed).unwrap().is_loopback(), expected, "{typed}");
        }
    }
}
