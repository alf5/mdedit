//! Asking a timestamp service for trusted time: the one network call
//! signing makes, and only when the person asks for trusted time. What is
//! sent is a hash of the signature, nothing of the document.

use std::time::Duration;

use mdedit_core::pdf::{REQUEST_TYPE, timestamp_request, token_from_reply};

/// How long to wait for a service before giving up.
const TIMEOUT: Duration = Duration::from_secs(20);
/// The most a reply may be: a timestamp and its certificates are a few
/// kilobytes.
const MAX_REPLY: u64 = 1 << 20;

/// The host part of a service's URL, for messages.
pub fn host(url: &str) -> &str {
    let rest = url.split_once("://").map_or(url, |(_, r)| r);
    rest.split(['/', '?', '#']).next().unwrap_or(rest)
}

/// Why `url` can't be a timestamp service's address, if it can't.
///
/// http:// or https://. A timestamp is signed by its service and checked
/// here, so http:// is as safe; https:// also keeps who is asking private.
pub fn url_problem(url: &str) -> Option<String> {
    let url = url.trim();
    let web = url.starts_with("http://") || url.starts_with("https://");
    if !web || host(url).is_empty() {
        Some("Enter the service's address, starting with http:// or https://.".into())
    } else if url.starts_with("https://") && !crate::net::https_works() {
        Some(format!(
            "This computer can't make secure connections: {}. Try http://.",
            crate::net::NO_HTTPS
        ))
    } else {
        None
    }
}

