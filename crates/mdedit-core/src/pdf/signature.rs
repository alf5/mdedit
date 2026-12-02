//! Checking certificate-based ("Digital ID") signatures in a PDF.
//!
//! A signature covers the file as it was when signed, except for the hole
//! the signature itself sits in: `/ByteRange` says which bytes. Checking
//! one means three things, all done here:
//!
//! 1. The signature matches those bytes, and was made by the key in the
//!    certificate it carries (CMS, as `adbe.pkcs7.detached` and
//!    `ETSI.CAdES.detached` signatures are).
//! 2. What was added to the file after signing. Every later change is an
//!    appended update, so the signed version is the file cut where the
//!    signature's range ends; comparing it with the whole file says whether
//!    pages, comments, form fields or further signatures changed.
//! 3. Whether the signer allowed that: a certifying signature can permit
//!    form filling, or comments too, or nothing.
//!
//! Who the signer *is* is a separate question of trust, which the caller
//! answers (see [`Signature::status`]): a certificate anyone can make says
//! nothing about identity until someone decides to trust it.

use std::collections::HashSet;
use std::sync::Arc;

use cms::content_info::ContentInfo;
use cms::signed_data::{SignedData, SignerIdentifier};
use der::asn1::ObjectIdentifier as Oid;
use der::{Decode, Encode, Reader, SliceReader, Tag, Tagged};
use hayro::hayro_syntax::object::{Array, Dict, Name, Object, ObjectIdentifier};
use sha2::Digest as _;
use x509_cert::Certificate;
use x509_cert::name::Name as DName;

use super::{Document, decode_text};

/// Signature fields one document may have before the rest are ignored.
const MAX_FIELDS: usize = 10_000;
/// How deep the form field tree is followed.
const MAX_FIELD_DEPTH: u32 = 32;
/// Objects read to fingerprint one page or annotation, and how deep: the
/// limits make the fingerprint of a hostile file cheap, not wrong (it is
/// the same each time, so comparisons still hold).
const HASH_BUDGET: usize = 20_000;
const HASH_DEPTH: u32 = 12;

/// Whether the signature itself checks out.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Check {
    /// It matches the signed bytes and the key in its certificate.
    Valid,
    /// It doesn't: the signed version was altered, or the signature is not
    /// what it claims. Says what, in words for people.
    Broken(String),
    /// A kind mdedit can't check (an old or rare format).
    Unsupported(String),
}

/// What changed in the file after a signature.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Changes {
    /// The pages' own drawing, their size or their number.
    pub pages: bool,
    /// Comments: text, marks, ink, any annotation not part of a form.
    pub comments: bool,
    /// Form fields filled in.
    pub forms: bool,
    /// Signed again by someone (or the same person).
    pub signatures: bool,
}

impl Changes {
    pub fn any(&self) -> bool {
        self.pages || self.comments || self.forms || self.signatures
    }
}

/// The certificate a signature was made with, as people read it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Signer {
    /// The common name, or failing that the organisation.
    pub name: String,
    pub email: Option<String>,
    pub organization: Option<String>,
    /// Who issued the certificate (the same as the signer for one made by
    /// the signer).
    pub issuer: String,
    pub self_made: bool,
    /// When it is valid, as `YYYY-MM-DD`.
    pub valid_from: String,
    pub valid_to: String,
    /// SHA-256 of the certificate, hex: what trusting it remembers.
    pub fingerprint: String,
}

/// One signature in a document.
#[derive(Clone, Debug, PartialEq)]
pub struct Signature {
    /// The form field it is in.
    pub field: String,
    pub signer: Option<Signer>,
    /// When the signer's computer said it was signed, as
    /// `YYYY-MM-DD HH:MM ±HH:MM` (or `UTC`).
    pub signed_at: Option<String>,
    pub reason: Option<String>,
    pub location: Option<String>,
    pub check: Check,
    /// The file as signed is its first `signed_len` bytes.
    pub signed_len: usize,
    /// What was added after it.
    pub later: Changes,
    /// If this signature certifies the document, what it permits after:
    /// 1 nothing, 2 form filling and signing, 3 comments too.
    pub certifies: Option<u8>,
    /// It carries a timestamp from a timestamp service (not yet checked).
    pub timestamped: bool,
}

/// How a signature stands, all things considered.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Status {
    /// Unchanged since signing (or changed only in ways the signer
    /// allowed: `changed`), by someone trusted or not.
    Good { trusted: bool, changed: bool },
    /// Broken, or changed in a way the signer didn't allow. Says how.
    Bad(String),
    /// Can't be checked.
    Unknown(String),
}

