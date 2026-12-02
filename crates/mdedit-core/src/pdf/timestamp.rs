//! Trusted time: a timestamp service's signed statement that a signature
//! existed at a certain time (RFC 3161). It goes into the signature, so the
//! signature can be shown to have been made while its Digital ID was valid,
//! long after the ID expires.
//!
//! Asking a service is the caller's business (it is a network call): this
//! makes the request, reads the reply, and checks a timestamp found in a
//! signature.

use cms::content_info::ContentInfo;
use cms::signed_data::SignedData;
use der::asn1::{Int, ObjectIdentifier as Oid, OctetString};
use der::{Decode as _, Encode as _};
use x509_cert::spki::AlgorithmIdentifier;
use x509_tsp::{MessageImprint, TimeStampReq, TimeStampResp, TspVersion};

use super::signature::{Check, check_signed_data, describe};
use super::trust::{CertPath, Hash, from_known_root, timestamp_problem};

const TST_INFO: &str = "1.2.840.113549.1.9.16.1.4";
const SIGNED_DATA: &str = "1.2.840.113549.1.7.2";
const SHA256: &str = "2.16.840.1.101.3.4.2.1";
/// What a request is sent as, and a reply comes back as.
pub const REQUEST_TYPE: &str = "application/timestamp-query";

fn oid(s: &str) -> Oid {
    Oid::new_unwrap(s)
}

/// A timestamp in a signature.
#[derive(Clone, Debug, PartialEq)]
pub struct Timestamp {
    /// When, in seconds since 1970 (UTC).
    pub at: i64,
    /// When, in this computer's time zone: `YYYY-MM-DD HH:MM +HH:MM`.
    pub shown: String,
    /// The timestamp service, by name: its organisation's, if it gives one.
    pub service: String,
    /// Whether it is intact and is for this signature.
    pub check: Check,
    /// The service is a widely used one (see `roots/README.md`).
    pub known: bool,
    /// The service's certificate and its issuers.
    pub path: CertPath,
    /// The service's certificate (DER), for trusting it.
    pub certificate: Option<Vec<u8>>,
}

/// A request for a timestamp on `signature` (a signature value), and the
/// nonce that ties the reply to it.
pub fn request(signature: &[u8]) -> (Vec<u8>, Vec<u8>) {
    let mut nonce = [0u8; 8];
    rand_core::RngCore::fill_bytes(&mut rand_core::OsRng, &mut nonce);
    // A positive INTEGER: the top bit clear, and not a leading zero.
    nonce[0] = (nonce[0] & 0x7f) | 0x01;
    let req = TimeStampReq {
        version: TspVersion::V1,
        message_imprint: MessageImprint {
            hash_algorithm: AlgorithmIdentifier {
                oid: oid(SHA256),
                parameters: None,
            },
            hashed_message: OctetString::new(Hash::Sha256.digest(&[signature]))
                .expect("a hash fits"),
        },
        req_policy: None,
        nonce: Some(Int::new(&nonce).expect("eight bytes")),
        cert_req: true,
        extensions: None,
    };
    (req.to_der().expect("a request encodes"), nonce.to_vec())
}

/// The timestamp in a service's `reply` to `request(signature)`, checked.
pub fn token_from_reply(reply: &[u8], signature: &[u8], nonce: &[u8]) -> Result<Vec<u8>, String> {
    let resp = TimeStampResp::from_der(reply)
        .map_err(|_| "The timestamp service's reply can't be read.".to_string())?;
    use cmpv2::status::PkiStatus;
    if !matches!(
        resp.status.status,
        PkiStatus::Accepted | PkiStatus::GrantedWithMods
    ) {
        return Err("The timestamp service refused to give a timestamp.".into());
    }
    let token = resp
        .time_stamp_token
        .ok_or("The timestamp service sent no timestamp.")?
        .to_der()
        .map_err(|_| "The timestamp service's reply can't be read.".to_string())?;
    let (ts, tst) = read(&token, &[signature], "It is for a different signature.");
    if let Check::Broken(why) | Check::Unsupported(why) = ts.check {
        return Err(format!(
            "The timestamp service's timestamp doesn't check out: {why}"
        ));
    }
    let tst = tst.ok_or("The timestamp service's reply can't be read.")?;
    if tst.nonce.as_deref() != Some(nonce) {
        return Err("The timestamp service answered a different request.".into());
    }
    Ok(token)
}

