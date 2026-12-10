//! UPnP/DLNA output: device description, SOAP control, a session on top of them, and the
//! engine that makes a renderer a pickable output.

pub mod control;
pub mod engine;
#[cfg(test)]
pub(crate) mod fake;
pub mod session;
pub mod xml;

use std::io;
use std::net::{IpAddr, SocketAddr, UdpSocket};
use std::time::Duration;

use futures_util::future::BoxFuture;
use reqwest::Url;

pub use engine::UpnpEngine;

use self::control::HttpControl;
use self::session::{UpnpConnector, UpnpLink};
use self::xml::{DeviceDesc, parse_description};
use super::discovery::Discovery;
use super::lan;

const IO_TIMEOUT: Duration = Duration::from_secs(3);

/// The largest device description read. Real ones are a few KiB.
pub(crate) const DESCRIPTION_MAX: usize = 256 * 1024;

/// A host written as a name and the addresses it resolved to, all on the local network.
/// The HTTP client connects to these only: a second lookup could answer something else.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Pin {
    pub host: String,
    pub addrs: Vec<SocketAddr>,
}

/// Parses an http(s) URL whose host is an IP literal; `Ok(None)` for a name, which only a
/// lookup can check.
fn url_and_literal(raw: &str) -> Result<(Url, Option<IpAddr>), String> {
    let url = Url::parse(raw).map_err(|e| format!("bad URL {raw}: {e}"))?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(format!("{raw} isn't an http or https URL"));
    }
    let ip = match url.host_str() {
        Some(host) if !host.is_empty() => lan::literal(host),
        _ => return Err(format!("no host in {raw}")),
    };
    Ok((url, ip))
}

/// Rejects a description URL that can't be a renderer on the local network, without a
/// lookup: for `PUT /api/output`, so a bad address fails there with a clear error.
pub(crate) fn check_description_url(raw: &str) -> Result<(), String> {
    let (url, ip) = url_and_literal(raw)?;
    match ip {
        Some(ip) if !lan::lan_ip(ip) => lan::check_literal(url.host_str().unwrap_or(raw)),
        _ => Ok(()),
    }
}

/// Checks that `raw` is an http(s) URL on the local network, resolving a name. The pin is
/// `Some` for a name.
pub(crate) async fn lan_url(raw: &str) -> Result<(Url, Option<Pin>), String> {
    let (url, ip) = url_and_literal(raw)?;
    let host = url.host_str().unwrap_or_default().to_string();
    let port = url
        .port_or_known_default()
        .ok_or_else(|| format!("no port in {raw}"))?;
    let addrs = lan::resolve_lan(&host, port).await?;
    let pin = ip.is_none().then_some(Pin { host, addrs });
    Ok((url, pin))
}

/// Reads at most `max` bytes of a body, refusing a larger one as soon as it shows: by its
/// Content-Length, or once the bytes read pass `max`.
async fn read_capped(mut resp: reqwest::Response, max: usize) -> Result<Vec<u8>, String> {
    let too_big = || format!("the description is larger than {} KiB", max / 1024);
    if resp.content_length().is_some_and(|n| n > max as u64) {
        return Err(too_big());
    }
    let mut body = Vec::new();
    while let Some(chunk) = resp.chunk().await.map_err(|e| e.to_string())? {
        if body.len() + chunk.len() > max {
            return Err(too_big());
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// Fetches and reads the device description at `location`: only from the local network,
/// without following redirects, at most `DESCRIPTION_MAX` bytes. Used for a description
/// URL typed into Pinson and for each renderer SSDP finds.
pub(crate) async fn fetch_description(
    location: &str,
    timeout: Duration,
) -> Result<DeviceDesc, String> {
    let (url, pin) = lan_url(location).await?;
    let mut builder = reqwest::Client::builder()
        .no_proxy()
        .timeout(timeout)
        .redirect(reqwest::redirect::Policy::none());
    if let Some(pin) = &pin {
        builder = builder.resolve_to_addrs(&pin.host, &pin.addrs);
    }
    let client = builder.build().map_err(|e| e.to_string())?;
    let resp = client.get(url).send().await.map_err(|e| e.to_string())?;
    if resp.status().is_redirection() {
        return Err(format!(
            "{location} answered with a redirect ({}); a description must be served directly",
            resp.status()
        ));
    }
    let resp = resp.error_for_status().map_err(|e| e.to_string())?;
    let body = read_capped(resp, DESCRIPTION_MAX).await?;
    parse_description(&String::from_utf8_lossy(&body), location)
}

/// Connects to a renderer named by description URL, UDN or friendly name. The renderer is
/// resolved again on every connect, so a device that moved is followed.
pub struct DiscoveredRenderer {
    pub address: String,
    pub discovery: Discovery,
}

fn not_found(address: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::NotFound,
        format!("{address} hasn't been found on the network"),
    )
}

/// The address of this machine facing `url`'s host. A connected UDP socket sends nothing.
fn local_ip_for(url: &str) -> io::Result<IpAddr> {
    let url = Url::parse(url).map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
    let host = url
        .host_str()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "no host in control URL"))?;
    let port = url.port_or_known_default().unwrap_or(80);
    let socket = UdpSocket::bind("0.0.0.0:0")?;
    socket.connect((host, port))?;
    Ok(socket.local_addr()?.ip())
}

