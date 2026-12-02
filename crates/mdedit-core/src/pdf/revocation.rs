//! Has a Digital ID been revoked?
//!
//! An issuer that withdraws a Digital ID (its key was stolen, say) says so
//! two ways: answering questions about it (OCSP), and publishing a list of
//! every one it withdrew (a CRL). Either answer is believed only when the
//! issuer signed it, or for OCSP a responder the issuer named for the job,
//! and only a list that covers the certificate in question counts as
//! saying it wasn't revoked.
//!
//! Answers can be stored in a PDF, in the signature itself (Adobe's signed
//! revocation attribute) or in the document's security store (`/DSS`), so
//! a signature can be checked later without asking anyone. Asking online is
//! [`check_online`], which takes the way to fetch: this crate makes no
//! network calls of its own.

use der::asn1::ObjectIdentifier as Oid;
use der::{Any, Decode as _, Encode as _};
use x509_cert::Certificate;
use x509_cert::crl::CertificateList;
use x509_cert::ext::pkix::crl::dp::IssuingDistributionPoint;
use x509_cert::ext::pkix::name::{DistributionPointName, GeneralName};
use x509_cert::ext::pkix::{AuthorityInfoAccessSyntax, CrlDistributionPoints, CrlReason};
use x509_ocsp::{BasicOcspResponse, CertId, CertStatus, OcspRequest, OcspResponse};

use super::trust::{Hash, extended_uses, is_issuer, key_signed, signed_by, valid_at};

/// What is known about whether a signer's Digital ID, or an issuer above
/// it, was revoked.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Revocation {
    /// Nothing says either way.
    #[default]
    NotChecked,
    /// Shown not revoked as of `as_of` (seconds since 1970; `shown` for
    /// people), by an answer stored in the document or got `online`.
    Good {
        as_of: i64,
        shown: String,
        online: bool,
    },
    /// Revoked at `at`.
    Revoked {
        at: i64,
        shown: String,
        whose: Whose,
        reason: Option<&'static str>,
        online: bool,
    },
    /// Asked, but no answer could be had or believed: why.
    Unknown(String),
}

/// Which certificate was revoked.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Whose {
    /// The signer's own Digital ID.
    Signer,
    /// An issuer's, by name.
    Issuer(String),
}

impl Revocation {
    /// Why it makes a signature bad, unless it was signed before.
    pub fn problem(&self) -> Option<String> {
        let Revocation::Revoked {
            shown,
            whose,
            reason,
            ..
        } = self
        else {
            return None;
        };
        let why = reason.map(|r| format!(" ({r})")).unwrap_or_default();
        Some(match whose {
            Whose::Signer => format!("Its Digital ID was revoked on {shown}{why}."),
            Whose::Issuer(name) => {
                format!("The issuer of its Digital ID, {name}, was revoked on {shown}{why}.")
            }
        })
    }
}

const OCSP_SIGNING: &str = "1.3.6.1.5.5.7.3.9";
const AIA: &str = "1.3.6.1.5.5.7.1.1";
const OCSP_ACCESS: &str = "1.3.6.1.5.5.7.48.1";
const CA_ISSUERS: &str = "1.3.6.1.5.5.7.48.2";
const CRL_POINTS: &str = "2.5.29.31";
const ISSUING_POINT: &str = "2.5.29.28";
const DELTA_CRL: &str = "2.5.29.27";
const CRL_NUMBER: &str = "2.5.29.20";
const AUTHORITY_KEY: &str = "2.5.29.35";
const REASON_CODE: &str = "2.5.29.21";
const INVALIDITY_DATE: &str = "2.5.29.24";
/// Adobe's revocation attribute, signed with the signature.
pub(super) const ARCHIVAL: &str = "1.2.840.113583.1.1.8";
const OCSP_BASIC: &str = "1.3.6.1.5.5.7.48.1.1";
const SHA1: &str = "1.3.14.3.2.26";

/// Clocks differ: this much either way is allowed.
const SKEW: i64 = 5 * 60;
/// An answer got online without a "next update" must be at least this
/// recent, or it could be an old one replayed.
const OCSP_FRESH: i64 = 4 * 24 * 3600;
const CRL_FRESH: i64 = 7 * 24 * 3600;
/// The most answers or certificates kept from one source.
const MAX_ITEMS: usize = 64;
/// How many issuers up the chain are fetched when a signature didn't
/// include them.
const MAX_FETCHED_ISSUERS: usize = 4;

fn oid(s: &str) -> Oid {
    Oid::new_unwrap(s)
}

fn secs(t: x509_cert::time::Time) -> i64 {
    t.to_unix_duration().as_secs() as i64
}

fn gsecs(t: &x509_ocsp::OcspGeneralizedTime) -> i64 {
    t.0.to_unix_duration().as_secs() as i64
}

/// A time for people, as `YYYY-MM-DD HH:MM UTC`.
fn shown(at: i64) -> String {
    jiff::Timestamp::from_second(at)
        .map(|t| t.strftime("%Y-%m-%d %H:%M UTC").to_string())
        .unwrap_or_else(|_| "an unreadable date".into())
}

fn reason_text(r: CrlReason) -> Option<&'static str> {
    Some(match r {
        CrlReason::KeyCompromise => "its key was compromised",
        CrlReason::CaCompromise => "its issuer's key was compromised",
        CrlReason::AffiliationChanged => "its owner's role changed",
        CrlReason::Superseded => "it was replaced",
        CrlReason::CessationOfOperation => "it is no longer used",
        CrlReason::CertificateHold => "it is suspended",
        CrlReason::PrivilegeWithdrawn => "it was withdrawn",
        CrlReason::AaCompromise => "its authority was compromised",
        CrlReason::Unspecified | CrlReason::RemoveFromCRL => return None,
    })
}

/// Revocation answers and certificates, from wherever they came: each kept
/// as read, for storing in a document again.
#[derive(Clone, Debug, Default)]
pub struct Evidence {
    ocsps: Vec<(Vec<u8>, BasicOcspResponse)>,
    crls: Vec<(Vec<u8>, CertificateList)>,
    certs: Vec<(Vec<u8>, Certificate)>,
}