/// Check a timestamp found in a signature whose value is `signature`.
pub(super) fn check(token: &[u8], signature: &[u8]) -> Timestamp {
    read(token, &[signature], "It is for a different signature.").0
}

/// Check a document timestamp: one over `parts`, the file around it.
pub(super) fn check_document(token: &[u8], parts: &[&[u8]]) -> Timestamp {
    read(
        token,
        parts,
        "The document was changed after it was timestamped.",
    )
    .0
}

/// What matters in a timestamp's contents (TSTInfo), read leniently:
/// services differ in the details (Apple's policy number, Microsoft's
/// fractions of a second).
struct Tst {
    imprint: MessageImprint,
    at: i64,
    nonce: Option<Vec<u8>>,
}

fn read_tst(der: &[u8]) -> Option<Tst> {
    use der::{AnyRef, Reader as _, SliceReader, Tag, Tagged as _};
    let mut r = SliceReader::new(der).ok()?;
    let (imprint, time, nonce) = r
        .sequence(|r| {
            let _version: AnyRef<'_> = r.decode()?;
            let _policy: AnyRef<'_> = r.decode()?;
            let imprint: MessageImprint = r.decode()?;
            let _serial: AnyRef<'_> = r.decode()?;
            let time: AnyRef<'_> = r.decode()?;
            // Then accuracy (a SEQUENCE), ordering (a BOOLEAN), the nonce
            // (the only INTEGER), and tagged fields.
            let mut nonce = None;
            while !r.is_finished() {
                let a: AnyRef<'_> = r.decode()?;
                if a.tag() == Tag::Integer && nonce.is_none() {
                    nonce = Some(a.value().to_vec());
                }
            }
            if time.tag() != Tag::GeneralizedTime {
                return Err(der::Tag::GeneralizedTime.value_error());
            }
            Ok((imprint, time.value().to_vec(), nonce))
        })
        .ok()?;
    Some(Tst {
        imprint,
        at: generalized_time(&time)?,
        nonce,
    })
}

/// `YYYYMMDDHHMMSS[.fff]Z` as seconds since 1970.
fn generalized_time(t: &[u8]) -> Option<i64> {
    let t = std::str::from_utf8(t).ok()?;
    let digits = t
        .get(..14)
        .filter(|d| d.bytes().all(|b| b.is_ascii_digit()))?;
    let rest = &t[14..];
    let rest = rest
        .strip_prefix('.')
        .map_or(rest, |f| f.trim_start_matches(|c: char| c.is_ascii_digit()));
    if rest != "Z" {
        return None;
    }
    let n = |r: std::ops::Range<usize>| digits[r].parse::<i64>().ok();
    // From a service not yet shown to be one: a date that can't be is
    // no date, not a crash.
    let date = jiff::civil::Date::new(n(0..4)? as i16, n(4..6)? as i8, n(6..8)? as i8).ok()?;
    let time =
        jiff::civil::Time::new(n(8..10)? as i8, n(10..12)? as i8, n(12..14)? as i8, 0).ok()?;
    let at = date
        .to_datetime(time)
        .to_zoned(jiff::tz::TimeZone::UTC)
        .ok()?;
    Some(at.timestamp().as_second())
}

