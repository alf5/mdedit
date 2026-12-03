//! Whose signatures to believe.
//!
//! A certificate is believed when the person trusts it, or when it was
//! issued (directly or through others) by an issuer they trust: a company
//! that gives its people Digital IDs can be trusted once, for all of them.
//! Only a certificate marked as an issuer, and added as one, can vouch for
//! another: trusting someone from their signature trusts that one
//! certificate, whatever it says it may do. An issuer vouches only within
//! its dates and only as far down as it allows (its path length).
//!
//! Timestamp services are recognised separately, by the roots of the
//! widely used ones (taken from Mozilla's list: see `roots/README.md`), so
//! nobody has to trust DigiCert by hand to get a trusted time.

use std::collections::{HashMap, HashSet};
use std::sync::Mutex;

use der::asn1::ObjectIdentifier as Oid;
use der::{Decode as _, Encode as _};
use sha2::Digest as _;
use x509_cert::Certificate;
use x509_cert::ext::pkix::{BasicConstraints, ExtendedKeyUsage, KeyUsage};
use x509_cert::spki::SubjectPublicKeyInfoOwned;

use super::eu_list::{EuTrust, Vouch};
use super::signature::Check;

/// How far up a chain of issuers is followed.
const MAX_CHAIN: usize = 8;
/// What a timestamp service's certificate must be for (RFC 3161).
const TIME_STAMPING: &str = "1.3.6.1.5.5.7.3.8";
/// An issuer limited to these uses may vouch for timestamp services.
const ANY_USE: &str = "2.5.29.37.0";