impl DiscoveredRenderer {
    async fn describe(&self) -> io::Result<DeviceDesc> {
        let address = self.address.as_str();
        if address.starts_with("http://") || address.starts_with("https://") {
            return fetch_description(address, IO_TIMEOUT)
                .await
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e));
        }
        self.discovery
            .renderer(address)
            .ok_or_else(|| not_found(address))
    }
}

impl UpnpConnector for DiscoveredRenderer {
    fn target(&self) -> String {
        self.address.clone()
    }

    fn connect(&self) -> BoxFuture<'static, io::Result<UpnpLink>> {
        let this = Self {
            address: self.address.clone(),
            discovery: self.discovery.clone(),
        };
        Box::pin(async move {
            let desc = this.describe().await?;
            // The control host is the description's (parse_description checks it), so
            // this is the same check again, and it pins a name for the SOAP client.
            let (_, pin) = lan_url(&desc.av_transport)
                .await
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
            let local_ip = local_ip_for(&desc.av_transport)?;
            let sonos = desc.sonos();
            Ok(UpnpLink {
                control: std::sync::Arc::new(HttpControl::pinned(
                    desc,
                    IO_TIMEOUT,
                    session::LOAD_CALL_TIMEOUT,
                    pin.as_ref(),
                )),
                local_ip,
                sonos,
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::output::discovery::Found;

    const TV: &str = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/upnp/tv.xml"
    ));

    #[tokio::test]
    async fn connector_resolves_each_attempt() {
        let (discovery, tx) = Discovery::manual();
        let c = DiscoveredRenderer {
            address: "Kitchen".into(),
            discovery,
        };
        let err = c.describe().await.unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::NotFound);
        assert_eq!(err.to_string(), "Kitchen hasn't been found on the network");
        let desc = parse_description(TV, "http://10.0.0.3:49152/d.xml").unwrap();
        let c = DiscoveredRenderer {
            address: desc.name.clone(),
            ..c
        };
        tx.send(Found {
            renderers: vec![desc.clone()],
            ..Found::default()
        })
        .unwrap();
        assert_eq!(c.describe().await.unwrap(), desc);
    }

    /// A description server on 127.0.0.1; its address.
    async fn serve(app: axum::Router) -> SocketAddr {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        addr
    }

    /// The TV fixture with its control URLs relative to wherever it is served.
    fn tv_here() -> String {
        TV.replace("<URLBase>http://10.0.0.3:49152/</URLBase>", "")
    }

    #[tokio::test]
    async fn fetches_a_lan_description() {
        let addr =
            serve(axum::Router::new().route("/d.xml", axum::routing::get(|| async { tv_here() })))
                .await;
        let location = format!("http://{addr}/d.xml");
        let d = fetch_description(&location, IO_TIMEOUT).await.unwrap();
        assert_eq!(d.av_transport, format!("http://{addr}/avt_control"));
        let c = DiscoveredRenderer {
            address: location,
            discovery: Discovery::none(),
        };
        assert_eq!(c.describe().await.unwrap(), d);
        // localhost is a name: it resolves on the LAN, and the client is pinned to it.
        let by_name = format!("http://localhost:{}/d.xml", addr.port());
        let (_, pin) = lan_url(&by_name).await.unwrap();
        assert_eq!(pin.unwrap().host, "localhost");
    }

    #[tokio::test]
    async fn rejects_metadata_and_public_hosts_before_connecting() {
        for url in [
            "http://169.254.169.254/latest/meta-data/",
            "http://[fd00:ec2::254]/latest/meta-data/",
            "http://93.184.216.34/d.xml",
            "https://8.8.8.8/d.xml",
            "http://[::ffff:8.8.8.8]/d.xml",
        ] {
            let err = fetch_description(url, IO_TIMEOUT).await.unwrap_err();
            assert!(err.contains("isn't on the local network"), "{url}: {err}");
            assert!(check_description_url(url).is_err(), "{url}");
        }
        assert!(check_description_url("http://10.0.0.3:49152/d.xml").is_ok());
        assert!(check_description_url("http://tv.local/d.xml").is_ok());
        assert!(check_description_url("ftp://10.0.0.3/d.xml").is_err());
        assert!(check_description_url("http://").is_err());
    }

    #[tokio::test]
    async fn does_not_follow_redirects() {
        let addr = serve(
            axum::Router::new()
                .route(
                    "/d.xml",
                    axum::routing::get(|| async {
                        axum::response::Redirect::temporary("/real.xml")
                    }),
                )
                .route("/real.xml", axum::routing::get(|| async { tv_here() })),
        )
        .await;
        let err = fetch_description(&format!("http://{addr}/d.xml"), IO_TIMEOUT)
            .await
            .unwrap_err();
        assert!(err.contains("redirect"), "{err}");
    }

    #[tokio::test]
    async fn rejects_a_description_over_the_cap() {
        let big = format!("{}{}", tv_here(), " ".repeat(DESCRIPTION_MAX));
        let addr = serve(
            axum::Router::new().route("/d.xml", axum::routing::get(move || async move { big })),
        )
        .await;
        let err = fetch_description(&format!("http://{addr}/d.xml"), IO_TIMEOUT)
            .await
            .unwrap_err();
        assert_eq!(err, "the description is larger than 256 KiB");
    }

    #[tokio::test]
    async fn stops_reading_an_endless_description() {
        // No Content-Length and no end: reading it whole would never finish.
        let addr = serve(axum::Router::new().route(
            "/d.xml",
            axum::routing::get(|| async {
                let chunk = axum::body::Bytes::from(vec![b' '; 16 * 1024]);
                axum::body::Body::from_stream(futures_util::stream::repeat_with(move || {
                    Ok::<_, std::io::Error>(chunk.clone())
                }))
            }),
        ))
        .await;
        let started = std::time::Instant::now();
        let err = fetch_description(&format!("http://{addr}/d.xml"), Duration::from_secs(30))
            .await
            .unwrap_err();
        assert_eq!(err, "the description is larger than 256 KiB");
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[tokio::test]
    async fn rejects_a_control_url_on_another_host() {
        let addr = serve(axum::Router::new().route(
            "/d.xml",
            axum::routing::get(|| async {
                tv_here().replace(
                    "<controlURL>/avt_control</controlURL>",
                    "<controlURL>http://192.168.1.1/apply.cgi</controlURL>",
                )
            }),
        ))
        .await;
        let err = fetch_description(&format!("http://{addr}/d.xml"), IO_TIMEOUT)
            .await
            .unwrap_err();
        assert!(err.contains("isn't on the description's host"), "{err}");
    }

    #[test]
    fn local_ip_faces_the_host() {
        assert_eq!(
            local_ip_for("http://127.0.0.1:49152/ctl").unwrap(),
            "127.0.0.1".parse::<IpAddr>().unwrap()
        );
    }
}
