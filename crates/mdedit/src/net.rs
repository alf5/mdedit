//! Going online: secure (https) connections, and fetching for checking
//! signatures (revocation answers and issuers' certificates) and for the
//! EU trusted lists, only when the person asks (or has asked for it on
//! opening). What is sent names a certificate or a list, nothing of the
//! document.
//!
//! Addresses that come from certificates in a document, which anyone can
//! write, are asked only on the public internet: never this computer or
//! the local network (a router's settings page, say). The check is on the
//! addresses actually connected to, at every connection, so neither a
//! second lookup nor a redirect can lead somewhere else.
//!
//! https uses rustls with graviola's cryptography: Rust and formally
//! verified assembly, no C. That assembly needs an x86-64 processor from
//! about 2013 on, or an ARM64 one; on others, https addresses aren't asked.

use std::io;
use std::net::IpAddr;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use mdedit_core::pdf::Request;
use rustls::crypto::CryptoProvider;
use rustls::pki_types::{
    AlgorithmIdentifier, InvalidSignature, SignatureVerificationAlgorithm, alg_id,
};
use ureq::config::Config;
use ureq::http::Uri;
use ureq::tls::{RootCerts, TlsConfig, TlsProvider};
use ureq::unversioned::resolver::{DefaultResolver, ResolvedSocketAddrs, Resolver};
use ureq::unversioned::transport::{DefaultConnector, NextTimeout};

/// How long to wait for an issuer before giving up.
const TIMEOUT: Duration = Duration::from_secs(20);
/// The most an answer may be. OCSP answers are a few kilobytes; a large
/// issuer's revocation list can run to megabytes.
const MAX_ANSWER: u64 = 1 << 20;
const MAX_LIST: u64 = 32 << 20;

/// Why an https address can't be asked here.
pub const NO_HTTPS: &str = "this computer's processor lacks what mdedit's secure connections need";

/// The host part of a URL, for messages.
pub fn host(url: &str) -> &str {
    let rest = url.split_once("://").map_or(url, |(_, r)| r);
    rest.split(['/', '?', '#']).next().unwrap_or(rest)
}

/// Can this computer make https connections? graviola needs these
/// instructions, and stops the program without them.
pub fn https_works() -> bool {
    #[cfg(target_arch = "x86_64")]
    {
        std::arch::is_x86_feature_detected!("aes")
            && std::arch::is_x86_feature_detected!("pclmulqdq")
            && std::arch::is_x86_feature_detected!("bmi1")
            && std::arch::is_x86_feature_detected!("adx")
            && std::arch::is_x86_feature_detected!("avx")
            && std::arch::is_x86_feature_detected!("avx2")
    }
    #[cfg(target_arch = "aarch64")]
    {
        std::arch::is_aarch64_feature_detected!("neon")
            && std::arch::is_aarch64_feature_detected!("aes")
            && std::arch::is_aarch64_feature_detected!("pmull")
            && std::arch::is_aarch64_feature_detected!("sha2")
    }
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    {
        false
    }
}

/// ECDSA P-521 with SHA-512, for certificates: graviola has no P-521.
#[derive(Debug)]
struct P521Sha512;

impl SignatureVerificationAlgorithm for P521Sha512 {
    fn public_key_alg_id(&self) -> AlgorithmIdentifier {
        alg_id::ECDSA_P521
    }

    fn signature_alg_id(&self) -> AlgorithmIdentifier {
        alg_id::ECDSA_SHA512
    }

    fn verify_signature(
        &self,
        key: &[u8],
        message: &[u8],
        sig: &[u8],
    ) -> Result<(), InvalidSignature> {
        use p521::ecdsa::signature::hazmat::PrehashVerifier as _;
        use sha2::Digest as _;
        let key = p521::ecdsa::VerifyingKey::from_sec1_bytes(key).map_err(|_| InvalidSignature)?;
        let sig = p521::ecdsa::Signature::from_der(sig).map_err(|_| InvalidSignature)?;
        key.verify_prehash(&sha2::Sha512::digest(message), &sig)
            .map_err(|_| InvalidSignature)
    }
}