fn oid(s: &str) -> Oid {
    Oid::new_unwrap(s)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Hash {
    Sha1,
    Sha256,
    Sha384,
    Sha512,
}

impl Hash {
    pub(super) fn from_oid(o: &Oid) -> Option<Hash> {
        Some(match o.to_string().as_str() {
            "1.3.14.3.2.26" => Hash::Sha1,
            "2.16.840.1.101.3.4.2.1" => Hash::Sha256,
            "2.16.840.1.101.3.4.2.2" => Hash::Sha384,
            "2.16.840.1.101.3.4.2.3" => Hash::Sha512,
            _ => return None,
        })
    }

    /// The hash a certificate's signature algorithm names. SHA-1 isn't
    /// accepted here: a SHA-1 certificate can be forged.
    pub(super) fn of_cert_signature(o: &Oid) -> Option<Hash> {
        Some(match o.to_string().as_str() {
            "1.2.840.113549.1.1.11" | "1.2.840.10045.4.3.2" => Hash::Sha256,
            "1.2.840.113549.1.1.12" | "1.2.840.10045.4.3.3" => Hash::Sha384,
            "1.2.840.113549.1.1.13" | "1.2.840.10045.4.3.4" => Hash::Sha512,
            _ => return None,
        })
    }

    pub(super) fn digest(self, parts: &[&[u8]]) -> Vec<u8> {
        fn run<D: sha2::Digest>(parts: &[&[u8]]) -> Vec<u8> {
            let mut h = D::new();
            for p in parts {
                h.update(p);
            }
            h.finalize().to_vec()
        }
        match self {
            Hash::Sha1 => run::<sha1::Sha1>(parts),
            Hash::Sha256 => run::<sha2::Sha256>(parts),
            Hash::Sha384 => run::<sha2::Sha384>(parts),
            Hash::Sha512 => run::<sha2::Sha512>(parts),
        }
    }

    fn pkcs1v15(self) -> rsa::Pkcs1v15Sign {
        match self {
            Hash::Sha1 => rsa::Pkcs1v15Sign::new::<sha1::Sha1>(),
            Hash::Sha256 => rsa::Pkcs1v15Sign::new::<sha2::Sha256>(),
            Hash::Sha384 => rsa::Pkcs1v15Sign::new::<sha2::Sha384>(),
            Hash::Sha512 => rsa::Pkcs1v15Sign::new::<sha2::Sha512>(),
        }
    }
}

/// Did the key in `spki` make `signature` over `prehash` (made with
/// `hash`)? An error when it's a kind of key or signature that can't be
/// checked, or the key can't be read.
pub(super) fn verify_prehash(
    spki: &SubjectPublicKeyInfoOwned,
    sig_alg: &Oid,
    hash: Hash,
    prehash: &[u8],
    signature: &[u8],
) -> Result<bool, Check> {
    match spki.algorithm.oid.to_string().as_str() {
        // RSA; PSS signatures name their own algorithm and aren't handled.
        "1.2.840.113549.1.1.1" => {
            if *sig_alg == oid("1.2.840.113549.1.1.10") {
                return Err(Check::Unsupported(
                    "It uses RSA-PSS, which can't be checked yet.".into(),
                ));
            }
            use rsa::pkcs8::DecodePublicKey as _;
            let key = spki
                .to_der()
                .ok()
                .and_then(|d| rsa::RsaPublicKey::from_public_key_der(&d).ok())
                .ok_or_else(|| Check::Broken("Its certificate's key can't be read.".into()))?;
            Ok(key.verify(hash.pkcs1v15(), prehash, signature).is_ok())
        }
        // Elliptic curves: P-256 and P-384.
        "1.2.840.10045.2.1" => {
            use p256::ecdsa::signature::hazmat::PrehashVerifier as _;
            let curve = spki
                .algorithm
                .parameters
                .as_ref()
                .and_then(|p| p.decode_as::<Oid>().ok())
                .map(|o| o.to_string());
            let point = spki.subject_public_key.raw_bytes();
            match curve.as_deref() {
                Some("1.2.840.10045.3.1.7") => {
                    let key = p256::ecdsa::VerifyingKey::from_sec1_bytes(point);
                    let sig = p256::ecdsa::Signature::from_der(signature);
                    Ok(
                        matches!((key, sig), (Ok(k), Ok(s)) if k.verify_prehash(prehash, &s).is_ok()),
                    )
                }
                Some("1.3.132.0.34") => {
                    let key = p384::ecdsa::VerifyingKey::from_sec1_bytes(point);
                    let sig = p384::ecdsa::Signature::from_der(signature);
                    Ok(
                        matches!((key, sig), (Ok(k), Ok(s)) if k.verify_prehash(prehash, &s).is_ok()),
                    )
                }
                _ => Err(Check::Unsupported(
                    "It uses a kind of key that can't be checked yet.".into(),
                )),
            }
        }
        _ => Err(Check::Unsupported(
            "It uses a kind of key that can't be checked yet.".into(),
        )),
    }
}

/// SHA-256 of a certificate, hex: how certificates are named and
/// remembered.
pub(super) fn fingerprint(cert: &Certificate) -> String {
    cert.to_der()
        .map(|d| hex(&sha2::Sha256::digest(&d)))
        .unwrap_or_default()
}

pub(super) fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Was `child` signed by the key `issuer`?
pub(super) fn signed_by(child: &Certificate, issuer: &SubjectPublicKeyInfoOwned) -> bool {
    let Ok(tbs) = child.tbs_certificate.to_der() else {
        return false;
    };
    let Some(signature) = child.signature.as_bytes() else {
        return false;
    };
    key_signed(issuer, &child.signature_algorithm.oid, &tbs, signature)
}

/// Did the key `key` make `signature` (algorithm `alg`) over `data`, as an
/// issuer signs certificates, revocation lists and OCSP answers? Never
/// with SHA-1.
pub(super) fn key_signed(
    key: &SubjectPublicKeyInfoOwned,
    alg: &Oid,
    data: &[u8],
    signature: &[u8],
) -> bool {
    let Some(hash) = Hash::of_cert_signature(alg) else {
        return false;
    };
    verify_prehash(key, alg, hash, &hash.digest(&[data]), signature).unwrap_or(false)
}

/// May `cert` vouch for others: is it an issuer?
pub(super) fn is_issuer(cert: &Certificate) -> bool {
    let Some(exts) = cert.tbs_certificate.extensions.as_ref() else {
        return false;
    };
    let ext = |o: &str| exts.iter().find(|e| e.extn_id == oid(o));
    let ca = ext("2.5.29.19")
        .and_then(|e| BasicConstraints::from_der(e.extn_value.as_bytes()).ok())
        .is_some_and(|b| b.ca);
    let signs_certs = ext("2.5.29.15")
        .map(|e| KeyUsage::from_der(e.extn_value.as_bytes()).is_ok_and(|k| k.key_cert_sign()))
        .unwrap_or(true);
    ca && signs_certs
}

/// May the certificate `der` vouch for others: is it an issuer?
pub fn certificate_is_issuer(der: &[u8]) -> bool {
    Certificate::from_der(der).is_ok_and(|c| is_issuer(&c))
}

/// A certificate file's contents (DER, or PEM text) as DER, if it holds
/// one certificate.
pub fn read_certificate(data: &[u8]) -> Option<Vec<u8>> {
    use der::DecodePem as _;
    let cert = Certificate::from_der(data)
        .ok()
        .or_else(|| Certificate::from_pem(data).ok())?;
    cert.to_der().ok()
}

/// How many issuers may stand below `cert` before a signer's certificate,
/// if it limits that.
fn path_len(cert: &Certificate) -> Option<usize> {
    let ext = cert
        .tbs_certificate
        .extensions
        .as_ref()?
        .iter()
        .find(|e| e.extn_id == oid("2.5.29.19"))?;
    let b = BasicConstraints::from_der(ext.extn_value.as_bytes()).ok()?;
    b.path_len_constraint.map(usize::from)
}

/// May `cert` vouch for a certificate with `below` issuers between them?
pub(super) fn reaches(cert: &Certificate, below: usize) -> bool {
    path_len(cert).is_none_or(|max| below <= max)
}

/// When a certificate is valid, in seconds since 1970.
pub(super) fn validity(cert: &Certificate) -> (i64, i64) {
    let v = &cert.tbs_certificate.validity;
    let secs = |t: x509_cert::time::Time| t.to_unix_duration().as_secs() as i64;
    (secs(v.not_before), secs(v.not_after))
}

pub(super) fn valid_at(cert: &Certificate, at: i64) -> bool {
    let (from, to) = validity(cert);
    from <= at && at <= to
}

/// The certificates from `leaf` up through issuers found in `pool`, each
/// shown to have signed the one before and to allow that many issuers
/// below it.
fn chain(leaf: &Certificate, pool: &[Certificate]) -> Vec<Certificate> {
    let mut out = vec![leaf.clone()];
    while out.len() < MAX_CHAIN {
        let top = out.last().expect("starts with the leaf");
        let tbs = &top.tbs_certificate;
        if tbs.subject == tbs.issuer {
            break;
        }
        let next = pool.iter().find(|c| {
            c.tbs_certificate.subject == tbs.issuer
                && !out.contains(c)
                && is_issuer(c)
                && reaches(c, out.len() - 1)
                && signed_by(top, &c.tbs_certificate.subject_public_key_info)
        });
        match next {
            Some(c) => out.push(c.clone()),
            None => break,
        }
    }
    out
}

/// A signer's certificate and the issuers it was shown to come from: what
/// trust is judged on.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CertPath {
    /// Fingerprints, the signer's certificate first.
    fingerprints: Vec<String>,
    /// The last certificate, when it names an issuer the signature didn't
    /// include: a trusted issuer may still have signed it.
    open_top: Option<Vec<u8>>,
    /// When each is valid, in seconds since 1970.
    valid: Vec<(i64, i64)>,
    /// The certificates themselves (DER), the signer's first: for asking
    /// whether any was revoked.
    certs: Vec<Vec<u8>>,
}