/// A timestamp for `signature` (a signature value) from the service at
/// `url`, checked.
pub fn fetch(url: &str, signature: &[u8]) -> Result<Vec<u8>, String> {
    let host = host(url);
    if let Some(why) = url_problem(url) {
        return Err(why);
    }
    let (request, nonce) = timestamp_request(signature);
    // The person chose the service, so it may be on their own network.
    let agent = crate::net::Ask {
        timeout: TIMEOUT,
        public_only: false,
        redirects: 5,
    }
    .agent();
    let mut reply = agent
        .post(url)
        .header("Content-Type", REQUEST_TYPE)
        .send(&request[..])
        .map_err(|e| format!("Couldn't reach the timestamp service at {host} ({e})."))?;
    let status = reply.status().as_u16();
    if status != 200 {
        return Err(format!(
            "The timestamp service at {host} didn't give a timestamp (it answered {status})."
        ));
    }
    let body = reply
        .body_mut()
        .with_config()
        .limit(MAX_REPLY)
        .read_to_vec()
        .map_err(|e| format!("The timestamp service at {host} didn't finish answering ({e})."))?;
    token_from_reply(&body, signature, &nonce)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::io::{Read as _, Write as _};

    /// A web server on this computer that answers every request with
    /// `status` and `body`, for as long as the test runs. Its URL.
    pub(crate) fn server(status: u16, body: Vec<u8>) -> String {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/tsa", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut s) = stream else { continue };
                // Read the request: headers, then the body they announce.
                let mut got = Vec::new();
                let mut buf = [0u8; 4096];
                while let Ok(n) = s.read(&mut buf) {
                    if n == 0 {
                        break;
                    }
                    got.extend_from_slice(&buf[..n]);
                    let text = String::from_utf8_lossy(&got);
                    if let Some(end) = text.find("\r\n\r\n") {
                        let len = text[..end]
                            .lines()
                            .find_map(|l| {
                                let (k, v) = l.split_once(':')?;
                                k.eq_ignore_ascii_case("content-length")
                                    .then(|| v.trim().parse::<usize>().ok())?
                            })
                            .unwrap_or(0);
                        if got.len() >= end + 4 + len {
                            break;
                        }
                    }
                }
                let head = format!(
                    "HTTP/1.1 {status} X\r\nContent-Type: application/timestamp-reply\r\n\
                     Content-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = s.write_all(head.as_bytes());
                let _ = s.write_all(&body);
            }
        });
        url
    }

    #[test]
    fn urls_and_hosts() {
        assert_eq!(
            host("http://timestamp.digicert.com"),
            "timestamp.digicert.com"
        );
        assert_eq!(host("https://ts.ssl.com/path?x"), "ts.ssl.com");
        assert_eq!(url_problem(" http://timestamp.digicert.com "), None);
        assert!(url_problem("timestamp.digicert.com").is_some());
        assert!(url_problem("http://").is_some());
        assert_eq!(
            url_problem("https://ts.ssl.com").is_none(),
            crate::net::https_works()
        );
        assert!(url_problem("ftp://ts.example").is_some());
    }

    #[test]
    fn a_service_that_fails_says_so() {
        let refused = fetch(&server(500, Vec::new()), b"sig").unwrap_err();
        assert!(refused.contains("answered 500"), "{refused}");
        let nonsense = fetch(&server(200, b"nonsense".to_vec()), b"sig").unwrap_err();
        assert_eq!(nonsense, "The timestamp service's reply can't be read.");
        // Nothing listening there.
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let down = fetch(&format!("http://127.0.0.1:{port}/"), b"sig").unwrap_err();
        assert!(
            down.starts_with("Couldn't reach the timestamp service at 127.0.0.1"),
            "{down}"
        );
    }

    /// Long-term validation for real, from DigiCert and the issuers it
    /// names: `cargo test -p mdedit real_long_term -- --ignored --nocapture`.
    /// With `MDEDIT_SIGNED_OUT=dir`, the file is written there as
    /// `long-term.pdf` for other readers to check.
    #[test]
    #[ignore]
    fn a_real_long_term_validation() {
        use mdedit_core::pdf::{
            Check, Document, Evidence, KeyKind, Look, Revocation, SignSpec, SignTime,
            SignatureKind, add_long_term, sign_with,
        };
        use std::sync::Arc;
        let id = mdedit_core::pdf::DigitalId::create("Long Term", None, KeyKind::Rsa).unwrap();
        let spec = SignSpec {
            page: 0,
            rect: [100., 100., 320., 166.],
            look: Look::Name,
            reason: Some("Checkable for years".into()),
            location: None,
            lock: false,
        };
        let stamp = |v: &[u8]| fetch("http://timestamp.digicert.com", v);
        let original = Arc::new(crate::pdf_view::tests::sample_pdf());
        let signed =
            Arc::new(sign_with(&original, &id, &spec, &SignTime::now(), Some(&stamp)).unwrap());
        let now = jiff::Timestamp::now().as_second();
        let lt = add_long_term(
            &signed,
            &Evidence::default(),
            &crate::net::fetch,
            Some(&stamp),
            now,
            false,
        )
        .unwrap();
        println!("problems: {:?}", lt.problems);
        assert!(lt.stored && lt.stamped);
        let bytes = Arc::new(lt.bytes.clone());
        let doc = Document::open(bytes.clone(), "").unwrap();
        let stored = doc.stored_evidence();
        println!(
            "stored: {} OCSP, {} lists, {} certificates",
            stored.ocsps().count(),
            stored.crls().count(),
            stored.certificates().count()
        );
        let sigs = doc.signatures(&bytes);
        assert_eq!(sigs.len(), 2);
        assert!(sigs.iter().all(|s| s.check == Check::Valid));
        assert_eq!(sigs[1].kind, SignatureKind::Timestamp);
        assert!(!sigs[0].later.any());
        assert!(matches!(sigs[0].revocation, Revocation::NotChecked));
        if let Some(dir) = std::env::var_os("MDEDIT_SIGNED_OUT") {
            std::fs::write(std::path::Path::new(&dir).join("long-term.pdf"), &lt.bytes).unwrap();
        }
    }

    /// Asks DigiCert for real: `cargo test -p mdedit real_service -- --ignored`.
    /// With `MDEDIT_SIGNED_OUT=dir`, the signed file is written there for
    /// other readers to check.
    #[test]
    #[ignore]
    fn a_real_service_gives_a_timestamp() {
        use mdedit_core::pdf::{
            Check, Document, KeyKind, Look, SignSpec, SignTime, Status, Trust, sign_with,
        };
        use std::sync::Arc;
        let id = mdedit_core::pdf::DigitalId::create("Real Time", None, KeyKind::Rsa).unwrap();
        let spec = SignSpec {
            page: 0,
            rect: [100., 100., 320., 166.],
            look: Look::Name,
            reason: Some("Trusted time from DigiCert".into()),
            location: None,
            lock: false,
        };
        let stamp = |v: &[u8]| fetch("http://timestamp.digicert.com", v);
        let original = Arc::new(crate::pdf_view::tests::sample_pdf());
        let signed = sign_with(&original, &id, &spec, &SignTime::now(), Some(&stamp)).unwrap();
        let doc = Document::open(Arc::new(signed.clone()), "").unwrap();
        let sigs = doc.signatures(&signed);
        let ts = sigs[0].timestamp.as_ref().unwrap();
        assert_eq!(ts.check, Check::Valid);
        assert!(ts.known, "{}", ts.service);
        let trust = Trust::new([id.signer.fingerprint.clone()], []);
        assert!(sigs[0].trusted_time(&trust).is_some());
        assert!(matches!(
            sigs[0].status(&trust),
            Status::Good { trusted: true, .. }
        ));
        if let Some(dir) = std::env::var_os("MDEDIT_SIGNED_OUT") {
            std::fs::write(std::path::Path::new(&dir).join("timestamped.pdf"), &signed).unwrap();
        }
    }
}