impl Signature {
    /// How this signature stands, given the document's certification (the
    /// permission of its certifying signature, if any) and which
    /// certificates are trusted.
    pub fn status(&self, certified: Option<u8>, trusted: impl Fn(&str) -> bool) -> Status {
        match &self.check {
            Check::Broken(why) => return Status::Bad(why.clone()),
            Check::Unsupported(why) => return Status::Unknown(why.clone()),
            Check::Valid => {}
        }
        let l = self.later;
        let allows = certified.unwrap_or(3);
        if l.pages {
            return Status::Bad("The pages were changed after it was signed.".into());
        }
        if l.comments && allows < 3 {
            return Status::Bad(
                "Comments were added after it was signed, which the signer didn't allow.".into(),
            );
        }
        if (l.forms || l.signatures) && allows < 2 {
            return Status::Bad(
                "The document was changed after it was signed, which the signer didn't allow."
                    .into(),
            );
        }
        let trusted = self
            .signer
            .as_ref()
            .is_some_and(|s| trusted(&s.fingerprint));
        Status::Good {
            trusted,
            changed: l.any(),
        }
    }

    /// The signer's name, or a stand-in.
    pub fn who(&self) -> &str {
        self.signer
            .as_ref()
            .map(|s| s.name.as_str())
            .unwrap_or("an unknown signer")
    }
}

impl Document {
    /// Does it have any signed signature fields? Cheap: nothing is checked.
    pub fn is_signed(&self) -> bool {
        !self.signature_fields().is_empty()
    }

    /// What the certifying signature permits after it (see
    /// [`Signature::certifies`]), if the document is certified.
    pub fn certification(&self) -> Option<u8> {
        let xref = self.pdf.xref();
        let catalog = xref.get::<Dict<'_>>(xref.root_id())?;
        let sig = catalog
            .get::<Dict<'_>>(b"Perms")?
            .get::<Dict<'_>>(b"DocMDP")?;
        Some(doc_mdp(&sig).unwrap_or(2))
    }

    /// Every signature, checked. `bytes` are the file this was opened
    /// from.
    pub fn signatures(&self, bytes: &[u8]) -> Vec<Signature> {
        let certifier = {
            let xref = self.pdf.xref();
            xref.get::<Dict<'_>>(xref.root_id()).and_then(|c| {
                c.get::<Dict<'_>>(b"Perms")?
                    .get_ref(b"DocMDP")
                    .map(|r| ObjectIdentifier::new(r.obj_number, r.gen_number))
            })
        };
        let mut out = Vec::new();
        for (field, id) in self.signature_fields() {
            let Some(dict) = self.pdf.xref().get::<Dict<'_>>(id) else {
                continue;
            };
            out.push(self.check_one(bytes, field, id, &dict, certifier == Some(id)));
        }
        out
    }

    /// The signed signature fields: their names and their signatures'
    /// objects.
    fn signature_fields(&self) -> Vec<(String, ObjectIdentifier)> {
        let xref = self.pdf.xref();
        let Some(fields) = xref
            .get::<Dict<'_>>(xref.root_id())
            .and_then(|c| c.get::<Dict<'_>>(b"AcroForm"))
            .and_then(|f| f.get::<Array<'_>>(b"Fields"))
        else {
            return Vec::new();
        };
        let mut out = Vec::new();
        let mut seen = HashSet::new();
        for field in fields.iter::<Dict<'_>>() {
            walk_fields(&field, "", false, 0, &mut seen, &mut out);
        }
        out
    }

    fn check_one(
        &self,
        bytes: &[u8],
        field: String,
        id: ObjectIdentifier,
        dict: &Dict<'_>,
        is_certifier: bool,
    ) -> Signature {
        let mut sig = Signature {
            field,
            signer: None,
            signed_at: None,
            reason: None,
            location: None,
            check: Check::Valid,
            signed_len: 0,
            later: Changes::default(),
            certifies: None,
            timestamped: false,
        };
        let range: Vec<i64> = dict
            .get::<Array<'_>>(b"ByteRange")
            .map(|a| a.iter::<i64>().collect())
            .unwrap_or_default();
        let Some((parts, end)) = byte_range(bytes, &range) else {
            sig.check = Check::Broken("Its record of what it signed doesn't fit this file.".into());
            return sig;
        };
        sig.signed_len = end;
        // Everything else about it is read from the version it signed:
        // what a later update says about the signature is not signed.
        let signed = if end == bytes.len() {
            None
        } else {
            match Document::open(Arc::new(bytes[..end].to_vec()), "") {
                Ok(d) => Some(d),
                Err(_) => {
                    sig.check = Check::Broken("The version it signed can't be read.".into());
                    return sig;
                }
            }
        };
        let at_signing = signed.as_ref().unwrap_or(self);
        let Some(dict) = at_signing.pdf.xref().get::<Dict<'_>>(id) else {
            sig.check = Check::Broken("The version it signed doesn't hold it.".into());
            return sig;
        };
        // What it says it signed, and the signature, as the signed version
        // has them: a later update can't move them.
        let signed_range: Vec<i64> = dict
            .get::<Array<'_>>(b"ByteRange")
            .map(|a| a.iter::<i64>().collect())
            .unwrap_or_default();
        let contents = dict
            .get::<hayro::hayro_syntax::object::String<'_>>(b"Contents")
            .map(|s| s.as_bytes().to_vec());
        let hole = &bytes[parts[0].len() + 1..end - parts[1].len() - 1];
        if signed_range != range || contents.as_deref().is_some_and(|c| c != unhex(hole)) {
            sig.check = Check::Broken(
                "Its record of what it signed was changed after it was signed.".into(),
            );
            return sig;
        }
        let text = |k: &[u8]| {
            dict.get::<hayro::hayro_syntax::object::String<'_>>(k)
                .map(|s| decode_text(s.as_bytes()))
                .filter(|s| !s.trim().is_empty())
        };
        sig.reason = text(b"Reason");
        sig.location = text(b"Location");
        sig.signed_at = text(b"M").and_then(|m| pdf_date(&m));
        if is_certifier {
            sig.certifies = Some(doc_mdp(&dict).unwrap_or(2));
        }
        if let Some(signed) = &signed {
            sig.later = changes(signed, self);
        }
        let sub = dict
            .get::<Name<'_>>(b"SubFilter")
            .map(|n| n.as_str().to_string())
            .unwrap_or_default();
        if !matches!(sub.as_str(), "adbe.pkcs7.detached" | "ETSI.CAdES.detached") {
            sig.check = Check::Unsupported(format!(
                "Signatures of this kind ({sub}) can't be checked yet."
            ));
            return sig;
        }
        let Some(contents) = contents else {
            sig.check = Check::Broken("It holds no signature.".into());
            return sig;
        };
        match verify_cms(&contents, &parts) {
            Ok(v) => {
                sig.signer = Some(v.signer);
                sig.timestamped = v.timestamped;
                if sig.signed_at.is_none() {
                    sig.signed_at = v.signing_time;
                }
            }
            Err((check, signer)) => {
                sig.check = check;
                sig.signer = signer;
            }
        }
        sig
    }
}