impl CertPath {
    pub(super) fn of(leaf: &Certificate, pool: &[Certificate]) -> CertPath {
        CertPath::from_chain(&chain(leaf, pool))
    }

    fn from_chain(chain: &[Certificate]) -> CertPath {
        let top = chain.last().map(|t| &t.tbs_certificate);
        let open = top.is_some_and(|t| t.subject != t.issuer);
        CertPath {
            fingerprints: chain.iter().map(fingerprint).collect(),
            open_top: chain.last().filter(|_| open).and_then(|c| c.to_der().ok()),
            valid: chain.iter().map(validity).collect(),
            certs: chain.iter().filter_map(|c| c.to_der().ok()).collect(),
        }
    }

    /// The fingerprints, the signer's certificate first.
    pub fn fingerprints(&self) -> &[String] {
        &self.fingerprints
    }

    /// The certificates, the signer's first.
    pub(super) fn certificates(&self) -> Vec<Certificate> {
        self.certs
            .iter()
            .filter_map(|d| Certificate::from_der(d).ok())
            .collect()
    }
}

/// The certificates the person trusts, and the EU trusted lists if they
/// asked for them.
pub struct Trust {
    /// Every trusted certificate, as a signer.
    fingerprints: HashSet<String>,
    /// Those trusted as issuers, with their fingerprints.
    issuers: Vec<(String, Certificate)>,
    /// For each open top seen, which issuers signed it.
    signed: Mutex<HashMap<Vec<u8>, Vec<usize>>>,
    eu: Option<std::sync::Arc<EuTrust>>,
}