/// A timestamp over `parts`, read and checked; `other` is what to say if it
/// is over something else.
fn read(token: &[u8], parts: &[&[u8]], other: &str) -> (Timestamp, Option<Tst>) {
    let mut ts = Timestamp {
        at: 0,
        shown: String::new(),
        service: "an unnamed timestamp service".into(),
        check: Check::Valid,
        known: false,
        path: CertPath::default(),
        certificate: None,
    };
    let broken = |mut ts: Timestamp, why: &str| {
        ts.check = Check::Broken(why.into());
        (ts, None)
    };
    let Some(signed) = ContentInfo::from_der(token)
        .ok()
        .filter(|i| i.content_type == oid(SIGNED_DATA))
        .and_then(|i| i.content.decode_as::<SignedData>().ok())
    else {
        return broken(ts, "It can't be read.");
    };
    let content = &signed.encap_content_info;
    let Some(tst_der) = content
        .econtent
        .as_ref()
        .filter(|_| content.econtent_type == oid(TST_INFO))
        .and_then(|c| c.decode_as::<OctetString>().ok())
    else {
        return broken(ts, "It can't be read.");
    };
    let Some(tst) = read_tst(tst_der.as_bytes()) else {
        return broken(ts, "It can't be read.");
    };
    ts.at = tst.at;
    ts.shown = local(ts.at);
    let checked = match check_signed_data(&signed, &[tst_der.as_bytes()]) {
        Ok(c) => c,
        Err((check, signer)) => {
            if let Some(s) = signer {
                ts.service = s.organization.unwrap_or(s.name);
            }
            ts.check = check;
            return (ts, None);
        }
    };
    let who = describe(&checked.cert);
    ts.service = who.organization.unwrap_or(who.name);
    ts.certificate = checked.cert.to_der().ok();
    ts.path = CertPath::of(&checked.cert, &checked.certs);
    ts.known = from_known_root(&checked.cert, &checked.certs);
    let imprint = &tst.imprint;
    let Some(hash) = Hash::from_oid(&imprint.hash_algorithm.oid) else {
        ts.check = Check::Unsupported("It uses a hash that can't be checked.".into());
        return (ts, None);
    };
    if imprint.hashed_message.as_bytes() != hash.digest(parts) {
        return broken(ts, other);
    }
    if let Some(why) = timestamp_problem(&checked.cert, &checked.certs, ts.at) {
        ts.known = false;
        return broken(ts, why);
    }
    (ts, Some(tst))
}