/// Follow the form field tree for signed signature fields.
fn walk_fields(
    field: &Dict<'_>,
    parent: &str,
    parent_sig: bool,
    depth: u32,
    seen: &mut HashSet<ObjectIdentifier>,
    out: &mut Vec<(String, ObjectIdentifier)>,
) {
    if depth > MAX_FIELD_DEPTH || out.len() >= MAX_FIELDS || seen.len() >= MAX_FIELDS {
        return;
    }
    if let Some(id) = field.obj_id()
        && !seen.insert(id)
    {
        return;
    }
    let own = field
        .get::<hayro::hayro_syntax::object::String<'_>>(b"T")
        .map(|s| decode_text(s.as_bytes()));
    let name = match (parent.is_empty(), own) {
        (_, None) => parent.to_string(),
        (true, Some(n)) => n,
        (false, Some(n)) => format!("{parent}.{n}"),
    };
    let is_sig = match field.get::<Name<'_>>(b"FT") {
        Some(ft) => ft.as_str() == "Sig",
        None => parent_sig,
    };
    if is_sig && let Some(r) = field.get_ref(b"V") {
        out.push((
            name.clone(),
            ObjectIdentifier::new(r.obj_number, r.gen_number),
        ));
    }
    if let Some(kids) = field.get::<Array<'_>>(b"Kids") {
        for kid in kids.iter::<Dict<'_>>() {
            walk_fields(&kid, &name, is_sig, depth + 1, seen, out);
        }
    }
}

/// A certifying signature's permission, from its `/Reference`.
fn doc_mdp(sig: &Dict<'_>) -> Option<u8> {
    let refs = sig.get::<Array<'_>>(b"Reference")?;
    for r in refs.iter::<Dict<'_>>() {
        if r.get::<Name<'_>>(b"TransformMethod")
            .as_ref()
            .map(Name::as_str)
            == Some("DocMDP")
        {
            let p = r
                .get::<Dict<'_>>(b"TransformParams")
                .and_then(|t| t.get::<i64>(b"P"))
                .unwrap_or(2);
            return Some(p.clamp(1, 3) as u8);
        }
    }
    None
}