impl std::fmt::Debug for Trust {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Trust")
            .field("fingerprints", &self.fingerprints.len())
            .field("issuers", &self.issuers.len())
            .field("eu", &self.eu.as_ref().map(|e| e.lists().len()))
            .finish()
    }
}

impl Default for Trust {
    fn default() -> Self {
        Trust::new(Vec::new(), Vec::new())
    }
}

impl Trust {
    /// Trust these: signers by fingerprint, whose certificates vouch for
    /// nobody else, and certificates (DER) the person added themselves,
    /// those of them that are issuers vouching for the IDs they issued.
    pub fn new(
        fingerprints: impl IntoIterator<Item = String>,
        certificates: impl IntoIterator<Item = Vec<u8>>,
    ) -> Trust {
        let mut fps: HashSet<String> = fingerprints
            .into_iter()
            .map(|f| f.to_ascii_lowercase())
            .collect();
        let mut issuers = Vec::new();
        for der in certificates {
            let Ok(cert) = Certificate::from_der(&der) else {
                continue;
            };
            let fp = fingerprint(&cert);
            fps.insert(fp.clone());
            if is_issuer(&cert) {
                issuers.push((fp, cert));
            }
        }
        Trust {
            fingerprints: fps,
            issuers,
            signed: Mutex::new(HashMap::new()),
            eu: None,
        }
    }

    /// Also believe the EU trusted lists.
    pub fn with_eu(mut self, eu: Option<std::sync::Arc<EuTrust>>) -> Trust {
        self.eu = eu;
        self
    }

    /// The EU trusted lists this trust asks, if any.
    pub fn eu(&self) -> Option<&EuTrust> {
        self.eu.as_deref()
    }

    /// Does an EU trusted list vouch for the signer at the start of
    /// `path` at `at`: a qualified certificate from a qualified service in
    /// good standing then?
    pub fn eu_signer(&self, path: &CertPath, at: i64) -> Option<Vouch> {
        self.eu.as_ref()?.signer(&path.certificates(), at)
    }

    /// Does an EU trusted list name the timestamp service at the start of
    /// `path` as a qualified one in good standing at `at`?
    pub fn eu_timestamp(&self, path: &CertPath, at: i64) -> Option<Vouch> {
        self.eu.as_ref()?.timestamp(&path.certificates(), at)
    }

    /// Is this very certificate trusted?
    pub fn trusts(&self, fingerprint: &str) -> bool {
        self.fingerprints.contains(fingerprint)
    }