impl Evidence {
    /// An OCSP answer: a whole response, or its signed part alone (as
    /// documents store them both ways). False if it isn't one that says
    /// anything.
    pub(super) fn add_ocsp(&mut self, der: &[u8]) -> bool {
        if self.ocsps.len() >= MAX_ITEMS {
            return false;
        }
        let basic = match OcspResponse::from_der(der) {
            Ok(r) => {
                let bytes = r
                    .response_bytes
                    .filter(|b| b.response_type == oid(OCSP_BASIC));
                let Some(b) = bytes else { return false };
                match BasicOcspResponse::from_der(b.response.as_bytes()) {
                    Ok(basic) => basic,
                    Err(_) => return false,
                }
            }
            Err(_) => match BasicOcspResponse::from_der(der) {
                Ok(basic) => basic,
                Err(_) => return false,
            },
        };
        if self.ocsps.iter().any(|(d, _)| d == der) {
            return true;
        }
        self.ocsps.push((der.to_vec(), basic));
        true
    }

    pub(super) fn add_crl(&mut self, der: &[u8]) -> bool {
        if self.crls.len() >= MAX_ITEMS {
            return false;
        }
        let Ok(crl) = CertificateList::from_der(der) else {
            return false;
        };
        if !self.crls.iter().any(|(d, _)| d == der) {
            self.crls.push((der.to_vec(), crl));
        }
        true
    }

    pub(super) fn add_cert(&mut self, der: &[u8]) -> bool {
        if self.certs.len() >= MAX_ITEMS {
            return false;
        }
        let Ok(cert) = Certificate::from_der(der) else {
            return false;
        };
        if !self.certs.iter().any(|(d, _)| d == der) {
            self.certs.push((der.to_vec(), cert));
        }
        true
    }

    /// Adobe's revocation attribute's value (DER).
    pub(super) fn add_archival(&mut self, der: &[u8]) {
        let Ok(a) = Archival::from_der(der) else {
            return;
        };
        for c in a.crl.iter().flatten() {
            if let Ok(d) = c.to_der() {
                self.add_crl(&d);
            }
        }
        for o in a.ocsp.iter().flatten() {
            if let Ok(d) = o.to_der() {
                self.add_ocsp(&d);
            }
        }
    }

    pub(super) fn extend(&mut self, other: &Evidence) {
        for (d, _) in &other.ocsps {
            self.add_ocsp(d);
        }
        for (d, _) in &other.crls {
            self.add_crl(d);
        }
        for (d, _) in &other.certs {
            self.add_cert(d);
        }
    }

    pub fn is_empty(&self) -> bool {
        self.ocsps.is_empty() && self.crls.is_empty() && self.certs.is_empty()
    }

    /// The OCSP answers, CRLs and certificates, as read (DER).
    pub fn ocsps(&self) -> impl Iterator<Item = &[u8]> {
        self.ocsps.iter().map(|(d, _)| d.as_slice())
    }

    pub fn crls(&self) -> impl Iterator<Item = &[u8]> {
        self.crls.iter().map(|(d, _)| d.as_slice())
    }

    pub fn certificates(&self) -> impl Iterator<Item = &[u8]> {
        self.certs.iter().map(|(d, _)| d.as_slice())
    }

    fn cert_pool(&self) -> Vec<Certificate> {
        self.certs.iter().map(|(_, c)| c.clone()).collect()
    }
}

/// Adobe's `RevocationInfoArchival`.
#[derive(der::Sequence)]
struct Archival {
    #[asn1(context_specific = "0", tag_mode = "EXPLICIT", optional = "true")]
    crl: Option<Vec<Any>>,
    #[asn1(context_specific = "1", tag_mode = "EXPLICIT", optional = "true")]
    ocsp: Option<Vec<Any>>,
    #[asn1(context_specific = "2", tag_mode = "EXPLICIT", optional = "true")]
    other: Option<Any>,
}

/// What one answer says about one certificate.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Answer {
    Good { this_update: i64 },
    Revoked { at: i64, reason: Option<CrlReason> },
}

/// Is `id` about `cert`, issued by `issuer`?
fn names(id: &CertId, cert: &Certificate, issuer: &Certificate) -> bool {
    let Some(hash) = Hash::from_oid(&id.hash_algorithm.oid) else {
        return false;
    };
    let Ok(name) = issuer.tbs_certificate.subject.to_der() else {
        return false;
    };
    let key = issuer
        .tbs_certificate
        .subject_public_key_info
        .subject_public_key
        .raw_bytes();
    id.serial_number == cert.tbs_certificate.serial_number
        && id.issuer_name_hash.as_bytes() == hash.digest(&[&name])
        && id.issuer_key_hash.as_bytes() == hash.digest(&[key])
}

/// May `responder` answer for certificates `issuer` issued, at `at`?
fn responder_for(responder: &Certificate, issuer: &Certificate, at: i64) -> bool {
    responder.tbs_certificate.issuer == issuer.tbs_certificate.subject
        && signed_by(responder, &issuer.tbs_certificate.subject_public_key_info)
        && extended_uses(responder).is_some_and(|(_, u)| u.contains(&oid(OCSP_SIGNING)))
        && valid_at(responder, at)
}

/// Is an answer from `this_update` to `next_update` current at `now`?
fn current(this_update: i64, next_update: Option<i64>, now: i64, fresh: i64) -> bool {
    this_update <= now + SKEW && next_update.map_or(this_update >= now - fresh, |n| n >= now - SKEW)
}

