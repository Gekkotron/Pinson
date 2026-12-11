//! Refuses cross-site requests on the API, the WebSocket and the streams.
//!
//! Browsers let any page send a form POST or open a WebSocket to Pinson, and DNS
//! rebinding makes an attacker's host name point at the LAN address. Two checks
//! keep them out:
//! - the `Host` must be an IP literal, `localhost`, a `.local` name, the host of
//!   `MUSIC_PUBLIC_URL`, or listed in `MUSIC_ALLOWED_HOSTS`;
//! - an `Origin`, when present, must match the request's own `Host`, or name one
//!   of those listed hosts (a TLS proxy that forwards to `127.0.0.1`).
//!
//! curl, the MQTT hub, the healthcheck and Cast/UPnP renderers send no `Origin`
//! and use an address as `Host`, so they pass.

use std::net::IpAddr;
use std::sync::Arc;

use axum::extract::{Request, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};

use super::ApiError;

/// Host names allowed besides IP literals, `localhost` and `.local` names.
#[derive(Clone, Debug, Default)]
pub struct AllowedHosts(Arc<Vec<String>>);

impl AllowedHosts {
    /// Names as `MUSIC_ALLOWED_HOSTS` lists them, any case. A port is ignored: any
    /// port of a listed name is allowed.
    pub fn new<I, S>(names: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let names = names
            .into_iter()
            .map(|n| split_port(&normalise(n.as_ref())).0.to_string())
            .filter(|n| !n.is_empty())
            .collect();
        AllowedHosts(Arc::new(names))
    }

    /// Also allows the host of `MUSIC_PUBLIC_URL`, which Cast and UPnP renderers
    /// fetch the stream through.
    pub fn with_public_url(self, public_url: Option<&str>) -> Self {
        let Some(authority) = public_url.and_then(url_authority) else {
            return self;
        };
        let mut names = (*self.0).clone();
        names.push(normalise(split_port(authority).0));
        AllowedHosts(Arc::new(names))
    }

    /// Whether `authority` (`host[:port]`) names a listed host.
    fn lists(&self, authority: &str) -> bool {
        let authority = normalise(authority);
        let name = split_port(&authority).0;
        self.0.iter().any(|n| n == name)
    }

    /// Whether a request may carry this `Host` header.
    fn host_ok(&self, authority: &str) -> bool {
        let authority = normalise(authority);
        let name = split_port(&authority).0;
        name.trim_start_matches('[')
            .trim_end_matches(']')
            .parse::<IpAddr>()
            .is_ok()
            || name == "localhost"
            || name.ends_with(".local")
            || self.lists(&authority)
    }
}

/// The middleware: 403 `{"error": ...}` for a foreign `Host` or `Origin`.
pub async fn refuse_cross_site(
    State(allowed): State<AllowedHosts>,
    request: Request,
    next: Next,
) -> Response {
    match check(&allowed, request.headers()) {
        Ok(()) => next.run(request).await,
        Err(why) => ApiError(StatusCode::FORBIDDEN, why).into_response(),
    }
}

fn check(allowed: &AllowedHosts, headers: &HeaderMap) -> Result<(), String> {
    let host = match headers.get(header::HOST) {
        None => None,
        Some(v) => Some(
            v.to_str()
                .map_err(|_| "unreadable Host header".to_string())?,
        ),
    };
    if let Some(host) = host
        && !allowed.host_ok(host)
    {
        return Err(format!(
            "host {host} is not allowed: add it to MUSIC_ALLOWED_HOSTS"
        ));
    }
    let Some(origin) = headers.get(header::ORIGIN) else {
        return Ok(());
    };
    let origin = origin
        .to_str()
        .map_err(|_| "unreadable Origin header".to_string())?;
    if origin_ok(allowed, origin, host) {
        Ok(())
    } else {
        Err(format!("cross-site request from {origin} refused"))
    }
}

fn origin_ok(allowed: &AllowedHosts, origin: &str, host: Option<&str>) -> bool {
    let origin = normalise(origin);
    let Some(authority) = url_authority(&origin) else {
        // `null` (a sandboxed frame or a file) or something unreadable.
        return false;
    };
    let https = origin.starts_with("https://");
    let default_port = if https { "443" } else { "80" };
    let (origin_name, origin_port) = split_port(authority);
    let origin_port = origin_port.unwrap_or(default_port);
    let same_host = host.is_some_and(|h| {
        let h = normalise(h);
        let (name, port) = split_port(&h);
        name == origin_name && port.unwrap_or(default_port) == origin_port
    });
    same_host || allowed.lists(authority)
}

/// Lower case, without spaces or the trailing dot of a fully qualified name.
fn normalise(s: &str) -> String {
    let s = s.trim().to_ascii_lowercase();
    let (name, port) = split_port(&s);
    let name = name.strip_suffix('.').unwrap_or(name);
    match port {
        Some(p) => format!("{name}:{p}"),
        None => name.to_string(),
    }
}