    /// Is the signer at the start of `path` trusted, or issued by an
    /// issuer who is, with every issuer between valid at `at` (seconds
    /// since 1970: when it was signed, or now)? The signer's own dates are
    /// judged by the signature's status.
    pub fn vouches_for(&self, path: &CertPath, at: i64) -> bool {
        let fps = &path.fingerprints;
        if fps.first().is_some_and(|f| self.trusts(f)) {
            return true;
        }
        let valid = |i: usize| path.valid.get(i).is_some_and(|&(f, t)| f <= at && at <= t);
        // An issuer the signature included (the chain kept to its limits).
        for (i, f) in fps.iter().enumerate().skip(1) {
            if !valid(i) {
                return false;
            }
            if self.issuers.iter().any(|(fp, _)| fp == f) {
                return true;
            }
        }
        // One it didn't include, above the last it did.
        let Some(top) = &path.open_top else {
            return false;
        };
        let mut cache = self.signed.lock().unwrap_or_else(|e| e.into_inner());
        let signers = cache.entry(top.clone()).or_insert_with(|| {
            let Ok(top) = Certificate::from_der(top) else {
                return Vec::new();
            };
            (self.issuers.iter().enumerate())
                .filter(|(_, (_, i))| {
                    i.tbs_certificate.subject == top.tbs_certificate.issuer
                        && signed_by(&top, &i.tbs_certificate.subject_public_key_info)
                })
                .map(|(n, _)| n)
                .collect()
        });
        signers.iter().any(|&n| {
            let issuer = &self.issuers[n].1;
            valid_at(issuer, at) && reaches(issuer, fps.len() - 1)
        })
    }
}

/// The roots of the widely used timestamp services.
const TIMESTAMP_ROOTS: [&[u8]; 5] = [
    include_bytes!("roots/digicert-trusted-root-g4.der"),
    include_bytes!("roots/digicert-assured-id-root.der"),
    include_bytes!("roots/usertrust-rsa.der"),
    include_bytes!("roots/globalsign-root-r6.der"),
    include_bytes!("roots/sslcom-root-rsa.der"),
];

fn timestamp_roots() -> &'static [Certificate] {
    static ROOTS: std::sync::OnceLock<Vec<Certificate>> = std::sync::OnceLock::new();
    ROOTS.get_or_init(|| {
        TIMESTAMP_ROOTS
            .iter()
            .filter_map(|d| Certificate::from_der(d).ok())
            .collect()
    })
}

/// A certificate's extended key usage: whether it is critical, and the
/// uses it allows. None when it has none (no limit).
/// Is the certificate (DER) for timestamps and nothing else? Trusting a
/// timestamp service trusts its certificate for times, never as a person.
pub(super) fn for_timestamps_only(der: &[u8]) -> bool {
    Certificate::from_der(der)
        .ok()
        .and_then(|c| extended_uses(&c))
        .is_some_and(|(_, uses)| uses == [oid(TIME_STAMPING)])
}

pub(super) fn extended_uses(cert: &Certificate) -> Option<(bool, Vec<Oid>)> {
    let ext = cert
        .tbs_certificate
        .extensions
        .as_ref()?
        .iter()
        .find(|e| e.extn_id == oid("2.5.29.37"))?;
    let uses = ExtendedKeyUsage::from_der(ext.extn_value.as_bytes())
        .map(|u| u.0)
        .unwrap_or_default();
    Some((ext.critical, uses))
}

/// May `leaf`, with issuers from `pool`, give a timestamp for time `at`
/// (seconds since 1970)? Why not, if not. A timestamp only counts from a
/// certificate made for timestamps alone (RFC 3161), from issuers allowed
/// to vouch for one, all valid at the time it gives: else anyone with any
/// certificate from a big issuer, a website's say, could make up a time.
pub(super) fn timestamp_problem(
    leaf: &Certificate,
    pool: &[Certificate],
    at: i64,
) -> Option<&'static str> {
    match extended_uses(leaf) {
        Some((true, uses)) if uses == [oid(TIME_STAMPING)] => {}
        _ => return Some("Its service's certificate isn't one for giving timestamps."),
    }
    let chain = chain(leaf, pool);
    let allowed = |uses: &[Oid]| uses.contains(&oid(TIME_STAMPING)) || uses.contains(&oid(ANY_USE));
    if chain[1..]
        .iter()
        .any(|c| extended_uses(c).is_some_and(|(_, uses)| !allowed(&uses)))
    {
        return Some(
            "Its service's certificate comes from an issuer that can't vouch for timestamps.",
        );
    }
    let secs = |t: x509_cert::time::Time| t.to_unix_duration().as_secs() as i64;
    if chain.iter().any(|c| {
        let v = &c.tbs_certificate.validity;
        at < secs(v.not_before) || at > secs(v.not_after)
    }) {
        return Some("Its service's certificate wasn't valid at the time it gives.");
    }
    None
}