/// What a signed OCSP answer says about `cert`, if it is about it and
/// signed by its issuer or a responder for it. With `now`, only a current
/// answer counts.
fn ocsp_answer(
    basic: &BasicOcspResponse,
    cert: &Certificate,
    issuer: &Certificate,
    now: Option<i64>,
) -> Option<Answer> {
    let single = basic
        .tbs_response_data
        .responses
        .iter()
        .find(|r| names(&r.cert_id, cert, issuer))?;
    let tbs = basic.tbs_response_data.to_der().ok()?;
    let alg = &basic.signature_algorithm.oid;
    let sig = basic.signature.as_bytes()?;
    let produced = gsecs(&basic.tbs_response_data.produced_at);
    let by_issuer = key_signed(
        &issuer.tbs_certificate.subject_public_key_info,
        alg,
        &tbs,
        sig,
    );
    let by_responder = || {
        basic.certs.iter().flatten().any(|r| {
            responder_for(r, issuer, produced)
                && key_signed(&r.tbs_certificate.subject_public_key_info, alg, &tbs, sig)
        })
    };
    if !by_issuer && !by_responder() {
        return None;
    }
    let this_update = gsecs(&single.this_update);
    let next_update = single.next_update.as_ref().map(gsecs);
    if let Some(now) = now
        && !current(this_update, next_update, now, OCSP_FRESH)
    {
        return None;
    }
    match &single.cert_status {
        CertStatus::Good(_) => Some(Answer::Good { this_update }),
        CertStatus::Revoked(info) => Some(Answer::Revoked {
            at: gsecs(&info.revocation_time),
            reason: info.revocation_reason,
        }),
        CertStatus::Unknown(_) => None,
    }
}

/// The URIs among `names`.
fn uris(names: &[GeneralName]) -> impl Iterator<Item = &str> {
    names.iter().filter_map(|n| match n {
        GeneralName::UniformResourceIdentifier(u) => Some(u.as_str()),
        _ => None,
    })
}

/// Does `crl` cover `cert`: every revocation of it, whatever the reason?
/// Not a partial list, a list of changes, or one for other certificates.
fn covers(crl: &CertificateList, cert: &Certificate) -> bool {
    for ext in crl.tbs_cert_list.crl_extensions.iter().flatten() {
        let id = ext.extn_id.to_string();
        match id.as_str() {
            ISSUING_POINT => {
                let Ok(idp) = IssuingDistributionPoint::from_der(ext.extn_value.as_bytes()) else {
                    return false;
                };
                if idp.indirect_crl
                    || idp.only_some_reasons.is_some()
                    || idp.only_contains_attribute_certs
                    || (idp.only_contains_user_certs && is_issuer(cert))
                    || (idp.only_contains_ca_certs && !is_issuer(cert))
                {
                    return false;
                }
                // A list for one part of what the issuer issued: it must
                // be the part the certificate names.
                if let Some(DistributionPointName::FullName(names)) = &idp.distribution_point {
                    let wanted: Vec<String> = crl_urls(cert);
                    if !uris(names).any(|u| wanted.iter().any(|w| w == u)) {
                        return false;
                    }
                }
            }
            DELTA_CRL => return false,
            CRL_NUMBER | AUTHORITY_KEY => {}
            _ if ext.critical => return false,
            _ => {}
        }
    }
    true
}

/// What a signed CRL says about `cert`, if it covers it and its issuer
/// signed it. With `now`, only a current list counts.
fn crl_answer(
    crl: &CertificateList,
    cert: &Certificate,
    issuer: &Certificate,
    now: Option<i64>,
) -> Option<Answer> {
    let tbs = &crl.tbs_cert_list;
    if tbs.issuer != cert.tbs_certificate.issuer || tbs.issuer != issuer.tbs_certificate.subject {
        return None;
    }
    let data = tbs.to_der().ok()?;
    let sig = crl.signature.as_bytes()?;
    let key = &issuer.tbs_certificate.subject_public_key_info;
    if !key_signed(key, &crl.signature_algorithm.oid, &data, sig) || !covers(crl, cert) {
        return None;
    }
    let this_update = secs(tbs.this_update);
    if let Some(now) = now
        && !current(this_update, tbs.next_update.map(secs), now, CRL_FRESH)
    {
        return None;
    }
    let serial = &cert.tbs_certificate.serial_number;
    let Some(entry) = tbs
        .revoked_certificates
        .iter()
        .flatten()
        .find(|r| &r.serial_number == serial)
    else {
        return Some(Answer::Good { this_update });
    };
    let mut reason = None;
    for ext in entry.crl_entry_extensions.iter().flatten() {
        match ext.extn_id.to_string().as_str() {
            REASON_CODE => reason = CrlReason::from_der(ext.extn_value.as_bytes()).ok(),
            INVALIDITY_DATE => {}
            // Another issuer's entry (an indirect list), or something not
            // understood that matters.
            _ if ext.critical => return None,
            _ => {}
        }
    }
    if reason == Some(CrlReason::RemoveFromCRL) {
        return Some(Answer::Good { this_update });
    }
    Some(Answer::Revoked {
        at: secs(entry.revocation_date),
        reason,
    })
}

/// Everything `evidence` says about `cert`: a revocation if any says so,
/// else the latest answer that it wasn't.
fn answer_for(
    evidence: &Evidence,
    cert: &Certificate,
    issuer: &Certificate,
    now: Option<i64>,
) -> Option<Answer> {
    let answers = evidence
        .ocsps
        .iter()
        .filter_map(|(_, b)| ocsp_answer(b, cert, issuer, now))
        .chain(
            evidence
                .crls
                .iter()
                .filter_map(|(_, c)| crl_answer(c, cert, issuer, now)),
        );
    let mut best: Option<Answer> = None;
    for a in answers {
        best = Some(match (best, a) {
            (Some(Answer::Revoked { at: x, reason }), Answer::Revoked { at: y, .. }) if x <= y => {
                Answer::Revoked { at: x, reason }
            }
            (_, r @ Answer::Revoked { .. }) => r,
            (Some(r @ Answer::Revoked { .. }), _) => r,
            (Some(Answer::Good { this_update: x }), Answer::Good { this_update: y }) => {
                Answer::Good {
                    this_update: x.max(y),
                }
            }
            (None, g) => g,
        });
    }
    best
}

fn self_issued(cert: &Certificate) -> bool {
    cert.tbs_certificate.subject == cert.tbs_certificate.issuer
}

/// The issuer of `cert` among `pool`: named so, and shown to have signed it.
fn issuer_in<'c>(cert: &Certificate, pool: &'c [Certificate]) -> Option<&'c Certificate> {
    pool.iter().find(|c| {
        c.tbs_certificate.subject == cert.tbs_certificate.issuer
            && signed_by(cert, &c.tbs_certificate.subject_public_key_info)
    })
}

