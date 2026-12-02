//! Fetching for checking signatures: revocation answers and issuers'
//! certificates, only when the person asks (or has asked for it on
//! opening). What is sent names a certificate, nothing of the document.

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

/// Fetch what `request` asks for: the answer's body, or why there is none.
pub fn fetch(request: &Request) -> Result<Vec<u8>, String> {
    let url = request.url();
    let host = host(url);
    if !url.starts_with("http://") {
        return Err(format!("{host} needs a secure connection"));
    }
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(TIMEOUT))
        .http_status_as_error(false)
        .build()
        .into();
    let (reply, limit) = match request {
        Request::Get(url) => (agent.get(url).call(), MAX_LIST),
        Request::Post {
            url,
            content_type,
            body,
        } => (
            agent
                .post(url)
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
        assert_eq!(fetch(&Request::Get(ok.clone())).unwrap(), b"answer");
        let post = Request::Post {
            url: ok,
            content_type: "application/ocsp-request",
            body: vec![1, 2, 3],
        };
        assert_eq!(fetch(&post).unwrap(), b"answer");
        let refused = fetch(&Request::Get(server(404, Vec::new()))).unwrap_err();
        assert!(refused.ends_with("answered 404"), "{refused}");
        let secure = fetch(&Request::Get("https://ocsp.example/".into())).unwrap_err();
        assert_eq!(secure, "ocsp.example needs a secure connection");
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