/// Does `leaf`, through issuers in `pool`, come from the root of a widely
/// used timestamp service?
pub(super) fn from_known_root(leaf: &Certificate, pool: &[Certificate]) -> bool {
    let chain = chain(leaf, pool);
    let top = chain.last().expect("starts with the leaf");
    timestamp_roots().iter().any(|root| {
        let r = &root.tbs_certificate;
        // A root itself (or the same root, issued again by another),
        chain.iter().any(|c| {
            c.tbs_certificate.subject == r.subject
                && c.tbs_certificate.subject_public_key_info == r.subject_public_key_info
        })
        // or signed by one.
        || (top.tbs_certificate.issuer == r.subject
            && signed_by(top, &r.subject_public_key_info))
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::str::FromStr as _;
    use std::time::Duration;
    use x509_cert::builder::{Builder as _, CertificateBuilder, Profile};
    use x509_cert::name::Name;
    use x509_cert::serial_number::SerialNumber;
    use x509_cert::time::{Time, Validity};

    /// A test certificate's dates: from a day ago, so a time taken just
    /// before the certificate was made still falls inside them, for
    /// `secs` after now.
    pub(crate) fn validity(secs: u64) -> Validity {
        let now = std::time::SystemTime::now();
        Validity {
            not_before: Time::try_from(now - Duration::from_secs(86_400)).unwrap(),
            not_after: Time::try_from(now + Duration::from_secs(secs)).unwrap(),
        }
    }

    /// A P-256 key and its certificate: an issuer when `issuer` is None and
    /// `ca`, else signed by `issuer`.
    pub(crate) fn cert(
        name: &str,
        ca: bool,
        issuer: Option<&(p256::ecdsa::SigningKey, Certificate)>,
    ) -> (p256::ecdsa::SigningKey, Certificate) {
        let key = p256::ecdsa::SigningKey::random(&mut rand_core::OsRng);
        let spki = SubjectPublicKeyInfoOwned::from_key(*key.verifying_key()).unwrap();
        let subject = Name::from_str(&format!("CN={name}")).unwrap();
        let profile = match (issuer, ca) {
            (None, true) => Profile::Root,
            (Some((_, i)), true) => Profile::SubCA {
                issuer: i.tbs_certificate.subject.clone(),
                path_len_constraint: None,
            },
            (Some((_, i)), false) => Profile::Leaf {
                issuer: i.tbs_certificate.subject.clone(),
                enable_key_agreement: false,
                enable_key_encipherment: false,
            },
            (None, false) => Profile::Leaf {
                issuer: subject.clone(),
                enable_key_agreement: false,
                enable_key_encipherment: false,
            },
        };
        let signer = issuer.map_or(&key, |(k, _)| k);
        let serial = SerialNumber::new(&[
            1,
            2,
            3,
            rand_core::RngCore::next_u32(&mut rand_core::OsRng) as u8 | 1,
        ])
        .unwrap();
        // Long-lived, so tests can give times years ahead.
        let validity = validity(3600 * 24 * 365 * 40);
        let builder =
            CertificateBuilder::new(profile, serial, validity, subject, spki, signer).unwrap();
        let cert = builder.build::<p256::ecdsa::DerSignature>().unwrap();
        (key, cert)
    }

    /// An issuer under `issuer` allowing `path_len` issuers below it.
    fn sub_ca(
        name: &str,
        issuer: &(p256::ecdsa::SigningKey, Certificate),
        path_len: Option<u8>,
    ) -> (p256::ecdsa::SigningKey, Certificate) {
        let key = p256::ecdsa::SigningKey::random(&mut rand_core::OsRng);
        let spki = SubjectPublicKeyInfoOwned::from_key(*key.verifying_key()).unwrap();
        let profile = Profile::SubCA {
            issuer: issuer.1.tbs_certificate.subject.clone(),
            path_len_constraint: path_len,
        };
        let serial = SerialNumber::new(&[7, 8, 9]).unwrap();
        let validity = validity(3600 * 24 * 365 * 40);
        let subject = Name::from_str(&format!("CN={name}")).unwrap();
        let builder =
            CertificateBuilder::new(profile, serial, validity, subject, spki, &issuer.0).unwrap();
        (key, builder.build::<p256::ecdsa::DerSignature>().unwrap())
    }

    /// Extended key usage for timestamps, marked critical as RFC 3161
    /// wants (the library's own is never critical).
    struct TimestampUse;

    impl der::oid::AssociatedOid for TimestampUse {
        const OID: Oid = Oid::new_unwrap("2.5.29.37");
    }

    impl der::Encode for TimestampUse {
        fn encoded_len(&self) -> der::Result<der::Length> {
            ExtendedKeyUsage(vec![oid(TIME_STAMPING)]).encoded_len()
        }

        fn encode(&self, w: &mut impl der::Writer) -> der::Result<()> {
            ExtendedKeyUsage(vec![oid(TIME_STAMPING)]).encode(w)
        }
    }

    impl x509_cert::ext::AsExtension for TimestampUse {
        fn critical(&self, _: &Name, _: &[x509_cert::ext::Extension]) -> bool {
            true
        }
    }

    /// A timestamp service's certificate, issued by `issuer`, valid for
    /// `years`; for timestamps only when `for_timestamps`.
    pub(crate) fn service_cert(
        name: &str,
        issuer: &(p256::ecdsa::SigningKey, Certificate),
        years: u64,
        for_timestamps: bool,
    ) -> (p256::ecdsa::SigningKey, Certificate) {
        let key = p256::ecdsa::SigningKey::random(&mut rand_core::OsRng);
        let spki = SubjectPublicKeyInfoOwned::from_key(*key.verifying_key()).unwrap();
        let profile = Profile::Leaf {
            issuer: issuer.1.tbs_certificate.subject.clone(),
            enable_key_agreement: false,
            enable_key_encipherment: false,
        };
        let serial = SerialNumber::new(&[4, 5, 6]).unwrap();
        let validity = validity(3600 * 24 * 365 * years);
        let subject = Name::from_str(&format!("CN={name}")).unwrap();
        let mut builder =
            CertificateBuilder::new(profile, serial, validity, subject, spki, &issuer.0).unwrap();
        if for_timestamps {
            builder.add_extension(&TimestampUse).unwrap();
        }
        (key, builder.build::<p256::ecdsa::DerSignature>().unwrap())
    }

    #[test]
    fn only_a_certificate_for_timestamps_gives_them() {
        let root = cert("Time Root", true, None);
        let now = jiff::Timestamp::now().as_second();
        let service = service_cert("Time", &root, 2, true);
        assert_eq!(
            timestamp_problem(&service.1, std::slice::from_ref(&root.1), now),
            None
        );
        // A website's (or anyone's) certificate from the same issuer.
        let other = cert("www.example.org", false, Some(&root));
        assert!(timestamp_problem(&other.1, &[], now).is_some());
        // Outside its dates.
        assert!(timestamp_problem(&service.1, &[], now + 5 * 365 * 24 * 3600).is_some());
        assert!(timestamp_problem(&service.1, &[], now - 3 * 24 * 3600).is_some());
    }

    #[test]
    fn an_issuer_vouches_for_those_it_issued_and_a_person_doesnt() {
        let root = cert("Company Root", true, None);
        let middle = cert("Company Staff CA", true, Some(&root));
        let alice = cert("Alice", false, Some(&middle));
        // Alice, as a person, "issues" a certificate for Mallory.
        let mallory = cert("Mallory", false, Some(&alice));

        // The signature carries Alice's certificate and the middle one.
        let path = CertPath::of(&alice.1, std::slice::from_ref(&middle.1));
        assert_eq!(path.fingerprints().len(), 2);
        let now = jiff::Timestamp::now().as_second();
        assert!(!Trust::default().vouches_for(&path, now));
        let der = |c: &Certificate| c.to_der().unwrap();
        // Trusting the root, which the signature didn't include.
        let by_root = Trust::new([], [der(&root.1)]);
        assert!(by_root.vouches_for(&path, now));
        // Trusting the middle issuer, which it did.
        assert!(Trust::new([], [der(&middle.1)]).vouches_for(&path, now));
        // Trusting Alice herself.
        assert!(Trust::new([], [der(&alice.1)]).vouches_for(&path, now));
        assert!(Trust::new([fingerprint(&alice.1)], []).vouches_for(&path, now));

        // Only while the issuers are valid.
        let long_ago = now - 365 * 24 * 3600;
        assert!(!by_root.vouches_for(&path, long_ago));
        assert!(!Trust::new([], [der(&middle.1)]).vouches_for(&path, long_ago));

        // Alice isn't an issuer: Mallory's certificate gets nothing from her.
        let trust_alice = Trust::new([], [der(&alice.1)]);
        let mpath = CertPath::of(&mallory.1, std::slice::from_ref(&alice.1));
        assert_eq!(mpath.fingerprints().len(), 1, "no link through a person");
        assert!(!trust_alice.vouches_for(&mpath, now));
        let mpath = CertPath::of(&mallory.1, &[]);
        assert!(!trust_alice.vouches_for(&mpath, now));

        // A certificate that only claims the root's name isn't vouched for.
        let impostor_root = cert("Company Root", true, None);
        let forged = cert("Bob", false, Some(&impostor_root));
        assert!(!by_root.vouches_for(&CertPath::of(&forged.1, &[]), now));
    }

    #[test]
    fn an_issuer_trusted_as_a_signer_vouches_for_nobody() {
        // Someone's "Digital ID" that is really an issuer, trusted from
        // their signature: it is trusted as a signer only.
        let ca = cert("Sneaky CA", true, None);
        let victim = cert("Someone Else", false, Some(&ca));
        let now = jiff::Timestamp::now().as_second();
        let as_signer = Trust::new([fingerprint(&ca.1)], []);
        assert!(as_signer.vouches_for(&CertPath::of(&ca.1, &[]), now));
        let path = CertPath::of(&victim.1, std::slice::from_ref(&ca.1));
        assert_eq!(path.fingerprints().len(), 2);
        assert!(!as_signer.vouches_for(&path, now));
        assert!(!as_signer.vouches_for(&CertPath::of(&victim.1, &[]), now));
    }

    #[test]
    fn an_issuer_vouches_only_as_deep_as_it_allows() {
        let root = cert("Root", true, None);
        let der = |c: &Certificate| c.to_der().unwrap();
        // An issuer that may only issue people's IDs, not other issuers.
        let limited = sub_ca("Limited CA", &root, Some(0));
        let direct = cert("Direct", false, Some(&limited));
        let rogue = cert("Rogue CA", true, Some(&limited));
        let deep = cert("Deep", false, Some(&rogue));
        let now = jiff::Timestamp::now().as_second();

        let trust = Trust::new([], [der(&limited.1)]);
        let ok = CertPath::of(&direct.1, &[]);
        assert!(trust.vouches_for(&ok, now));
        // Rogue CA is one issuer too many below Limited CA, whether the
        // signature carries Limited CA or not.
        let carried = CertPath::of(&deep.1, &[rogue.1.clone(), limited.1.clone()]);
        assert_eq!(
            carried.fingerprints().len(),
            2,
            "the chain stops at the limit"
        );
        assert!(!trust.vouches_for(&carried, now));
        let open = CertPath::of(&deep.1, std::slice::from_ref(&rogue.1));
        assert!(!trust.vouches_for(&open, now));
        // From the root, which sets no limit, the limit still holds below.
        assert!(!Trust::new([], [der(&root.1)]).vouches_for(&carried, now));
    }

    #[test]
    fn the_timestamp_roots_are_issuers() {
        assert_eq!(timestamp_roots().len(), TIMESTAMP_ROOTS.len());
        assert!(timestamp_roots().iter().all(is_issuer));
        let root = cert("Not Known", true, None);
        let leaf = cert("Leaf", false, Some(&root));
        assert!(!from_known_root(&leaf.1, &[root.1]));
    }
}