/// What `evidence` says about a signer's certificate and the issuers above
/// it (`chain`, the signer's first; more issuers may be in `pool`). With
/// `now`, only current answers count, as for one got online.
pub(super) fn judge(
    chain: &[Certificate],
    pool: &[Certificate],
    evidence: &Evidence,
    now: Option<i64>,
) -> Revocation {
    let mut all: Vec<Certificate> = chain.to_vec();
    all.extend(pool.iter().cloned());
    all.extend(evidence.cert_pool());
    let mut leaf = None;
    for (i, cert) in chain.iter().enumerate() {
        if self_issued(cert) {
            break;
        }
        let Some(issuer) = issuer_in(cert, &all) else {
            break;
        };
        let answer = answer_for(evidence, cert, issuer, now);
        if let Some(Answer::Revoked { at, reason }) = answer {
            return Revocation::Revoked {
                at,
                shown: shown(at),
                whose: if i == 0 {
                    Whose::Signer
                } else {
                    Whose::Issuer(super::signature::describe(cert).name)
                },
                reason: reason.and_then(reason_text),
                online: now.is_some(),
            };
        }
        if i == 0 {
            leaf = answer;
        }
    }
    match leaf {
        Some(Answer::Good { this_update }) => Revocation::Good {
            as_of: this_update,
            shown: shown(this_update),
            online: now.is_some(),
        },
        _ => Revocation::NotChecked,
    }
}

/// Something to fetch from the network.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Request {
    Get(String),
    Post {
        url: String,
        content_type: &'static str,
        body: Vec<u8>,
    },
}

impl Request {
    pub fn url(&self) -> &str {
        match self {
            Request::Get(u) | Request::Post { url: u, .. } => u,
        }
    }
}

/// How to fetch: the answer's body, or why there is none.
pub type Fetch<'a> = &'a dyn Fn(&Request) -> Result<Vec<u8>, String>;

/// The URLs in a certificate's authority information of kind `method`.
fn access_urls(cert: &Certificate, method: &str) -> Vec<String> {
    let Some(ext) = cert
        .tbs_certificate
        .extensions
        .iter()
        .flatten()
        .find(|e| e.extn_id == oid(AIA))
    else {
        return Vec::new();
    };
    let Ok(aia) = AuthorityInfoAccessSyntax::from_der(ext.extn_value.as_bytes()) else {
        return Vec::new();
    };
    aia.0
        .iter()
        .filter(|a| a.access_method == oid(method))
        .filter_map(|a| match &a.access_location {
            GeneralName::UniformResourceIdentifier(u) => Some(u.to_string()),
            _ => None,
        })
        .collect()
}

/// Where a certificate's issuer publishes its revocation list.
fn crl_urls(cert: &Certificate) -> Vec<String> {
    let Some(ext) = cert
        .tbs_certificate
        .extensions
        .iter()
        .flatten()
        .find(|e| e.extn_id == oid(CRL_POINTS))
    else {
        return Vec::new();
    };
    let Ok(points) = CrlDistributionPoints::from_der(ext.extn_value.as_bytes()) else {
        return Vec::new();
    };
    points
        .0
        .iter()
        // A point for some reasons only, or kept by someone else, isn't
        // the whole list.
        .filter(|p| p.reasons.is_none() && p.crl_issuer.is_none())
        .filter_map(|p| match &p.distribution_point {
            Some(DistributionPointName::FullName(names)) => Some(names),
            _ => None,
        })
        .flat_map(|names| uris(names).map(str::to_string).collect::<Vec<_>>())
        .collect()
}

/// Can it be fetched? Plain web addresses only, for now.
fn fetchable(url: &str) -> bool {
    url.starts_with("http://")
}

/// An OCSP question about `cert`, issued by `issuer`.
fn ocsp_request(cert: &Certificate, issuer: &Certificate) -> Option<Vec<u8>> {
    let hash = Hash::from_oid(&oid(SHA1))?;
    let name = issuer.tbs_certificate.subject.to_der().ok()?;
    let key = issuer
        .tbs_certificate
        .subject_public_key_info
        .subject_public_key
        .raw_bytes();
    let id = CertId {
        hash_algorithm: x509_cert::spki::AlgorithmIdentifierOwned {
            oid: oid(SHA1),
            parameters: Some(der::asn1::Null.into()),
        },
        issuer_name_hash: der::asn1::OctetString::new(hash.digest(&[&name])).ok()?,
        issuer_key_hash: der::asn1::OctetString::new(hash.digest(&[key])).ok()?,
        serial_number: cert.tbs_certificate.serial_number.clone(),
    };
    OcspRequest {
        tbs_request: x509_ocsp::TbsRequest {
            version: Default::default(),
            requestor_name: None,
            request_list: vec![x509_ocsp::Request {
                req_cert: id,
                single_request_extensions: None,
            }],
            request_extensions: None,
        },
        optional_signature: None,
    }
    .to_der()
    .ok()
}

/// Certificates from an issuer's "where to get my certificate" answer: one
/// certificate (DER or PEM), or a bundle of them (PKCS #7).
fn certificates_in(data: &[u8]) -> Vec<Certificate> {
    use der::DecodePem as _;
    if let Ok(c) = Certificate::from_der(data).or_else(|_| Certificate::from_pem(data)) {
        return vec![c];
    }
    let Ok(info) = cms::content_info::ContentInfo::from_der(data) else {
        return Vec::new();
    };
    let Ok(signed) = info.content.decode_as::<cms::signed_data::SignedData>() else {
        return Vec::new();
    };
    signed
        .certificates
        .iter()
        .flat_map(|set| set.0.iter())
        .filter_map(|c| match c {
            cms::cert::CertificateChoices::Certificate(c) => Some(c.clone()),
            _ => None,
        })
        .take(MAX_ITEMS)
        .collect()
}

/// The host of a URL, for messages.
fn host(url: &str) -> &str {
    let rest = url.split_once("://").map_or(url, |(_, r)| r);
    rest.split(['/', '?', '#']).next().unwrap_or(rest)
}

/// What came of asking online: the answer, and what was gathered to give
/// it (for storing in the document, so it can be checked later without
/// asking).
#[derive(Clone, Debug)]
pub struct OnlineCheck {
    pub revocation: Revocation,
    pub evidence: Evidence,
}

