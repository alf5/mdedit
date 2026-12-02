//! Fetching for checking signatures: revocation answers and issuers'
//! certificates, only when the person asks (or has asked for it on
//! opening). What is sent names a certificate, nothing of the document.
//!
//! The addresses come from certificates in the document, which anyone can
//! write, so only addresses on the public internet are asked: never this
//! computer or the local network (a router's settings page, say). The
//! address checked is the one connected to, and redirects aren't followed,
//! so neither a second lookup nor a redirect can lead somewhere else.

use std::net::{IpAddr, SocketAddr, ToSocketAddrs as _};
use std::time::Duration;

use mdedit_core::pdf::Request;

/// How long to wait for an issuer before giving up.
const TIMEOUT: Duration = Duration::from_secs(20);
/// The most an answer may be. OCSP answers are a few kilobytes; a large
/// issuer's revocation list can run to megabytes.
const MAX_ANSWER: u64 = 1 << 20;
const MAX_LIST: u64 = 32 << 20;

/// The host part of a URL, for messages.
pub fn host(url: &str) -> &str {
    let rest = url.split_once("://").map_or(url, |(_, r)| r);
    rest.split(['/', '?', '#']).next().unwrap_or(rest)
}

/// Is `ip` on the public internet: not this computer, a private or
/// link-local network, or a range set aside?
fn is_public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let [a, b, c, _] = v4.octets();
            !(v4.is_unspecified()
                || v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_broadcast()
                || v4.is_documentation()
                || v4.is_multicast()
                || a == 0
                || a >= 240
                || (a == 100 && (64..128).contains(&b))
                || (a == 192 && b == 0 && c == 0)
                || (a == 198 && (18..20).contains(&b)))
        }
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_public(IpAddr::V4(v4));
            }
            // Only global unicast (2000::/3), less the ranges that are for
            // documentation or that carry an IPv4 address inside (6to4,
            // Teredo), which could lead to a private one. NAT64, fc00::/7,
            // fe80::/10, fec0::/10, ::1 and the like all lie outside it.
            let [a, b, ..] = v6.segments();
            (a & 0xe000) == 0x2000 && a != 0x2002 && !(a == 0x2001 && (b == 0 || b == 0x0db8))
        }
    }
}

/// Where `url` (http) points: its authority, path and the addresses its
/// host has. Refused when the authority holds anything but a host and port.
fn resolve(url: &str) -> Result<(&str, &str, Vec<SocketAddr>), String> {
    let rest = url.strip_prefix("http://").unwrap_or(url);
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let (authority, path) = rest.split_at(end);
    let bad = || format!("{authority} isn't an address that can be asked");
    if authority.is_empty() || authority.contains('@') {
        return Err(bad());
    }
    let (name, port) = match authority.strip_prefix('[') {
        Some(v6) => {
            let (ip, after) = v6.split_once(']').ok_or_else(bad)?;
            (ip, after.strip_prefix(':'))
        }
        None => match authority.rsplit_once(':') {
            Some((h, p)) => (h, Some(p)),
            None => (authority, None),
        },
    };
    let port: u16 = match port {
        Some(p) => p.parse().map_err(|_| bad())?,
        None => 80,
    };
    let addrs: Vec<SocketAddr> = (name, port)
        .to_socket_addrs()
        .map_err(|e| format!("couldn't find {name} ({e})"))?
        .collect();
    if addrs.is_empty() {
        return Err(format!("couldn't find {name}"));
    }
    Ok((authority, path, addrs))
}

/// Fetch what `request` asks for: the answer's body, or why there is none.
pub fn fetch(request: &Request) -> Result<Vec<u8>, String> {
    fetch_from(request, false)
}