/// The cryptography for https, if this computer can run it.
fn crypto() -> Option<Arc<CryptoProvider>> {
    static PROVIDER: OnceLock<Option<Arc<CryptoProvider>>> = OnceLock::new();
    PROVIDER
        .get_or_init(|| {
            https_works().then(|| {
                let mut p = rustls_graviola::default_provider();
                let mut all = p.signature_verification_algorithms.all.to_vec();
                all.push(&P521Sha512);
                // Made once, for the life of the program.
                p.signature_verification_algorithms.all = Box::leak(all.into_boxed_slice());
                Arc::new(p)
            })
        })
        .clone()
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

/// What the resolver says when a host is private.
const PRIVATE: &str = "private address";

/// Looks hosts up as usual, but refuses any that has an address off the
/// public internet. Every connection looks up through this, redirects
/// included.
#[derive(Debug)]
struct PublicOnly;

impl Resolver for PublicOnly {
    fn resolve(
        &self,
        uri: &Uri,
        config: &Config,
        timeout: NextTimeout,
    ) -> Result<ResolvedSocketAddrs, ureq::Error> {
        let addrs = DefaultResolver::default().resolve(uri, config, timeout)?;
        if addrs.iter().any(|a| !is_public(a.ip())) {
            return Err(ureq::Error::Io(io::Error::new(
                io::ErrorKind::PermissionDenied,
                PRIVATE,
            )));
        }
        Ok(addrs)
    }
}

/// How to go online for one kind of fetch.
pub struct Ask {
    pub timeout: Duration,
    /// Only addresses on the public internet, connected to directly.
    pub public_only: bool,
    pub redirects: u32,
}

impl Ask {
    pub fn agent(&self) -> ureq::Agent {
        let mut config = ureq::Agent::config_builder()
            .timeout_global(Some(self.timeout))
            .http_status_as_error(false)
            .max_redirects(self.redirects);
        if let Some(crypto) = crypto() {
            config = config.tls_config(
                TlsConfig::builder()
                    .provider(TlsProvider::Rustls)
                    .root_certs(RootCerts::WebPki)
                    .unversioned_rustls_crypto_provider(crypto)
                    .build(),
            );
        }
        if self.public_only {
            // A proxy would be what's looked up and connected to, not
            // the address asked for.
            let config = config.proxy(None).build();
            ureq::Agent::with_parts(config, DefaultConnector::new(), PublicOnly)
        } else {
            config.build().into()
        }
    }
}

/// Why `url` can't be asked here, if it can't: it must be http, or https
/// where this computer can make secure connections.
pub fn url_problem(url: &str) -> Option<String> {
    let host = host(url);
    if url.starts_with("https://") {
        (!https_works()).then(|| format!("{host} can't be asked: {NO_HTTPS}"))
    } else if url.starts_with("http://") {
        None
    } else {
        Some(format!("{host} isn't a web address"))
    }
}

/// A failure to reach `host`, in words.
pub fn unreachable(host: &str, e: &ureq::Error) -> String {
    match e {
        ureq::Error::Io(io)
            if io.kind() == io::ErrorKind::PermissionDenied && io.to_string() == PRIVATE =>
        {
            format!("{host} is on this computer or a private network, so it wasn't asked")
        }
        _ => format!("couldn't reach {host} ({e})"),
    }
}

/// Fetch what `request` asks for: the answer's body, or why there is none.
pub fn fetch(request: &Request) -> Result<Vec<u8>, String> {
    fetch_from(request, false)
}

/// [`fetch`], or with `local` also from this computer (for tests).
fn fetch_from(request: &Request, local: bool) -> Result<Vec<u8>, String> {
    let url = request.url();
    let host = host(url);
    if let Some(why) = url_problem(url) {
        return Err(why);
    }
    let agent = Ask {
        timeout: TIMEOUT,
        public_only: !local,
        redirects: 0,
    }
    .agent();
    let (reply, limit) = match request {
        Request::Get(_) => (agent.get(url).call(), MAX_LIST),
        Request::Post {
            content_type, body, ..
        } => (
            agent
                .post(url)
                .header("Content-Type", *content_type)
                .send(&body[..]),
            MAX_ANSWER,
        ),
    };
    let mut reply = reply.map_err(|e| unreachable(host, &e))?;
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
        let here = fetch(&Request::Get(ok.clone())).unwrap_err();
        assert!(here.contains("private network"), "{here}");
        for odd in ["http://", "ftp://example.org/", "file:///etc"] {
            assert!(fetch(&Request::Get(odd.into())).is_err(), "{odd}");
        }
        // A host that names this computer, by name.
        let port = ok.rsplit(':').next().unwrap().to_string();
        let named = format!("http://localhost:{port}");
        let here = fetch(&Request::Get(named)).unwrap_err();
        assert!(here.contains("private network"), "{here}");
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