/// Ask the issuers online whether the signer's certificate (the first of
/// `chain`) or any issuer above it was revoked, at `now` (seconds since
/// 1970). Issuers the signature didn't include are fetched from where
/// their certificates say. OCSP is asked first; the revocation list is the
/// fallback.
pub(super) fn check_online(chain: &[Certificate], fetch: Fetch<'_>, now: i64) -> OnlineCheck {
    let unknown = |why: String| OnlineCheck {
        revocation: Revocation::Unknown(why),
        evidence: Evidence::default(),
    };
    let Some(signer) = chain.first() else {
        return unknown("Its certificate can't be read.".into());
    };
    if self_issued(signer) {
        return unknown(
            "Its Digital ID was made by its owner, so there is no issuer to ask.".into(),
        );
    }
    let mut evidence = Evidence::default();
    let mut chain = chain.to_vec();
    // Complete the chain from the issuers' own addresses.
    for _ in 0..MAX_FETCHED_ISSUERS {
        let top = chain.last().expect("not empty");
        if self_issued(top) || issuer_in(top, &chain).is_some() {
            break;
        }
        let found = access_urls(top, CA_ISSUERS)
            .into_iter()
            .filter(|u| fetchable(u))
            .filter_map(|u| fetch(&Request::Get(u)).ok())
            .flat_map(|data| certificates_in(&data))
            .find(|c| issuer_in(top, std::slice::from_ref(c)).is_some());
        match found {
            Some(c) => {
                if let Ok(d) = c.to_der() {
                    evidence.add_cert(&d);
                }
                chain.push(c);
            }
            None => break,
        }
    }
    let mut problem = None;
    for (i, cert) in chain.iter().enumerate() {
        if self_issued(cert) {
            break;
        }
        let Some(issuer) = issuer_in(cert, &chain).cloned() else {
            if i == 0 {
                problem = Some(
                    "Its issuer's certificate isn't in the signature, and couldn't be got."
                        .to_string(),
                );
            }
            break;
        };
        let mut answered = false;
        let mut tried = Vec::new();
        for url in access_urls(cert, OCSP_ACCESS) {
            if !fetchable(&url) {
                tried.push(format!("{} needs a secure connection", host(&url)));
                continue;
            }
            let Some(body) = ocsp_request(cert, &issuer) else {
                continue;
            };
            let request = Request::Post {
                url: url.clone(),
                content_type: "application/ocsp-request",
                body,
            };
            match fetch(&request) {
                Ok(reply) => {
                    let mut one = Evidence::default();
                    if one.add_ocsp(&reply)
                        && let Some((_, basic)) = one.ocsps.first()
                        && ocsp_answer(basic, cert, &issuer, Some(now)).is_some()
                    {
                        evidence.extend(&one);
                        answered = true;
                        break;
                    }
                    tried.push(format!("{} gave no answer that checks out", host(&url)));
                }
                Err(e) => tried.push(e),
            }
        }
        if !answered {
            for url in crl_urls(cert) {
                if !fetchable(&url) {
                    tried.push(format!("{} needs a secure connection", host(&url)));
                    continue;
                }
                match fetch(&Request::Get(url.clone())) {
                    Ok(data) => {
                        let mut one = Evidence::default();
                        if one.add_crl(&data)
                            && let Some((_, crl)) = one.crls.first()
                            && crl_answer(crl, cert, &issuer, Some(now)).is_some()
                        {
                            evidence.extend(&one);
                            answered = true;
                            break;
                        }
                        tried.push(format!(
                            "the revocation list at {} doesn't check out",
                            host(&url)
                        ));
                    }
                    Err(e) => tried.push(e),
                }
            }
        }
        if !answered && i == 0 {
            problem = Some(if tried.is_empty() {
                "Its issuer gives no way to ask online.".to_string()
            } else {
                format!("No answer could be had: {}.", tried.join("; "))
            });
        }
    }
    let revocation = match judge(&chain, &[], &evidence, Some(now)) {
        Revocation::NotChecked => Revocation::Unknown(
            problem.unwrap_or_else(|| "No answer could be had from its issuer.".into()),
        ),
        r => r,
    };
    OnlineCheck {
        revocation,
        evidence,
    }
}