/// The signed parts of `bytes` for a `/ByteRange`, and where the signed
/// version ends; `None` unless it is two ranges from the start around one
/// hex string, which is the only shape a signature may have.
///
/// The hole must hold nothing but the signature's hex digits: a wider hole
/// with objects in it is how a signed file is rearranged to show something
/// else while every signed byte still matches. The signed part must end a
/// revision, at `%%EOF`.
fn byte_range<'b>(bytes: &'b [u8], r: &[i64]) -> Option<([&'b [u8]; 2], usize)> {
    let &[a, b, c, d] = r else {
        return None;
    };
    let [a, b, c, d] = [a, b, c, d].map(|v| usize::try_from(v).ok());
    let (a, b, c, d) = (a?, b?, c?, d?);
    let end = c.checked_add(d)?;
    if a != 0 || b >= c || end > bytes.len() {
        return None;
    }
    // The hole must be exactly the `<…>` of the signature.
    if bytes[b] != b'<' || bytes[c - 1] != b'>' {
        return None;
    }
    if !bytes[b + 1..c - 1]
        .iter()
        .all(|x| x.is_ascii_hexdigit() || x.is_ascii_whitespace())
    {
        return None;
    }
    if !bytes[..end].trim_ascii_end().ends_with(b"%%EOF") {
        return None;
    }
    Some(([&bytes[..b], &bytes[c..end]], end))
}

/// The bytes a hex string's digits stand for: whitespace is skipped, and a
/// last odd digit is followed by 0.
fn unhex(digits: &[u8]) -> Vec<u8> {
    let nibbles: Vec<u8> = digits
        .iter()
        .filter_map(|&x| (x as char).to_digit(16).map(|v| v as u8))
        .collect();
    nibbles
        .chunks(2)
        .map(|p| p[0] << 4 | p.get(1).copied().unwrap_or(0))
        .collect()
}

/// `D:YYYYMMDDHHmmSS+HH'mm'` as `YYYY-MM-DD HH:MM +HH:MM`.
fn pdf_date(m: &str) -> Option<String> {
    let s = m.trim().strip_prefix("D:").unwrap_or(m.trim());
    let digits =
        |r: std::ops::Range<usize>| s.get(r).filter(|p| p.bytes().all(|b| b.is_ascii_digit()));
    let (y, mo, d) = (
        digits(0..4)?,
        digits(4..6).unwrap_or("01"),
        digits(6..8).unwrap_or("01"),
    );
    let (h, mi) = (digits(8..10), digits(10..12).unwrap_or("00"));
    let mut out = format!("{y}-{mo}-{d}");
    if let Some(h) = h {
        out.push_str(&format!(" {h}:{mi}"));
        let rest = s.get(14..).or_else(|| s.get(12..)).unwrap_or("");
        let rest = rest.trim_start_matches(|c: char| c.is_ascii_digit());
        match rest.chars().next() {
            Some('Z') => out.push_str(" UTC"),
            Some(sign @ ('+' | '-')) => {
                let tz: String = rest[1..].chars().filter(char::is_ascii_digit).collect();
                if tz.len() >= 2 {
                    let m = tz.get(2..4).unwrap_or("00");
                    out.push_str(&format!(" {sign}{}:{m}", &tz[..2]));
                }
            }
            _ => {}
        }
    }
    Some(out)
}

// ---------- the signature itself ----------

struct Verified {
    signer: Signer,
    signing_time: Option<String>,
    timestamped: bool,
}

const MESSAGE_DIGEST: &str = "1.2.840.113549.1.9.4";
const SIGNING_TIME: &str = "1.2.840.113549.1.9.5";
const TIMESTAMP_TOKEN: &str = "1.2.840.113549.1.9.16.2.14";
const SIGNED_DATA: &str = "1.2.840.113549.1.7.2";

fn oid(s: &str) -> Oid {
    Oid::new_unwrap(s)
}

#[derive(Clone, Copy)]
enum Hash {
    Sha1,
    Sha256,
    Sha384,
    Sha512,
}

impl Hash {
    fn from_oid(o: &Oid) -> Option<Hash> {
        Some(match o.to_string().as_str() {
            "1.3.14.3.2.26" => Hash::Sha1,
            "2.16.840.1.101.3.4.2.1" => Hash::Sha256,
            "2.16.840.1.101.3.4.2.2" => Hash::Sha384,
            "2.16.840.1.101.3.4.2.3" => Hash::Sha512,
            _ => return None,
        })
    }

    fn digest(self, parts: &[&[u8]]) -> Vec<u8> {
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

/// Check a CMS signature over `parts`. On failure, what went wrong and,
/// when it got that far, who it claims to be from.
// Called once per signature, so a large error costs nothing.
#[allow(clippy::result_large_err)]
fn verify_cms(der: &[u8], parts: &[&[u8]]) -> Result<Verified, (Check, Option<Signer>)> {
    let broken = |why: &str| (Check::Broken(why.into()), None);
    let unsupported = |why: &str| (Check::Unsupported(why.into()), None);
    // The hole is padded with zeros after the signature.
    let mut reader = SliceReader::new(der).map_err(|_| broken("It holds no signature."))?;
    let info =
        ContentInfo::decode(&mut reader).map_err(|_| broken("Its signature can't be read."))?;
    let _ = reader.remaining_len();
    if info.content_type != oid(SIGNED_DATA) {
        return Err(unsupported(
            "Its signature is of a kind that can't be checked.",
        ));
    }
    let signed = info
        .content
        .decode_as::<SignedData>()
        .map_err(|_| broken("Its signature can't be read."))?;
    let signer_info = signed
        .signer_infos
        .0
        .iter()
        .next()
        .ok_or_else(|| broken("It holds no signature."))?;
    let certs: Vec<&Certificate> = signed
        .certificates
        .as_ref()
        .map(|set| {
            set.0
                .iter()
                .filter_map(|c| match c {
                    cms::cert::CertificateChoices::Certificate(c) => Some(c),
                    _ => None,
                })
                .collect()
        })
        .unwrap_or_default();
    let cert = certs
        .iter()
        .find(|c| match &signer_info.sid {
            SignerIdentifier::IssuerAndSerialNumber(isn) => {
                c.tbs_certificate.issuer == isn.issuer
                    && c.tbs_certificate.serial_number == isn.serial_number
            }
            SignerIdentifier::SubjectKeyIdentifier(ski) => {
                subject_key_id(c).is_some_and(|k| k == ski.0.as_bytes())
            }
        })
        .ok_or_else(|| broken("It doesn't include the certificate it was made with."))?;
    let signer = describe(cert);
    let with_signer = |check: Check| (check, Some(signer.clone()));
    let hash = Hash::from_oid(&signer_info.digest_alg.oid).ok_or_else(|| {
        with_signer(Check::Unsupported(
            "It uses a hash that can't be checked.".into(),
        ))
    })?;
    let content = hash.digest(parts);
    let mut signing_time = None;
    let message = match &signer_info.signed_attrs {
        Some(attrs) => {
            let mut digest = None;
            for a in attrs.iter() {
                let first = a.values.iter().next();
                if a.oid == oid(MESSAGE_DIGEST) {
                    digest = first
                        .and_then(|v| v.decode_as::<der::asn1::OctetString>().ok())
                        .map(|o| o.as_bytes().to_vec());
                } else if a.oid == oid(SIGNING_TIME) {
                    signing_time = first
                        .and_then(|v| v.to_der().ok())
                        .and_then(|d| x509_cert::time::Time::from_der(&d).ok())
                        .map(utc_time);
                }
            }
            if digest.as_deref() != Some(content.as_slice()) {
                return Err(with_signer(Check::Broken(
                    "The document was changed after it was signed.".into(),
                )));
            }
            hash.digest(&[&attrs
                .to_der()
                .map_err(|_| broken("Its signature can't be read."))?])
        }
        None => content,
    };
    let signature = signer_info.signature.as_bytes();
    let spki = &cert.tbs_certificate.subject_public_key_info;
    let key_alg = spki.algorithm.oid.to_string();
    let ok = match key_alg.as_str() {
        // RSA; PSS signatures name their own algorithm and aren't handled.
        "1.2.840.113549.1.1.1" => {
            let sig_alg = signer_info.signature_algorithm.oid.to_string();
            if sig_alg == "1.2.840.113549.1.1.10" {
                return Err(with_signer(Check::Unsupported(
                    "It uses RSA-PSS, which can't be checked yet.".into(),
                )));
            }
            use rsa::pkcs8::DecodePublicKey as _;
            let key = spki
                .to_der()
                .ok()
                .and_then(|d| rsa::RsaPublicKey::from_public_key_der(&d).ok())
                .ok_or_else(|| {
                    with_signer(Check::Broken("Its certificate's key can't be read.".into()))
                })?;
            key.verify(hash.pkcs1v15(), &message, signature).is_ok()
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
                    matches!((key, sig), (Ok(k), Ok(s)) if k.verify_prehash(&message, &s).is_ok())
                }
                Some("1.3.132.0.34") => {
                    let key = p384::ecdsa::VerifyingKey::from_sec1_bytes(point);
                    let sig = p384::ecdsa::Signature::from_der(signature);
                    matches!((key, sig), (Ok(k), Ok(s)) if k.verify_prehash(&message, &s).is_ok())
                }
                _ => {
                    return Err(with_signer(Check::Unsupported(
                        "It uses a kind of key that can't be checked yet.".into(),
                    )));
                }
            }
        }
        _ => {
            return Err(with_signer(Check::Unsupported(
                "It uses a kind of key that can't be checked yet.".into(),
            )));
        }
    };
    if !ok {
        return Err(with_signer(Check::Broken(
            "Its signature doesn't match its certificate.".into(),
        )));
    }
    let timestamped = signer_info
        .unsigned_attrs
        .as_ref()
        .is_some_and(|u| u.iter().any(|a| a.oid == oid(TIMESTAMP_TOKEN)));
    Ok(Verified {
        signer,
        signing_time,
        timestamped,
    })
}

fn subject_key_id(cert: &Certificate) -> Option<Vec<u8>> {
    let ext = cert
        .tbs_certificate
        .extensions
        .as_ref()?
        .iter()
        .find(|e| e.extn_id == oid("2.5.29.14"))?;
    let inner = der::asn1::OctetString::from_der(ext.extn_value.as_bytes()).ok()?;
    Some(inner.as_bytes().to_vec())
}

/// A certificate as people read it.
fn describe(cert: &Certificate) -> Signer {
    let tbs = &cert.tbs_certificate;
    let cn = name_part(&tbs.subject, "2.5.4.3");
    let org = name_part(&tbs.subject, "2.5.4.10");
    let email = name_part(&tbs.subject, "1.2.840.113549.1.9.1");
    let issuer = name_part(&tbs.issuer, "2.5.4.3")
        .or_else(|| name_part(&tbs.issuer, "2.5.4.10"))
        .unwrap_or_else(|| "an unnamed issuer".into());
    let day = |t: x509_cert::time::Time| t.to_date_time().to_string().chars().take(10).collect();
    let fingerprint = cert
        .to_der()
        .map(|d| hex(&sha2::Sha256::digest(&d)))
        .unwrap_or_default();
    Signer {
        name: cn
            .clone()
            .or_else(|| org.clone())
            .or_else(|| email.clone())
            .unwrap_or_else(|| "an unnamed signer".into()),
        email,
        organization: org,
        issuer,
        self_made: tbs.subject == tbs.issuer,
        valid_from: day(tbs.validity.not_before),
        valid_to: day(tbs.validity.not_after),
        fingerprint,
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// The first value of attribute `oid` in a name, as text.
fn name_part(name: &DName, which: &str) -> Option<String> {
    let which = oid(which);
    for rdn in name.0.iter() {
        for atv in rdn.0.iter() {
            if atv.oid != which {
                continue;
            }
            let v = &atv.value;
            return match v.tag() {
                Tag::Utf8String
                | Tag::PrintableString
                | Tag::Ia5String
                | Tag::TeletexString
                | Tag::VisibleString => Some(String::from_utf8_lossy(v.value()).into_owned()),
                Tag::BmpString => {
                    let units: Vec<u16> = v
                        .value()
                        .as_chunks::<2>()
                        .0
                        .iter()
                        .map(|c| u16::from_be_bytes(*c))
                        .collect();
                    Some(String::from_utf16_lossy(&units))
                }
                _ => None,
            };
        }
    }
    None
}

fn utc_time(t: x509_cert::time::Time) -> String {
    let s = t.to_date_time().to_string(); // YYYY-MM-DDTHH:MM:SSZ
    format!("{} {} UTC", &s[..10], &s[11..16])
}

// ---------- what changed after signing ----------

/// What differs between the signed version and the current one.
fn changes(signed: &Document, now: &Document) -> Changes {
    let a = Snapshot::of(signed);
    let b = Snapshot::of(now);
    Changes {
        pages: a.pages != b.pages,
        comments: a.comments != b.comments,
        forms: a.forms != b.forms,
        signatures: a.signatures != b.signatures,
    }
}

/// Fingerprints of what a document shows, by kind.
struct Snapshot {
    pages: Vec<[u8; 32]>,
    /// Per page, its comments' fingerprints, sorted.
    comments: Vec<Vec<[u8; 32]>>,
    /// Form fields and their widgets, sorted.
    forms: Vec<[u8; 32]>,
    signatures: Vec<[u8; 32]>,
}

impl Snapshot {
    fn of(doc: &Document) -> Snapshot {
        let mut snap = Snapshot {
            pages: Vec::new(),
            comments: Vec::new(),
            forms: Vec::new(),
            signatures: Vec::new(),
        };
        for page in doc.pdf.pages().iter() {
            let mut h = Fingerprint::new();
            h.bytes(b"content");
            h.bytes(page.page_stream().unwrap_or_default());
            let r = page.resources();
            for d in [
                &r.ext_g_states,
                &r.fonts,
                &r.color_spaces,
                &r.properties,
                &r.x_objects,
                &r.patterns,
                &r.shadings,
            ] {
                h.dict(d, 0);
            }
            h.bytes(
                format!(
                    "{:?}{:?}{:?}",
                    page.media_box(),
                    page.crop_box(),
                    page.rotation()
                )
                .as_bytes(),
            );
            snap.pages.push(h.finish());
            let mut comments = Vec::new();
            if let Some(annots) = page.raw().get::<Array<'_>>(b"Annots") {
                for annot in annots.iter::<Dict<'_>>() {
                    let mut h = Fingerprint::new();
                    h.dict(&annot, 0);
                    let print = h.finish();
                    let widget = annot.get::<Name<'_>>(b"Subtype").as_ref().map(Name::as_str)
                        == Some("Widget");
                    if !widget {
                        comments.push(print);
                    } else if is_signature_widget(&annot) {
                        snap.signatures.push(print);
                    } else {
                        snap.forms.push(print);
                    }
                }
            }
            comments.sort_unstable();
            snap.comments.push(comments);
        }
        snap.forms.sort_unstable();
        snap.signatures.sort_unstable();
        snap
    }
}

fn is_signature_widget(annot: &Dict<'_>) -> bool {
    let mut d = annot.clone();
    for _ in 0..MAX_FIELD_DEPTH {
        if let Some(ft) = d.get::<Name<'_>>(b"FT") {
            return ft.as_str() == "Sig";
        }
        match d.get::<Dict<'_>>(b"Parent") {
            Some(p) => d = p,
            None => return false,
        }
    }
    false
}