/// `host[:port]` of an `http://` or `https://` URL.
fn url_authority(url: &str) -> Option<&str> {
    let rest = url
        .strip_prefix("http://")
        .or_else(|| url.strip_prefix("https://"))?;
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..end];
    // Drop any `user:password@`.
    let authority = authority.rsplit('@').next().unwrap_or(authority);
    (!authority.is_empty()).then_some(authority)
}

/// Splits `host:port`, `[v6]:port`, `host` or `[v6]` into its name and port.
fn split_port(authority: &str) -> (&str, Option<&str>) {
    if authority.starts_with('[') {
        return match authority.find(']') {
            Some(end) => {
                let port = authority[end + 1..].strip_prefix(':');
                (&authority[..=end], port)
            }
            None => (authority, None),
        };
    }
    match authority.rsplit_once(':') {
        // A bare IPv6 address has several colons and no port.
        Some((name, port)) if !name.contains(':') => (name, Some(port)),
        _ => (authority, None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hosts(names: &[&str]) -> AllowedHosts {
        AllowedHosts::new(names)
    }

    #[test]
    fn splits_ports() {
        assert_eq!(split_port("a:1"), ("a", Some("1")));
        assert_eq!(split_port("a"), ("a", None));
        assert_eq!(split_port("[::1]:8082"), ("[::1]", Some("8082")));
        assert_eq!(split_port("[::1]"), ("[::1]", None));
        assert_eq!(split_port("::1"), ("::1", None));
    }

    #[test]
    fn reads_url_authorities() {
        assert_eq!(url_authority("http://a:1/x"), Some("a:1"));
        assert_eq!(url_authority("https://u:p@a"), Some("a"));
        assert_eq!(url_authority("null"), None);
        assert_eq!(url_authority("ftp://a"), None);
        assert_eq!(url_authority("http://"), None);
    }

    #[test]
    fn host_rules() {
        let none = hosts(&[]);
        for ok in [
            "10.0.0.1",
            "10.0.0.1:80",
            "[::1]:8082",
            "::1",
            "localhost",
            "box.local",
            "box.local.:8082",
        ] {
            assert!(none.host_ok(ok), "{ok}");
        }
        for bad in ["evil.example", "local", "evil.localhost", "box.local.evil"] {
            assert!(!none.host_ok(bad), "{bad}");
        }
        let listed = hosts(&["nas", "music.example:443"]);
        assert!(listed.host_ok("NAS:8082"));
        assert!(listed.host_ok("music.example:443"));
        assert!(listed.host_ok("music.example"));
        assert!(!listed.host_ok("evil.example"));
    }

    #[test]
    fn origins() {
        let none = hosts(&[]);
        assert!(origin_ok(
            &none,
            "http://10.0.0.1:8082",
            Some("10.0.0.1:8082")
        ));
        assert!(origin_ok(&none, "http://box.local", Some("box.local:80")));
        assert!(origin_ok(&none, "https://box.local", Some("box.local")));
        assert!(origin_ok(
            &none,
            "HTTP://Box.Local:8082",
            Some("box.local:8082")
        ));
        assert!(!origin_ok(
            &none,
            "http://10.0.0.1:9",
            Some("10.0.0.1:8082")
        ));
        assert!(!origin_ok(&none, "https://box.local", Some("box.local:80")));
        assert!(!origin_ok(&none, "http://evil.example", Some("10.0.0.1")));
        assert!(!origin_ok(&none, "http://10.0.0.1", None));
        assert!(!origin_ok(&none, "null", Some("10.0.0.1")));
        let listed = hosts(&["music.example"]);
        assert!(origin_ok(
            &listed,
            "https://music.example",
            Some("127.0.0.1:8082")
        ));
    }

    #[test]
    fn public_url_host() {
        let h = hosts(&[]).with_public_url(Some("https://Pinson.Example:8443/x"));
        assert!(h.host_ok("pinson.example:8443"));
        let h = hosts(&[]).with_public_url(None);
        assert!(!h.host_ok("pinson.example"));
    }

    #[test]
    fn checks_headers() {
        let none = hosts(&[]);
        let mut h = HeaderMap::new();
        assert!(check(&none, &h).is_ok());
        h.insert(header::HOST, "evil.example".parse().unwrap());
        assert!(
            check(&none, &h)
                .unwrap_err()
                .contains("MUSIC_ALLOWED_HOSTS")
        );
        h.insert(header::HOST, "10.0.0.1".parse().unwrap());
        assert!(check(&none, &h).is_ok());
        h.insert(header::ORIGIN, "http://evil.example".parse().unwrap());
        assert!(check(&none, &h).is_err());
    }
}
