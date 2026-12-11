//! Which hosts an output may reach: devices on the local network, never the internet nor
//! a cloud metadata service. An address typed into `PUT /api/output` is attacker-chosen
//! until proven otherwise, so a UPnP description URL or a `host:port` must point here.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

/// Cloud instance metadata services. They are link-local, but no speaker lives there.
const METADATA_V4: [Ipv4Addr; 2] = [
    Ipv4Addr::new(169, 254, 169, 254),
    Ipv4Addr::new(169, 254, 170, 2),
];
const METADATA_V6: Ipv6Addr = Ipv6Addr::new(0xfd00, 0x0ec2, 0, 0, 0, 0, 0, 0x0254);

fn lan_v4(ip: Ipv4Addr) -> bool {
    (ip.is_private() || ip.is_loopback() || ip.is_link_local()) && !METADATA_V4.contains(&ip)
}

/// A private, link-local or loopback address, other than a cloud metadata service.
pub(crate) fn lan_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => lan_v4(v4),
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return lan_v4(v4);
            }
            let first = v6.segments()[0];
            let unique_local = first & 0xfe00 == 0xfc00;
            let link_local = first & 0xffc0 == 0xfe80;
            (v6.is_loopback() || unique_local || link_local) && v6 != METADATA_V6
        }
    }
}

fn not_lan(host: &str) -> String {
    format!("{host} isn't on the local network: use a private, link-local or loopback address")
}

/// The IP of a host written as a literal (`10.0.0.3`, `[fe80::1]`, `::1`), if it is one.
pub(crate) fn literal(host: &str) -> Option<IpAddr> {
    let bare = host
        .strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(host);
    bare.parse().ok()
}

/// Rejects a host written as an IP literal outside the local network. A name passes: it is
/// checked when it is resolved (`resolve_lan`).
pub(crate) fn check_literal(host: &str) -> Result<(), String> {
    match literal(host) {
        Some(ip) if !lan_ip(ip) => Err(not_lan(host)),
        _ => Ok(()),
    }
}

/// Rejects the host of a `host:port` written as an IP literal outside the local network.
pub(crate) fn check_host_port(s: &str) -> Result<(), String> {
    let host = s.rsplit_once(':').map_or(s, |(h, _)| h);
    // A bare IPv6 literal has colons of its own.
    if literal(s).is_some() {
        return check_literal(s);
    }
    check_literal(host)
}

/// The addresses `host` resolves to, when every one of them is on the local network. All
/// of them, not just one: the client could connect to any.
pub(crate) async fn resolve_lan(host: &str, port: u16) -> Result<Vec<SocketAddr>, String> {
    if let Some(ip) = literal(host) {
        return if lan_ip(ip) {
            Ok(vec![SocketAddr::new(ip, port)])
        } else {
            Err(not_lan(host))
        };
    }
    let addrs: Vec<SocketAddr> = tokio::net::lookup_host((host, port))
        .await
        .map_err(|e| format!("can't resolve {host}: {e}"))?
        .collect();
    if addrs.is_empty() {
        return Err(format!("can't resolve {host}"));
    }
    if addrs.iter().any(|a| !lan_ip(a.ip())) {
        return Err(not_lan(host));
    }
    Ok(addrs)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    #[test]
    fn lan_addresses_pass() {
        for ok in [
            "10.0.0.3",
            "172.16.0.1",
            "172.31.255.254",
            "192.168.1.91",
            "127.0.0.1",
            "169.254.3.4",
            "::1",
            "fd12:3456::1",
            "fe80::1",
            "::ffff:192.168.1.20",
        ] {
            assert!(lan_ip(ip(ok)), "{ok}");
        }
    }

    #[test]
    fn internet_and_metadata_addresses_fail() {
        for bad in [
            "8.8.8.8",
            "1.2.3.4",
            "172.32.0.1",
            "100.64.0.1",
            "0.0.0.0",
            "255.255.255.255",
            "224.0.0.1",
            "169.254.169.254",
            "169.254.170.2",
            "2001:4860:4860::8888",
            "::",
            "fd00:ec2::254",
            "::ffff:8.8.8.8",
            "::ffff:169.254.169.254",
        ] {
            assert!(!lan_ip(ip(bad)), "{bad}");
        }
    }

    #[test]
    fn check_literal_lets_names_through() {
        assert!(check_literal("10.0.0.3").is_ok());
        assert!(check_literal("[fe80::1]").is_ok());
        assert!(check_literal("nidoo.local").is_ok());
        let err = check_literal("169.254.169.254").unwrap_err();
        assert_eq!(
            err,
            "169.254.169.254 isn't on the local network: use a private, link-local or loopback address"
        );
        assert!(check_literal("[2001:db8::1]").is_err());
    }

    #[test]
    fn check_host_port_reads_the_host() {
        assert!(check_host_port("192.168.1.91:4953").is_ok());
        assert!(check_host_port("[::1]:4953").is_ok());
        assert!(check_host_port("nidoo.local:4953").is_ok());
        assert!(check_host_port("10.0.0.5").is_ok());
        assert!(check_host_port("::1").is_ok());
        assert!(check_host_port("8.8.8.8:8009").is_err());
        assert!(check_host_port("8.8.8.8").is_err());
        assert!(check_host_port("[2001:4860::1]:7000").is_err());
        assert!(check_host_port("2001:4860::1").is_err());
    }

    #[tokio::test]
    async fn resolve_lan_checks_every_address() {
        assert_eq!(
            resolve_lan("127.0.0.1", 80).await.unwrap(),
            vec!["127.0.0.1:80".parse().unwrap()]
        );
        assert_eq!(
            resolve_lan("[::1]", 80).await.unwrap(),
            vec!["[::1]:80".parse().unwrap()]
        );
        let local = resolve_lan("localhost", 80).await.unwrap();
        assert!(local.iter().all(|a| a.ip().is_loopback()), "{local:?}");
        assert!(resolve_lan("169.254.169.254", 80).await.is_err());
        assert!(resolve_lan("93.184.216.34", 80).await.is_err());
    }
}