/// A SHA-256 over objects as they resolve, keys in order, streams decoded.
/// Back-pointers (`/Parent`, `/P`) are not followed: they lead up into the
/// whole document.
struct Fingerprint {
    h: sha2::Sha256,
    budget: usize,
}

impl Fingerprint {
    fn new() -> Self {
        Fingerprint {
            h: sha2::Sha256::new(),
            budget: HASH_BUDGET,
        }
    }

    fn finish(self) -> [u8; 32] {
        self.h.finalize().into()
    }

    fn bytes(&mut self, b: &[u8]) {
        self.h.update((b.len() as u64).to_le_bytes());
        self.h.update(b);
    }

    fn spend(&mut self, depth: u32) -> bool {
        if self.budget == 0 || depth > HASH_DEPTH {
            self.h.update(b"#");
            return false;
        }
        self.budget -= 1;
        true
    }

    fn dict(&mut self, d: &Dict<'_>, depth: u32) {
        if !self.spend(depth) {
            return;
        }
        let mut keys: Vec<Vec<u8>> = d.keys().map(|k| k.as_ref().to_vec()).collect();
        keys.sort_unstable();
        self.h.update(b"<<");
        for k in keys {
            if k == b"Parent" || k == b"P" {
                continue;
            }
            self.bytes(&k);
            if let Some(v) = d.get::<Object<'_>>(&k) {
                self.object(v, depth + 1);
            }
        }
        self.h.update(b">>");
    }

    fn object(&mut self, o: Object<'_>, depth: u32) {
        match o {
            Object::Null(_) => self.h.update(b"n"),
            Object::Boolean(b) => self.h.update(if b { b"t" } else { b"f" }),
            Object::Number(n) => {
                self.h.update(b"#");
                self.h.update(n.as_f64().to_bits().to_le_bytes());
            }
            Object::String(s) => {
                self.h.update(b"(");
                self.bytes(s.as_bytes());
            }
            Object::Name(n) => {
                self.h.update(b"/");
                self.bytes(n.as_ref());
            }
            Object::Dict(d) => self.dict(&d, depth),
            Object::Array(a) => {
                if !self.spend(depth) {
                    return;
                }
                self.h.update(b"[");
                for item in a.iter::<Object<'_>>() {
                    self.object(item, depth + 1);
                }
                self.h.update(b"]");
            }
            Object::Stream(s) => {
                self.dict(s.dict(), depth);
                match s.decoded() {
                    Ok(data) => self.bytes(&data),
                    Err(_) => self.bytes(&s.raw_data()),
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pdf::{Item, Kind, flatten, save};

    fn fixture(name: &str) -> Arc<Vec<u8>> {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("src/pdf/testdata")
            .join(name);
        Arc::new(std::fs::read(path).unwrap())
    }

    fn signatures(bytes: &Arc<Vec<u8>>) -> (Vec<Signature>, Option<u8>) {
        let doc = Document::open(bytes.clone(), "").unwrap();
        (doc.signatures(bytes), doc.certification())
    }

    fn nobody(_: &str) -> bool {
        false
    }

    #[test]
    fn a_valid_signature_checks_out() {
        for (file, who) in [
            ("signed-rsa.pdf", "Test Signer"),
            ("signed-ec.pdf", "Elliptic Signer"),
        ] {
            let bytes = fixture(file);
            let (sigs, certified) = signatures(&bytes);
            assert_eq!(sigs.len(), 1, "{file}");
            let s = &sigs[0];
            assert_eq!(s.check, Check::Valid, "{file}");
            assert_eq!(s.who(), who);
            let signer = s.signer.as_ref().unwrap();
            assert_eq!(signer.email.as_deref(), Some("signer@example.org"));
            assert_eq!(signer.organization.as_deref(), Some("mdedit tests"));
            assert!(signer.self_made);
            assert_eq!(signer.fingerprint.len(), 64);
            assert_eq!(s.field, "Signature1");
            assert_eq!(s.reason.as_deref(), Some("I approve this document"));
            assert_eq!(s.location.as_deref(), Some("Brisbane"));
            assert_eq!(s.signed_at.as_deref(), Some("2026-12-02 16:20 +10:00"));
            assert_eq!(s.signed_len, bytes.len());
            assert!(!s.later.any());
            assert_eq!(certified, None);
            assert_eq!(
                s.status(certified, nobody),
                Status::Good {
                    trusted: false,
                    changed: false
                }
            );
            let fp = signer.fingerprint.clone();
            assert_eq!(
                s.status(certified, |f| f == fp),
                Status::Good {
                    trusted: true,
                    changed: false
                }
            );
        }
    }

    #[test]
    fn a_changed_byte_breaks_it() {
        let mut bytes = fixture("signed-rsa.pdf").to_vec();
        // "Contract" becomes "Contrast", in the signed part.
        let at = bytes.windows(8).position(|w| w == b"Contract").unwrap();
        bytes[at + 6] = b's';
        let bytes = Arc::new(bytes);
        let (sigs, _) = signatures(&bytes);
        assert_eq!(
            sigs[0].check,
            Check::Broken("The document was changed after it was signed.".into())
        );
        assert!(matches!(sigs[0].status(None, nobody), Status::Bad(_)));
        // Still says who it claims to be from.
        assert_eq!(sigs[0].who(), "Test Signer");
    }

    #[test]
    fn comments_added_after_signing_are_allowed_unless_certified_against() {
        let tick = Item::new(0, Kind::Tick, (100., 100.), 20.);
        for (file, allowed) in [
            ("signed-rsa.pdf", true),
            ("certified-p2.pdf", false),
            ("certified-p1.pdf", false),
        ] {
            let original = fixture(file);
            let added = Arc::new(save(&original, std::slice::from_ref(&tick)).unwrap());
            let (sigs, certified) = signatures(&added);
            let s = &sigs[0];
            assert_eq!(s.check, Check::Valid, "{file}: still a valid signature");
            assert_eq!(s.signed_len, original.len(), "{file}");
            assert_eq!(
                s.later,
                Changes {
                    comments: true,
                    ..Changes::default()
                },
                "{file}"
            );
            match s.status(certified, nobody) {
                Status::Good { changed, .. } => assert!(allowed && changed, "{file}"),
                Status::Bad(why) => assert!(!allowed, "{file}: {why}"),
                other => panic!("{file}: {other:?}"),
            }
        }
    }

    #[test]
    fn certification_is_read() {
        let (sigs, certified) = signatures(&fixture("certified-p1.pdf"));
        assert_eq!(certified, Some(1));
        assert_eq!(sigs[0].certifies, Some(1));
        assert_eq!(signatures(&fixture("certified-p2.pdf")).1, Some(2));
    }

    #[test]
    fn making_items_permanent_changes_the_signed_pages() {
        let original = fixture("signed-rsa.pdf");
        let tick = Item::new(0, Kind::Tick, (100., 100.), 20.);
        let flat = Arc::new(flatten(&original, &[tick]).unwrap());
        let (sigs, certified) = signatures(&flat);
        assert!(sigs[0].later.pages);
        assert_eq!(
            sigs[0].status(certified, nobody),
            Status::Bad("The pages were changed after it was signed.".into())
        );
    }

    #[test]
    fn a_range_that_doesnt_fit_is_broken_not_a_crash() {
        let bytes = [b"x".repeat(100), b"<00>%%EOF".to_vec()].concat();
        for r in [
            vec![0, 10, 5, 10],
            vec![0, 100, 104, 1_000],
            vec![0, 100, 104, i64::MAX],
            vec![-1, 100, 104, 0],
            vec![0, 99, 104, 0],
            vec![0, 100],
            // Not ending a revision.
            vec![0, 100, 104, 2],
        ] {
            assert!(byte_range(&bytes, &r).is_none(), "{r:?}");
        }
        let (parts, end) = byte_range(&bytes, &[0, 100, 104, 5]).unwrap();
        assert_eq!((parts[0].len(), parts[1].len(), end), (100, 5, 109));
        // A hole with anything but hex digits in it.
        let wide = [b"x".repeat(100), b"<00 1 0 obj>%%EOF".to_vec()].concat();
        assert!(byte_range(&wide, &[0, 100, 112, 5]).is_none());
    }

    #[test]
    fn hex_reads_as_pdf_writes_it() {
        assert_eq!(unhex(b"0A ff\n1"), [0x0a, 0xff, 0x10]);
        assert_eq!(unhex(b""), [] as [u8; 0]);
    }

    /// The signed bytes moved down the file, with the space they left (now
    /// inside the hole) holding new pages: every signed byte matches, but
    /// the hole doesn't hold only the signature.
    #[test]
    fn a_rearranged_signed_file_is_broken() {
        let original = fixture("signed-rsa.pdf").to_vec();
        let doc = Document::open(Arc::new(original.clone()), "").unwrap();
        let sig = &doc.signatures(&original)[0];
        assert_eq!(sig.check, Check::Valid);
        // Find the hole: the `<…>` the range leaves out.
        let text = String::from_utf8_lossy(&original);
        let at = text.find("/ByteRange").unwrap();
        let nums: Vec<usize> = text[at..]
            .split(|c: char| !c.is_ascii_digit())
            .filter(|t| !t.is_empty())
            .take(4)
            .map(|t| t.parse().unwrap())
            .collect();
        let (b, c) = (nums[1], nums[2]);
        let injected = b"> 99 0 obj (forged) endobj xref 0 1 0000000000 65535 f >";
        let mut wrapped = original[..c - 1].to_vec();
        wrapped.extend_from_slice(injected);
        let c2 = wrapped.len();
        wrapped.extend_from_slice(&original[c..]);
        let d = original.len() - c;
        // Every signed byte matches, so only the hole check can catch it.
        assert_eq!(&wrapped[..b], &original[..b]);
        assert_eq!(&wrapped[c2..c2 + d], &original[c..]);
        assert!(byte_range(&wrapped, &[0, b as i64, c2 as i64, d as i64]).is_none());
    }

    #[test]
    fn dates_read_as_people_write_them() {
        assert_eq!(
            pdf_date("D:20261202162000+10'00'").as_deref(),
            Some("2026-12-02 16:20 +10:00")
        );
        assert_eq!(
            pdf_date("D:20261202062000Z").as_deref(),
            Some("2026-12-02 06:20 UTC")
        );
        assert_eq!(pdf_date("D:2026").as_deref(), Some("2026-01-01"));
        assert_eq!(pdf_date("nonsense"), None);
    }

    #[test]
    fn an_unsigned_document_has_no_signatures() {
        let pdf = Arc::new(crate::pdf::write::one_page(10., 10., "<< >>", b""));
        let doc = Document::open(pdf.clone(), "").unwrap();
        assert!(!doc.is_signed());
        assert!(doc.signatures(&pdf).is_empty());
        assert_eq!(doc.certification(), None);
    }
}