/// [`check_online`] for certificates as DER, the one in question first:
/// for checking a timestamp service's certificate, say.
pub fn check_certificates_online(chain: &[Vec<u8>], fetch: Fetch<'_>, now: i64) -> OnlineCheck {
    let chain: Vec<Certificate> = chain
        .iter()
        .map_while(|d| Certificate::from_der(d).ok())
        .collect();
    check_online(&chain, fetch, now)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::pdf::trust::tests::cert;
    use der::asn1::{GeneralizedTime, Ia5String};
    use p256::ecdsa::SigningKey;
    use std::str::FromStr as _;
    use std::time::Duration;
    use x509_cert::builder::{Builder as _, CertificateBuilder, Profile};
    use x509_cert::ext::pkix::AccessDescription;
    use x509_cert::ext::pkix::crl::dp::DistributionPoint;
    use x509_cert::name::Name;
    use x509_cert::serial_number::SerialNumber;
    use x509_cert::spki::SubjectPublicKeyInfoOwned;
    use x509_cert::time::{Time, Validity};
    use x509_ocsp::builder::OcspResponseBuilder;
    use x509_ocsp::{OcspGeneralizedTime, ResponderId, RevokedInfo, SingleResponse};

    pub(crate) type Keyed = (SigningKey, Certificate);

    pub(crate) fn now() -> i64 {
        jiff::Timestamp::now().as_second()
    }

    fn gtime(at: i64) -> OcspGeneralizedTime {
        OcspGeneralizedTime(
            GeneralizedTime::from_unix_duration(Duration::from_secs(at as u64)).unwrap(),
        )
    }

    fn time(at: i64) -> Time {
        Time::GeneralTime(
            GeneralizedTime::from_unix_duration(Duration::from_secs(at as u64)).unwrap(),
        )
    }

    /// A Digital ID from `issuer` that says where to ask about it.
    pub(crate) fn person(
        name: &str,
        issuer: &Keyed,
        serial: u8,
        ocsp: Option<&str>,
        crl: Option<&str>,
        ca_issuers: Option<&str>,
    ) -> Keyed {
        let key = SigningKey::random(&mut rand_core::OsRng);
        let spki = SubjectPublicKeyInfoOwned::from_key(*key.verifying_key()).unwrap();
        let profile = Profile::Leaf {
            issuer: issuer.1.tbs_certificate.subject.clone(),
            enable_key_agreement: false,
            enable_key_encipherment: false,
        };
        let validity = Validity::from_now(Duration::from_secs(3600 * 24 * 365 * 5)).unwrap();
        let subject = Name::from_str(&format!("CN={name}")).unwrap();
        let mut b = CertificateBuilder::new(
            profile,
            SerialNumber::new(&[0x10, serial]).unwrap(),
            validity,
            subject,
            spki,
            &issuer.0,
        )
        .unwrap();
        let uri = |u: &str| GeneralName::UniformResourceIdentifier(Ia5String::new(u).unwrap());
        let mut access = Vec::new();
        if let Some(u) = ocsp {
            access.push(AccessDescription {
                access_method: oid(OCSP_ACCESS),
                access_location: uri(u),
            });
        }
        if let Some(u) = ca_issuers {
            access.push(AccessDescription {
                access_method: oid(CA_ISSUERS),
                access_location: uri(u),
            });
        }
        if !access.is_empty() {
            b.add_extension(&AuthorityInfoAccessSyntax(access)).unwrap();
        }
        if let Some(u) = crl {
            b.add_extension(&CrlDistributionPoints(vec![DistributionPoint {
                distribution_point: Some(DistributionPointName::FullName(vec![uri(u)])),
                reasons: None,
                crl_issuer: None,
            }]))
            .unwrap();
        }
        (key, b.build::<p256::ecdsa::DerSignature>().unwrap())
    }

    /// An OCSP answer about `cert` from `signer` (the issuer, or a
    /// responder), with `extra` certificates.
    pub(crate) fn ocsp(
        cert: &Certificate,
        issuer: &Certificate,
        signer: &SigningKey,
        status: CertStatus,
        this_update: i64,
        next_update: Option<i64>,
        extra: Option<Vec<Certificate>>,
    ) -> Vec<u8> {
        use sha1::Sha1;
        let id = CertId::from_cert::<Sha1>(issuer, cert).unwrap();
        let mut single = SingleResponse::new(id, status, gtime(this_update));
        if let Some(n) = next_update {
            single = single.with_next_update(gtime(n));
        }
        let mut signer = signer.clone();
        OcspResponseBuilder::new(ResponderId::ByName(issuer.tbs_certificate.subject.clone()))
            .with_single_response(single)
            .sign::<_, p256::ecdsa::DerSignature>(&mut signer, extra, gtime(this_update))
            .unwrap()
            .to_der()
            .unwrap()
    }

    /// A revocation list from `issuer` naming `revoked` (serial, when,
    /// reason).
    pub(crate) fn crl(
        issuer: &Keyed,
        revoked: &[(&Certificate, i64, Option<CrlReason>)],
        this_update: i64,
        next_update: Option<i64>,
        extensions: Option<Vec<x509_cert::ext::Extension>>,
    ) -> Vec<u8> {
        use p256::ecdsa::signature::Signer as _;
        let alg = x509_cert::spki::AlgorithmIdentifierOwned {
            oid: oid("1.2.840.10045.4.3.2"),
            parameters: None,
        };
        let entries: Vec<x509_cert::crl::RevokedCert> = revoked
            .iter()
            .map(|(c, at, reason)| x509_cert::crl::RevokedCert {
                serial_number: c.tbs_certificate.serial_number.clone(),
                revocation_date: time(*at),
                crl_entry_extensions: reason.map(|r| {
                    vec![x509_cert::ext::Extension {
                        extn_id: oid(REASON_CODE),
                        critical: false,
                        extn_value: der::asn1::OctetString::new(r.to_der().unwrap()).unwrap(),
                    }]
                }),
            })
            .collect();
        let tbs = x509_cert::crl::TbsCertList {
            version: x509_cert::Version::V2,
            signature: alg.clone(),
            issuer: issuer.1.tbs_certificate.subject.clone(),
            this_update: time(this_update),
            next_update: next_update.map(time),
            revoked_certificates: (!entries.is_empty()).then_some(entries),
            crl_extensions: extensions,
        };
        let sig: p256::ecdsa::DerSignature = issuer.0.sign(&tbs.to_der().unwrap());
        CertificateList {
            tbs_cert_list: tbs,
            signature_algorithm: alg,
            signature: der::asn1::BitString::from_bytes(sig.as_bytes()).unwrap(),
        }
        .to_der()
        .unwrap()
    }

    fn revoked(at: i64, reason: Option<CrlReason>) -> CertStatus {
        CertStatus::Revoked(RevokedInfo {
            revocation_time: gtime(at),
            revocation_reason: reason,
        })
    }

    fn with(ocsps: &[Vec<u8>], crls: &[Vec<u8>]) -> Evidence {
        let mut e = Evidence::default();
        for o in ocsps {
            assert!(e.add_ocsp(o));
        }
        for c in crls {
            assert!(e.add_crl(c));
        }
        e
    }

    #[test]
    fn an_ocsp_answer_counts_only_from_the_issuer_or_its_responder() {
        let ca = cert("Issuer CA", true, None);
        let alice = person("Alice", &ca, 1, None, None, None);
        let t = now() - 3600;
        let chain = [alice.1.clone(), ca.1.clone()];
        let good = ocsp(&alice.1, &ca.1, &ca.0, CertStatus::good(), t, None, None);
        assert!(matches!(
            judge(&chain, &[], &with(&[good], &[]), None),
            Revocation::Good { online: false, .. }
        ));
        let gone = ocsp(
            &alice.1,
            &ca.1,
            &ca.0,
            revoked(t - 60, Some(CrlReason::KeyCompromise)),
            t,
            None,
            None,
        );
        let r = judge(&chain, &[], &with(&[gone], &[]), None);
        assert!(
            matches!(&r, Revocation::Revoked { whose: Whose::Signer, reason: Some(_), at, .. } if *at == t - 60),
            "{r:?}"
        );
        assert!(
            r.problem().unwrap().contains("key was compromised"),
            "{r:?}"
        );

        // Someone else saying it was revoked (or not) says nothing.
        let stranger = cert("Stranger", true, None);
        let forged = ocsp(
            &alice.1,
            &ca.1,
            &stranger.0,
            revoked(t, None),
            t,
            None,
            None,
        );
        assert_eq!(
            judge(&chain, &[], &with(&[forged], &[]), None),
            Revocation::NotChecked
        );

        // A responder the issuer named for the job may answer; one it
        // merely issued may not.
        let responder = |for_ocsp: bool| {
            let key = SigningKey::random(&mut rand_core::OsRng);
            let spki = SubjectPublicKeyInfoOwned::from_key(*key.verifying_key()).unwrap();
            let profile = Profile::Leaf {
                issuer: ca.1.tbs_certificate.subject.clone(),
                enable_key_agreement: false,
                enable_key_encipherment: false,
            };
            let mut b = CertificateBuilder::new(
                profile,
                SerialNumber::new(&[0x20]).unwrap(),
                Validity::from_now(Duration::from_secs(3600 * 24 * 365)).unwrap(),
                Name::from_str("CN=Responder").unwrap(),
                spki,
                &ca.0,
            )
            .unwrap();
            if for_ocsp {
                b.add_extension(&x509_cert::ext::pkix::ExtendedKeyUsage(vec![oid(
                    OCSP_SIGNING,
                )]))
                .unwrap();
            }
            (key, b.build::<p256::ecdsa::DerSignature>().unwrap())
        };
        // (Answering now: a responder answers only while it is valid.)
        let r = responder(true);
        let by_responder = ocsp(
            &alice.1,
            &ca.1,
            &r.0,
            CertStatus::good(),
            now(),
            None,
            Some(vec![r.1.clone()]),
        );
        assert!(matches!(
            judge(&chain, &[], &with(&[by_responder], &[]), None),
            Revocation::Good { .. }
        ));
        let r = responder(false);
        let not_one = ocsp(
            &alice.1,
            &ca.1,
            &r.0,
            CertStatus::good(),
            now(),
            None,
            Some(vec![r.1]),
        );
        assert_eq!(
            judge(&chain, &[], &with(&[not_one], &[]), None),
            Revocation::NotChecked
        );

        // An answer about someone else.
        let bob = person("Bob", &ca, 2, None, None, None);
        let about_bob = ocsp(&bob.1, &ca.1, &ca.0, revoked(t, None), t, None, None);
        assert_eq!(
            judge(&chain, &[], &with(&[about_bob], &[]), None),
            Revocation::NotChecked
        );
    }

    #[test]
    fn an_old_answer_got_online_counts_for_nothing() {
        let ca = cert("Issuer CA", true, None);
        let alice = person("Alice", &ca, 1, None, None, None);
        let chain = [alice.1.clone(), ca.1.clone()];
        let n = now();
        let week = 7 * 24 * 3600;
        // Replayed from before it was revoked.
        let old = ocsp(
            &alice.1,
            &ca.1,
            &ca.0,
            CertStatus::good(),
            n - 2 * week,
            Some(n - week),
            None,
        );
        assert_eq!(
            judge(&chain, &[], &with(std::slice::from_ref(&old), &[]), Some(n)),
            Revocation::NotChecked
        );
        // Stored in a document, it still says how things stood then.
        assert!(matches!(
            judge(&chain, &[], &with(&[old], &[]), None),
            Revocation::Good { .. }
        ));
        let recent = ocsp(
            &alice.1,
            &ca.1,
            &ca.0,
            CertStatus::good(),
            n - 60,
            Some(n + week),
            None,
        );
        assert!(matches!(
            judge(&chain, &[], &with(&[recent], &[]), Some(n)),
            Revocation::Good { online: true, .. }
        ));
    }

    #[test]
    fn a_revocation_list_counts_when_whole_and_signed() {
        let ca = cert("Issuer CA", true, None);
        let alice = person(
            "Alice",
            &ca,
            1,
            None,
            Some("http://crl.example/ca.crl"),
            None,
        );
        let bob = person("Bob", &ca, 2, None, Some("http://crl.example/ca.crl"), None);
        let chain = [alice.1.clone(), ca.1.clone()];
        let t = now() - 3600;
        let list = crl(&ca, &[(&bob.1, t - 100, None)], t, Some(t + 86400), None);
        assert!(matches!(
            judge(&chain, &[], &with(&[], std::slice::from_ref(&list)), None),
            Revocation::Good { .. }
        ));
        let r = judge(
            &[bob.1.clone(), ca.1.clone()],
            &[],
            &with(&[], &[list]),
            None,
        );
        assert!(
            matches!(r, Revocation::Revoked { at, .. } if at == t - 100),
            "{r:?}"
        );

        // Signed by someone else.
        let stranger = cert("Issuer CA", true, None);
        let forged = crl(&stranger, &[], t, None, None);
        assert_eq!(
            judge(&chain, &[], &with(&[], &[forged]), None),
            Revocation::NotChecked
        );

        // A list of changes, or of some reasons only, doesn't say it
        // wasn't revoked.
        let ext = |id: &str, value: Vec<u8>, critical| x509_cert::ext::Extension {
            extn_id: oid(id),
            critical,
            extn_value: der::asn1::OctetString::new(value).unwrap(),
        };
        let delta = crl(
            &ca,
            &[],
            t,
            None,
            Some(vec![ext(
                DELTA_CRL,
                der::asn1::Uint::new(&[1]).unwrap().to_der().unwrap(),
                true,
            )]),
        );
        assert_eq!(
            judge(&chain, &[], &with(&[], &[delta]), None),
            Revocation::NotChecked
        );
        let some = IssuingDistributionPoint {
            distribution_point: None,
            only_contains_user_certs: false,
            only_contains_ca_certs: false,
            only_some_reasons: Some(x509_cert::ext::pkix::crl::dp::Reasons::KeyCompromise.into()),
            indirect_crl: false,
            only_contains_attribute_certs: false,
        };
        let partial = crl(
            &ca,
            &[],
            t,
            None,
            Some(vec![ext(ISSUING_POINT, some.to_der().unwrap(), true)]),
        );
        assert_eq!(
            judge(&chain, &[], &with(&[], &[partial]), None),
            Revocation::NotChecked
        );
        // A part of the issuer's list other than the one it names.
        let elsewhere = IssuingDistributionPoint {
            distribution_point: Some(DistributionPointName::FullName(vec![
                GeneralName::UniformResourceIdentifier(
                    Ia5String::new("http://crl.example/other.crl").unwrap(),
                ),
            ])),
            only_some_reasons: None,
            ..some.clone()
        };
        let other = crl(
            &ca,
            &[],
            t,
            None,
            Some(vec![ext(ISSUING_POINT, elsewhere.to_der().unwrap(), true)]),
        );
        assert_eq!(
            judge(&chain, &[], &with(&[], &[other]), None),
            Revocation::NotChecked
        );
        // An unknown extension that matters.
        let odd = crl(
            &ca,
            &[],
            t,
            None,
            Some(vec![ext("1.2.3.4", vec![5, 0], true)]),
        );
        assert_eq!(
            judge(&chain, &[], &with(&[], &[odd]), None),
            Revocation::NotChecked
        );
    }

    #[test]
    fn a_revoked_issuer_counts_too() {
        let root = cert("Root", true, None);
        let middle = cert("Middle CA", true, Some(&root));
        let alice = person("Alice", &middle, 1, None, None, None);
        let t = now() - 3600;
        let list = crl(
            &root,
            &[(&middle.1, t - 10, Some(CrlReason::CaCompromise))],
            t,
            None,
            None,
        );
        let r = judge(
            &[alice.1.clone(), middle.1.clone(), root.1.clone()],
            &[],
            &with(&[], &[list]),
            None,
        );
        assert!(
            matches!(&r, Revocation::Revoked { whose: Whose::Issuer(n), .. } if n == "Middle CA"),
            "{r:?}"
        );
        assert!(
            r.problem()
                .unwrap()
                .starts_with("The issuer of its Digital ID, Middle CA")
        );
    }

    #[test]
    fn answers_stored_in_a_signature_are_read() {
        let ca = cert("Issuer CA", true, None);
        let alice = person("Alice", &ca, 1, None, None, None);
        let t = now() - 3600;
        let answer = ocsp(&alice.1, &ca.1, &ca.0, CertStatus::good(), t, None, None);
        let archival = Archival {
            crl: None,
            ocsp: Some(vec![Any::from_der(&answer).unwrap()]),
            other: None,
        }
        .to_der()
        .unwrap();
        let mut e = Evidence::default();
        e.add_archival(&archival);
        assert_eq!(e.ocsps().count(), 1);
        assert!(matches!(
            judge(&[alice.1, ca.1], &[], &e, None),
            Revocation::Good { .. }
        ));
    }

    /// A fake network: answers by URL, and counts what was asked.
    pub(crate) struct Net {
        pub answers: Vec<(String, Result<Vec<u8>, String>)>,
        pub asked: std::cell::RefCell<Vec<String>>,
    }

    impl Net {
        pub(crate) fn fetch(&self, r: &Request) -> Result<Vec<u8>, String> {
            self.asked.borrow_mut().push(r.url().to_string());
            if let Request::Post {
                content_type, body, ..
            } = r
            {
                assert_eq!(*content_type, "application/ocsp-request");
                assert!(OcspRequest::from_der(body).is_ok());
            }
            self.answers
                .iter()
                .find(|(u, _)| u == r.url())
                .map(|(_, a)| a.clone())
                .unwrap_or_else(|| Err(format!("Couldn't reach {}", host(r.url()))))
        }
    }

    #[test]
    fn asking_online_falls_back_to_the_list_and_fetches_a_missing_issuer() {
        let ca = cert("Issuer CA", true, None);
        let alice = person(
            "Alice",
            &ca,
            1,
            Some("http://ocsp.example"),
            Some("http://crl.example/ca.crl"),
            Some("http://certs.example/ca.cer"),
        );
        let n = now();
        let list = crl(&ca, &[], n - 60, Some(n + 86400), None);
        let net = Net {
            answers: vec![
                (
                    "http://ocsp.example".into(),
                    Err("Couldn't reach ocsp.example".into()),
                ),
                ("http://crl.example/ca.crl".into(), Ok(list)),
                (
                    "http://certs.example/ca.cer".into(),
                    Ok(ca.1.to_der().unwrap()),
                ),
            ],
            asked: Default::default(),
        };
        // The signature carried only Alice's certificate.
        let got = check_online(std::slice::from_ref(&alice.1), &|r| net.fetch(r), n);
        assert!(
            matches!(got.revocation, Revocation::Good { online: true, .. }),
            "{:?}",
            got.revocation
        );
        assert_eq!(got.evidence.crls().count(), 1);
        assert_eq!(
            got.evidence.certificates().count(),
            1,
            "the issuer, for storing"
        );
        assert_eq!(
            *net.asked.borrow(),
            [
                "http://certs.example/ca.cer",
                "http://ocsp.example",
                "http://crl.example/ca.crl"
            ]
        );

        // OCSP answers: the list isn't needed.
        let answer = ocsp(
            &alice.1,
            &ca.1,
            &ca.0,
            revoked(n - 30, None),
            n - 10,
            None,
            None,
        );
        let net = Net {
            answers: vec![("http://ocsp.example".into(), Ok(answer))],
            asked: Default::default(),
        };
        let got = check_online(&[alice.1.clone(), ca.1.clone()], &|r| net.fetch(r), n);
        assert!(matches!(
            got.revocation,
            Revocation::Revoked { online: true, .. }
        ));
        assert_eq!(*net.asked.borrow(), ["http://ocsp.example"]);

        // Nobody answers.
        let net = Net {
            answers: vec![],
            asked: Default::default(),
        };
        let got = check_online(&[alice.1.clone(), ca.1.clone()], &|r| net.fetch(r), n);
        match got.revocation {
            Revocation::Unknown(why) => {
                assert!(why.contains("Couldn't reach ocsp.example"), "{why}")
            }
            other => panic!("{other:?}"),
        }

        // A Digital ID its owner made has nobody to ask.
        let own = cert("Own", false, None);
        let got = check_online(&[own.1], &|r| net.fetch(r), n);
        assert!(
            matches!(got.revocation, Revocation::Unknown(w) if w.contains("made by its owner"))
        );
    }
}