/// [`fetch`], or with `local` also from this computer (for tests).
fn fetch_from(request: &Request, local: bool) -> Result<Vec<u8>, String> {
    let url = request.url();
    let host = host(url);
    if !url.starts_with("http://") {
        return Err(format!("{host} needs a secure connection"));
    }
    let (authority, path, addrs) = resolve(url)?;
    if !local && addrs.iter().any(|a| !is_public(a.ip())) {
        return Err(format!(
            "{host} is on this computer or a private network, so it wasn't asked"
        ));
    }
    // Connect to the address just checked, naming the host as asked.
    let target = format!("http://{}{path}", addrs[0]);
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(TIMEOUT))
        .http_status_as_error(false)
        .max_redirects(0)
        .build()
        .into();
    let (reply, limit) = match request {
        Request::Get(_) => (
            agent.get(&target).header("Host", authority).call(),
            MAX_LIST,
        ),
        Request::Post {
            content_type, body, ..
        } => (
            agent
                .post(&target)
                .header("Host", authority)
                .header("Content-Type", *content_type)
                .send(&body[..]),
            MAX_ANSWER,
        ),
    };
    let mut reply = reply.map_err(|e| format!("couldn't reach {host} ({e})"))?;
    let status = reply.status().as_u16();
    if status != 200 {
        return Err(format!("{host} answered {status}"));
    }
    reply
        .body_mut()
        .with_config()
        .limit(limit)
        .read_to_vec()
        .map_err(|e| format!("{host} didn't finish answering ({e})"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::timestamp::tests::server;

    #[test]
    fn answers_and_failures() {
        let ok = server(200, b"answer".to_vec());
        assert_eq!(
            fetch_from(&Request::Get(ok.clone()), true).unwrap(),
            b"answer"
        );
        let post = Request::Post {
            url: ok.clone(),
            content_type: "application/ocsp-request",
            body: vec![1, 2, 3],
        };
        assert_eq!(fetch_from(&post, true).unwrap(), b"answer");
        let refused = fetch_from(&Request::Get(server(404, Vec::new())), true).unwrap_err();
        assert!(refused.ends_with("answered 404"), "{refused}");
        // Redirects aren't followed: they could lead anywhere.
        let moved = fetch_from(&Request::Get(server(302, Vec::new())), true).unwrap_err();
        assert!(moved.ends_with("answered 302"), "{moved}");
        // A certificate naming this computer isn't asked about.
        let here = fetch(&Request::Get(ok)).unwrap_err();
        assert!(here.contains("private network"), "{here}");
        for odd in [
            "http://user@example.org/",
            "http://example.org:x/",
            "http://",
        ] {
            assert!(fetch(&Request::Get(odd.into())).is_err(), "{odd}");
        }
        let secure = fetch(&Request::Get("https://ocsp.example/".into())).unwrap_err();
        assert_eq!(secure, "ocsp.example needs a secure connection");
    }

    #[test]
    fn only_public_addresses() {
        for ip in [
            "127.0.0.1",
            "10.1.2.3",
            "172.16.0.1",
            "192.168.1.1",
            "169.254.169.254",
            "100.64.0.1",
            "0.0.0.0",
            "255.255.255.255",
            "::1",
            "fe80::1",
            "fd00::1",
            "::ffff:192.168.1.1",
            "2001:db8::1",
            "::192.168.1.1",
            "64:ff9b::a00:1",
            "64:ff9b:1::a00:1",
            "2002:c0a8:101::1",
            "2001:0:4136:e378::1",
            "fec0::1",
            "ff02::1",
            "::",
        ] {
            assert!(!is_public(ip.parse().unwrap()), "{ip}");
        }
        for ip in [
            "8.8.8.8",
            "192.229.211.108",
            "2606:4700::1111",
            "2a00:1450:4001::64",
        ] {
            assert!(is_public(ip.parse().unwrap()), "{ip}");
        }
    }

    /// Asks real issuers about real certificates: each PEM file named in
    /// `MDEDIT_CHAINS` (a chain, the certificate in question first).
    /// `cargo test -p mdedit real_issuers -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn real_issuers_answer() {
        use der::DecodePem as _;
        let files = std::env::var("MDEDIT_CHAINS").expect("MDEDIT_CHAINS");
        let now = jiff::Timestamp::now().as_second();
        for file in files.split(':') {
            let pem = std::fs::read_to_string(file).unwrap();
            let chain: Vec<Vec<u8>> = pem
                .split_inclusive("-----END CERTIFICATE-----")
                .filter_map(|p| x509_cert::Certificate::from_pem(p.trim()).ok())
                .map(|c| der::Encode::to_der(&c).unwrap())
                .collect();
            let got = mdedit_core::pdf::check_certificates_online(&chain, &fetch, now);
            println!(
                "{file}: {:?} (gathered {} OCSP, {} lists, {} certificates)",
                got.revocation,
                got.evidence.ocsps().count(),
                got.evidence.crls().count(),
                got.evidence.certificates().count()
            );
        }
    }
}