/// Seconds since 1970 as this computer shows times.
fn local(at: i64) -> String {
    jiff::Timestamp::from_second(at)
        .map(|t| super::SignTime::of(&t.to_zoned(jiff::tz::TimeZone::system())).shown)
        .unwrap_or_default()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use cms::builder::{SignedDataBuilder, SignerInfoBuilder};
    use cms::cert::{CertificateChoices, IssuerAndSerialNumber};
    use cms::signed_data::{EncapsulatedContentInfo, SignerIdentifier};
    use der::asn1::{Any, GeneralizedTime};
    use x509_cert::Certificate;
    use x509_cert::spki::AlgorithmIdentifierOwned;
    use x509_tsp::TstInfo;

    /// A timestamp service of our own, for tests: answers requests with
    /// timestamps at `at`, signed by `service` (issued by `root`).
    pub(crate) struct FakeService {
        pub service: (p256::ecdsa::SigningKey, Certificate),
        pub root: (p256::ecdsa::SigningKey, Certificate),
        pub at: i64,
    }

    impl FakeService {
        pub(crate) fn new(at: i64) -> FakeService {
            let root = super::super::trust::tests::cert("Test Time Root", true, None);
            // Long-lived, so tests can give times years ahead.
            let service =
                super::super::trust::tests::service_cert("Test Time Service", &root, 30, true);
            FakeService { service, root, at }
        }

        /// One whose certificate isn't for timestamps.
        pub(crate) fn impostor(at: i64) -> FakeService {
            let root = super::super::trust::tests::cert("Test Time Root", true, None);
            let service =
                super::super::trust::tests::service_cert("Test Time Service", &root, 30, false);
            FakeService { service, root, at }
        }

        pub(crate) fn answer(&self, request: &[u8]) -> Vec<u8> {
            let req = TimeStampReq::from_der(request).unwrap();
            let tst = TstInfo {
                version: TspVersion::V1,
                policy: oid("1.2.3.4"),
                message_imprint: req.message_imprint,
                serial_number: Int::new(&[7]).unwrap(),
                gen_time: GeneralizedTime::from_unix_duration(std::time::Duration::from_secs(
                    self.at as u64,
                ))
                .unwrap(),
                accuracy: None,
                ordering: false,
                nonce: req.nonce,
                tsa: None,
                extensions: None,
            };
            let econtent = EncapsulatedContentInfo {
                econtent_type: oid(TST_INFO),
                econtent: Some(
                    Any::encode_from(&OctetString::new(tst.to_der().unwrap()).unwrap()).unwrap(),
                ),
            };
            let digest_alg = AlgorithmIdentifierOwned {
                oid: oid(SHA256),
                parameters: None,
            };
            let cert = &self.service.1;
            let sid = SignerIdentifier::IssuerAndSerialNumber(IssuerAndSerialNumber {
                issuer: cert.tbs_certificate.issuer.clone(),
                serial_number: cert.tbs_certificate.serial_number.clone(),
            });
            let mut data = SignedDataBuilder::new(&econtent);
            data.add_digest_algorithm(digest_alg.clone()).unwrap();
            for c in [cert, &self.root.1] {
                data.add_certificate(CertificateChoices::Certificate(c.clone()))
                    .unwrap();
            }
            let info =
                SignerInfoBuilder::new(&self.service.0, sid, digest_alg, &econtent, None).unwrap();
            data.add_signer_info::<_, p256::ecdsa::DerSignature>(info)
                .unwrap();
            let token = data.build().unwrap();
            // TimeStampResp: status granted, then the token.
            let status = [0x30, 0x03, 0x02, 0x01, 0x00];
            let token = token.to_der().unwrap();
            let mut body = status.to_vec();
            body.extend(token);
            let mut out = vec![0x30];
            let n = body.len();
            out.extend([0x82, (n >> 8) as u8, n as u8]);
            out.extend(body);
            out
        }
    }

    #[test]
    fn a_reply_is_read_and_checked() {
        let service = FakeService::new(1_800_000_000);
        let signature = b"the signature value";
        let (req, nonce) = request(signature);
        let reply = service.answer(&req);
        let token = token_from_reply(&reply, signature, &nonce).unwrap();
        let ts = check(&token, signature);
        assert_eq!(ts.check, Check::Valid);
        assert_eq!(ts.at, 1_800_000_000);
        assert_eq!(ts.service, "Test Time Service");
        assert!(!ts.known, "our own root isn't a known one");
        assert_eq!(ts.path.fingerprints().len(), 2, "service and root");

        // Not for this signature, or not for this request.
        assert_eq!(
            check(&token, b"another signature").check,
            Check::Broken("It is for a different signature.".into())
        );
        assert!(token_from_reply(&reply, b"another signature", &nonce).is_err());
        assert!(token_from_reply(&reply, signature, &[1, 2, 3]).is_err());
        // Tampered with.
        let mut bad = token.clone();
        let at = bad.len() - 10;
        bad[at] ^= 1;
        assert!(matches!(check(&bad, signature).check, Check::Broken(_)));
        assert!(token_from_reply(b"nonsense", signature, &nonce).is_err());
    }

    #[test]
    fn a_certificate_not_for_timestamps_gives_no_trusted_time() {
        let at = jiff::Timestamp::now().as_second();
        let signature = b"the signature value";
        let (req, nonce) = request(signature);
        let reply = FakeService::impostor(at).answer(&req);
        let err = token_from_reply(&reply, signature, &nonce).unwrap_err();
        assert!(
            err.ends_with("Its service's certificate isn't one for giving timestamps."),
            "{err}"
        );
        // In a signature: it doesn't check out, so it's no trusted time.
        let resp = TimeStampResp::from_der(&reply).unwrap();
        let token = resp.time_stamp_token.unwrap().to_der().unwrap();
        let ts = check(&token, signature);
        assert!(matches!(ts.check, Check::Broken(_)));
        assert!(!ts.known);
    }

    #[test]
    fn times_are_read_with_or_without_fractions() {
        assert_eq!(generalized_time(b"20261202125307Z"), Some(1_796_215_987));
        assert_eq!(
            generalized_time(b"20261202125307.665Z"),
            Some(1_796_215_987)
        );
        assert_eq!(generalized_time(b"20261202125307+0800"), None);
        assert_eq!(generalized_time(b"2026120212"), None);
        // Impossible dates and times are refused, not a crash.
        for bad in [
            &b"20261302125307Z"[..],
            b"20260231125307Z",
            b"20261200125307Z",
            b"20261202245307Z",
            b"20261202126007Z",
            b"99999999999999Z",
        ] {
            assert_eq!(
                generalized_time(bad),
                None,
                "{}",
                String::from_utf8_lossy(bad)
            );
        }
    }

    /// A real reply from DigiCert (`openssl ts -query -data` over "hello\n",
    /// sent to timestamp.digicert.com).
    #[test]
    fn a_real_service_is_recognised() {
        let reply = include_bytes!("testdata/digicert-reply.tsr");
        let resp = TimeStampResp::from_der(reply).unwrap();
        let token = resp.time_stamp_token.unwrap().to_der().unwrap();
        // That request was over the data itself, not a signature: check
        // the data stands in for one.
        let ts = check(&token, b"hello\n");
        assert_eq!(ts.check, Check::Valid, "{ts:?}");
        assert!(ts.known, "DigiCert is a known service");
        assert!(ts.service.starts_with("DigiCert"), "{}", ts.service);
    }
}
