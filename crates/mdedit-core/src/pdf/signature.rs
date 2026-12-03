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
//!    form filling, or comments too, or nothing. The permission in force
//!    for a signature is read from the version it signed, so a later
//!    update can't loosen it.
//!
//! Who the signer *is* is a separate question of trust, which the caller
//! answers (see [`Signature::status`]): a certificate anyone can make says
//! nothing about identity until someone decides to trust it.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use cms::content_info::ContentInfo;
use cms::signed_data::{SignedData, SignerIdentifier};
use der::asn1::ObjectIdentifier as Oid;
use der::{Decode, Encode, Reader, SliceReader, Tag, Tagged};
use hayro::hayro_syntax::object::{Array, Dict, MaybeRef, Name, Object, ObjectIdentifier};
use hayro::hayro_syntax::xref::XRef;
use sha2::Digest as _;
use x509_cert::Certificate;
use x509_cert::name::Name as DName;

use super::revocation::{self, Evidence, Fetch, OnlineCheck, Revocation};
use super::timestamp::Timestamp;
use super::trust::{CertPath, Hash, Trust, hex, verify_prehash};

use super::{Document, decode_text};

/// Signature fields one document may have before the rest are ignored.
const MAX_FIELDS: usize = 10_000;
/// How deep the form field tree is followed.
const MAX_FIELD_DEPTH: u32 = 32;
/// Signatures checked in one document; past this the rest are ignored.
const MAX_SIGNATURES: usize = 32;
/// Objects read to fingerprint one version of a document, and how deeply
/// nested. Past either, what changed can't be told, and is reported so.
const HASH_BUDGET: usize = 1_000_000;
const HASH_DEPTH: u32 = 256;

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
    /// What the document holds beyond its pages: which layers show,
    /// attachments, scripts, form settings.
    pub document: bool,
    /// A signature that was there when this one was made has gone.
    pub removed: bool,
    /// Comments: text, marks, ink, any annotation not part of a form, and
    /// form fields added or taken away.
    pub comments: bool,
    /// Form fields that were there filled in.
    pub forms: bool,
    /// Signed again by someone (or the same person).
    pub signatures: bool,
    /// Too much to compare: whether it changed can't be told.
    pub unknown: bool,
}

impl Changes {
    pub fn any(&self) -> bool {
        self.pages
            || self.document
            || self.removed
            || self.comments
            || self.forms
            || self.signatures
            || self.unknown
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

/// Who made a signature.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SignatureKind {
    /// A person, with a Digital ID.
    #[default]
    Person,
    /// A timestamp service, over the whole document: a document timestamp,
    /// added so the signatures before it can be checked for years to come.
    Timestamp,
}

/// One signature in a document.
#[derive(Clone, Debug, PartialEq)]
pub struct Signature {
    pub kind: SignatureKind,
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
    /// The certification in force when it was signed, as the version it
    /// signed has it (see `certifies`).
    pub allows: Option<u8>,
    /// A timestamp from a timestamp service, checked.
    pub timestamp: Option<Timestamp>,
    /// The signer's certificate and the issuers it was shown to come from.
    pub path: CertPath,
    /// When the signer's certificate is valid, in seconds since 1970.
    pub valid: Option<(i64, i64)>,
    /// The signer's certificate (DER), for trusting it.
    pub certificate: Option<Vec<u8>>,
    /// Whether its Digital ID (or an issuer above it) was revoked, as far
    /// as answers stored in the document say; asking online replaces it.
    pub revocation: Revocation,
    /// Document timestamps added after it, over it: each shows it existed
    /// by its time.
    pub stamped_later: Vec<Timestamp>,
}

/// How a signature stands, all things considered.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Status {
    /// Unchanged since signing (or changed only in ways the signer
    /// allowed: `changed`), by someone trusted or not. `note` says why the
    /// identity can't be vouched for beyond not being trusted (an expired
    /// Digital ID, say).
    Good {
        trusted: bool,
        changed: bool,
        note: Option<String>,
    },
    /// Broken, or changed in a way the signer didn't allow. Says how.
    Bad(String),
    /// Can't be checked.
    Unknown(String),
}

fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

impl Signature {
    /// How this signature stands now, given which certificates are trusted.
    pub fn status(&self, trust: &Trust) -> Status {
        self.status_at(trust, unix_now())
    }

    /// When it was signed, by a timestamp that checks out from a service
    /// that is recognised (seconds since 1970).
    pub fn trusted_time(&self, trust: &Trust) -> Option<i64> {
        self.timestamp
            .as_ref()
            .filter(|ts| trusted(ts, trust))
            .map(|ts| ts.at)
    }

    /// The earliest trusted time it is shown to have existed by: its own
    /// timestamp's, or a later document timestamp's over it.
    pub fn existed_by(&self, trust: &Trust) -> Option<i64> {
        let later = self
            .stamped_later
            .iter()
            .filter(|ts| trusted(ts, trust))
            .map(|ts| ts.at);
        self.trusted_time(trust).into_iter().chain(later).min()
    }

    /// Is its signer trusted, or issued by someone trusted, at the trusted
    /// time it existed by, else at `now`?
    pub fn vouched_at(&self, trust: &Trust, now: i64) -> bool {
        // A timestamp service's certificate, trusted for its times, says
        // nothing about who signed.
        if self.kind == SignatureKind::Person
            && self
                .certificate
                .as_deref()
                .is_some_and(super::trust::for_timestamps_only)
        {
            return false;
        }
        let at = self.existed_by(trust).unwrap_or(now);
        trust.vouches_for(&self.path, at) || trust.eu_signer(&self.path, at).is_some()
    }

    /// The EU trusted list that vouches for its signer, if one does (and
    /// the person didn't trust them some other way first).
    pub fn eu_vouch(&self, trust: &Trust) -> Option<super::eu_list::Vouch> {
        if self.kind != SignatureKind::Person {
            return None;
        }
        let at = self.existed_by(trust).unwrap_or_else(unix_now);
        trust.eu_signer(&self.path, at)
    }

    /// Likewise, now.
    pub fn vouched(&self, trust: &Trust) -> bool {
        self.vouched_at(trust, unix_now())
    }

    /// How this signature stands at `now` (seconds since 1970).
    pub fn status_at(&self, trust: &Trust, now: i64) -> Status {
        match &self.check {
            Check::Broken(why) => return Status::Bad(why.clone()),
            Check::Unsupported(why) => return Status::Unknown(why.clone()),
            Check::Valid => {}
        }
        let l = self.later;
        if self.kind == SignatureKind::Timestamp {
            // It vouches for when, not for what may change after.
            let trusted = self.trusted_time(trust).is_some();
            return Status::Good {
                trusted,
                changed: l.any(),
                note: (!trusted)
                    .then(|| "a timestamp service mdedit doesn't recognise".to_string()),
            };
        }
        let allows = self.allows.unwrap_or(3);
        if l.unknown {
            return Status::Unknown(
                "The document is too complex to tell what changed after it was signed.".into(),
            );
        }
        if l.pages {
            return Status::Bad("The pages were changed after it was signed.".into());
        }
        if l.removed {
            return Status::Bad("A signature was removed after it was signed.".into());
        }
        if l.document {
            return Status::Bad(
                "The document's settings, attachments or scripts were changed after it was \
                 signed."
                    .into(),
            );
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
        // A revoked Digital ID (or issuer) can't vouch for a signature,
        // unless a trusted time shows it was made before the revocation.
        if let (Some(problem), Revocation::Revoked { at, .. }) =
            (self.revocation.problem(), &self.revocation)
            && self.existed_by(trust).is_none_or(|t| t >= *at)
        {
            return Status::Bad(problem);
        }
        // Was the Digital ID valid when it signed? A trusted time says when
        // that was; without one, all that can be known is whether it is
        // valid now.
        let mut note = None;
        if let (Some((from, to)), Some(signer)) = (self.valid, &self.signer) {
            match self.trusted_time(trust) {
                Some(at) if at < from || at > to => {
                    return Status::Bad(format!(
                        "It was signed when its Digital ID wasn't valid (valid {} to {}).",
                        signer.valid_from, signer.valid_to
                    ));
                }
                Some(_) => {}
                // A later document timestamp shows it existed while its
                // Digital ID was valid.
                None if self
                    .existed_by(trust)
                    .is_some_and(|by| (from..=to).contains(&by)) => {}
                None if now > to => {
                    note = Some(format!(
                        "its Digital ID expired on {}, and no trusted time shows it was signed \
                         before then",
                        signer.valid_to
                    ));
                }
                None if now < from => {
                    note = Some(format!(
                        "its Digital ID isn't valid until {}",
                        signer.valid_from
                    ));
                }
                None => {}
            }
        }
        Status::Good {
            trusted: note.is_none() && self.vouched_at(trust, now),
            changed: l.any(),
            note,
        }
    }

    /// Ask the issuers online whether its Digital ID, or an issuer above
    /// it, was revoked, at `now` (seconds since 1970).
    pub fn check_online(&self, fetch: Fetch<'_>, now: i64) -> OnlineCheck {
        revocation::check_online(&self.path.certificates(), fetch, now)
    }

    /// The signer's name (a timestamp service's, for a document
    /// timestamp), or a stand-in.
    pub fn who(&self) -> &str {
        if self.kind == SignatureKind::Timestamp
            && let Some(ts) = &self.timestamp
        {
            return &ts.service;
        }
        self.signer
            .as_ref()
            .map(|s| s.name.as_str())
            .unwrap_or("an unknown signer")
    }
}

/// Does a timestamp check out, from a service that is recognised or
/// trusted?
fn trusted(ts: &Timestamp, trust: &Trust) -> bool {
    ts.check == Check::Valid
        && (ts.known
            || trust.vouches_for(&ts.path, ts.at)
            || trust.eu_timestamp(&ts.path, ts.at).is_some())
}

impl Document {
    /// Does it have any signed signature fields? Cheap: nothing is checked.
    pub fn is_signed(&self) -> bool {
        !self.signature_fields().is_empty()
    }

    /// Every signature, checked. `bytes` are the file this was opened
    /// from.
    pub fn signatures(&self, bytes: &[u8]) -> Vec<Signature> {
        let fields = self.signature_fields();
        let mut versions = Versions {
            bytes,
            now: None,
            signed: HashMap::new(),
            stamps: self.valid_stamps(bytes, &fields),
        };
        let stored = self.stored_evidence();
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for (field, id) in fields {
            if out.len() >= MAX_SIGNATURES {
                break;
            }
            // Fields sharing one signature are one signature.
            if !seen.insert(id) {
                continue;
            }
            let Some(dict) = self.pdf.xref().get::<Dict<'_>>(id) else {
                continue;
            };
            out.push(self.check_one(&mut versions, field, id, &dict, &stored));
        }
        // Each document timestamp shows that what it covers existed by
        // its time.
        let stamps: Vec<(usize, Timestamp)> = out
            .iter()
            .filter(|s| s.kind == SignatureKind::Timestamp && s.check == Check::Valid)
            .filter_map(|s| Some((s.signed_len, s.timestamp.clone()?)))
            .collect();
        for s in &mut out {
            s.stamped_later = stamps
                .iter()
                .filter(|(len, _)| *len > s.signed_len)
                .map(|(_, ts)| ts.clone())
                .collect();
        }
        out
    }

    /// The revocation answers and certificates kept in the document's
    /// security store (`/DSS`) for checking its signatures later.
    pub fn stored_evidence(&self) -> Evidence {
        let mut out = Evidence::default();
        let xref = self.pdf.xref();
        let Some(dss) = xref
            .get::<Dict<'_>>(xref.root_id())
            .and_then(|c| c.get::<Dict<'_>>(b"DSS"))
        else {
            return out;
        };
        let streams = |key: &[u8]| -> Vec<Vec<u8>> {
            dss.get::<Array<'_>>(key)
                .map(|a| {
                    a.iter::<hayro::hayro_syntax::object::Stream<'_>>()
                        .take(64)
                        .filter_map(|s| s.decoded().ok().map(|d| d.to_vec()))
                        .collect()
                })
                .unwrap_or_default()
        };
        for d in streams(b"OCSPs") {
            out.add_ocsp(&d);
        }
        for d in streams(b"CRLs") {
            out.add_crl(&d);
        }
        for d in streams(b"Certs") {
            out.add_cert(&d);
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
        versions: &mut Versions<'_>,
        field: String,
        id: ObjectIdentifier,
        dict: &Dict<'_>,
        stored: &Evidence,
    ) -> Signature {
        let bytes = versions.bytes;
        let mut sig = Signature {
            kind: SignatureKind::Person,
            field,
            signer: None,
            signed_at: None,
            reason: None,
            location: None,
            check: Check::Valid,
            signed_len: 0,
            later: Changes::default(),
            certifies: None,
            allows: None,
            timestamp: None,
            path: CertPath::default(),
            valid: None,
            certificate: None,
            revocation: Revocation::NotChecked,
            stamped_later: Vec::new(),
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
        let later = end < bytes.len();
        if later && !versions.open(end) {
            sig.check = Check::Broken("The version it signed can't be read.".into());
            return sig;
        }
        let at_signing = versions.signed.get(&end).and_then(|v| v.as_ref());
        let at_signing = at_signing.map_or(self, |(d, _)| d);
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
        // The certification in force then, from the version signed.
        let xref = at_signing.pdf.xref();
        let certifier = xref
            .get::<Dict<'_>>(xref.root_id())
            .and_then(|c| c.get::<Dict<'_>>(b"Perms"))
            .and_then(|p| p.get_ref(b"DocMDP"))
            .map(|r| ObjectIdentifier::new(r.obj_number, r.gen_number));
        if let Some(cert) = certifier {
            sig.allows = Some(
                xref.get::<Dict<'_>>(cert)
                    .and_then(|d| doc_mdp(&d))
                    .unwrap_or(2),
            );
            if cert == id {
                sig.certifies = sig.allows;
            }
        }
        let sub = dict
            .get::<Name<'_>>(b"SubFilter")
            .map(|n| n.as_str().to_string())
            .unwrap_or_default();
        if sub == "ETSI.RFC3161" {
            return self.check_document_timestamp(versions, sig, contents, &parts, later);
        }
        if !matches!(sub.as_str(), "adbe.pkcs7.detached" | "ETSI.CAdES.detached") {
            sig.check = Check::Unsupported(format!(
                "Signatures of this kind ({sub}) can't be checked yet."
            ));
            return sig;
        }
        if later {
            sig.later = versions.changes(end, self);
        }
        let Some(contents) = contents else {
            sig.check = Check::Broken("It holds no signature.".into());
            return sig;
        };
        match verify_cms(&contents, &parts, stored) {
            Ok(v) => {
                sig.signer = Some(v.signer);
                sig.timestamp = v.timestamp;
                sig.path = v.path;
                sig.valid = v.valid;
                sig.certificate = Some(v.certificate);
                sig.revocation = v.revocation;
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

impl Document {
    /// The document timestamps (their signature objects) among `fields`
    /// that check out over the file around them.
    fn valid_stamps(
        &self,
        bytes: &[u8],
        fields: &[(String, ObjectIdentifier)],
    ) -> HashSet<ObjectIdentifier> {
        let xref = self.pdf.xref();
        let mut out = HashSet::new();
        for (_, id) in fields.iter().take(MAX_SIGNATURES) {
            let Some(dict) = xref.get::<Dict<'_>>(*id) else {
                continue;
            };
            if dict
                .get::<Name<'_>>(b"SubFilter")
                .as_ref()
                .map(Name::as_str)
                != Some("ETSI.RFC3161")
            {
                continue;
            }
            let range: Vec<i64> = dict
                .get::<Array<'_>>(b"ByteRange")
                .map(|a| a.iter::<i64>().collect())
                .unwrap_or_default();
            let Some((parts, _)) = byte_range(bytes, &range) else {
                continue;
            };
            let contents = dict
                .get::<hayro::hayro_syntax::object::String<'_>>(b"Contents")
                .map(|s| s.as_bytes().to_vec());
            let token = contents.as_deref().and_then(|c| {
                SliceReader::new(c)
                    .ok()?
                    .tlv_bytes()
                    .ok()
                    .map(<[u8]>::to_vec)
            });
            if let Some(token) = token
                && super::timestamp::check_document(&token, &parts).check == Check::Valid
            {
                out.insert(*id);
            }
        }
        out
    }

    /// A document timestamp: a timestamp service's token over the file
    /// around it.
    fn check_document_timestamp(
        &self,
        versions: &mut Versions<'_>,
        mut sig: Signature,
        contents: Option<Vec<u8>>,
        parts: &[&[u8]],
        later: bool,
    ) -> Signature {
        sig.kind = SignatureKind::Timestamp;
        if later {
            sig.later = versions.changes(sig.signed_len, self);
        }
        // The hole is padded with zeros after the token.
        let token = contents.as_deref().and_then(|c| {
            SliceReader::new(c)
                .ok()?
                .tlv_bytes()
                .ok()
                .map(<[u8]>::to_vec)
        });
        let Some(token) = token else {
            sig.check = Check::Broken("It holds no timestamp.".into());
            return sig;
        };
        let ts = super::timestamp::check_document(&token, parts);
        sig.check = ts.check.clone();
        sig.signer = ts.certificate.as_deref().and_then(describe_certificate);
        sig.signed_at = (!ts.shown.is_empty()).then(|| ts.shown.clone());
        sig.path = ts.path.clone();
        sig.certificate = ts.certificate.clone();
        sig.timestamp = Some(ts);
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
pub(super) fn doc_mdp(sig: &Dict<'_>) -> Option<u8> {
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
    path: CertPath,
    valid: Option<(i64, i64)>,
    certificate: Vec<u8>,
    timestamp: Option<Timestamp>,
    revocation: Revocation,
}

const MESSAGE_DIGEST: &str = "1.2.840.113549.1.9.4";
const SIGNING_TIME: &str = "1.2.840.113549.1.9.5";
pub(super) const TIMESTAMP_TOKEN: &str = "1.2.840.113549.1.9.16.2.14";
const SIGNED_DATA: &str = "1.2.840.113549.1.7.2";

fn oid(s: &str) -> Oid {
    Oid::new_unwrap(s)
}

/// A CMS signature, checked.
pub(super) struct Checked {
    /// The certificate it was made with.
    pub cert: Certificate,
    /// Every certificate it carries.
    pub certs: Vec<Certificate>,
    pub signing_time: Option<String>,
    /// The signature value.
    pub value: Vec<u8>,
    /// A timestamp on it, as carried (not checked).
    pub token: Option<Vec<u8>>,
    /// Revocation answers signed with it (Adobe's attribute), as carried.
    pub archival: Option<Vec<u8>>,
}

/// Check the (first) signature in `signed` over `parts`. On failure, what
/// went wrong and, when it got that far, who it claims to be from.
// Called once per signature, so a large error costs nothing.
#[allow(clippy::result_large_err)]
pub(super) fn check_signed_data(
    signed: &SignedData,
    parts: &[&[u8]],
) -> Result<Checked, (Check, Option<Signer>)> {
    let broken = |why: &str| (Check::Broken(why.into()), None);
    let signer_info = signed
        .signer_infos
        .0
        .iter()
        .next()
        .ok_or_else(|| broken("It holds no signature."))?;
    let certs: Vec<Certificate> = signed
        .certificates
        .as_ref()
        .map(|set| {
            set.0
                .iter()
                .filter_map(|c| match c {
                    cms::cert::CertificateChoices::Certificate(c) => Some(c.clone()),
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
        .cloned()
        .ok_or_else(|| broken("It doesn't include the certificate it was made with."))?;
    let signer = describe(&cert);
    let with_signer = |check: Check| (check, Some(signer.clone()));
    let hash = Hash::from_oid(&signer_info.digest_alg.oid).ok_or_else(|| {
        with_signer(Check::Unsupported(
            "It uses a hash that can't be checked.".into(),
        ))
    })?;
    let content = hash.digest(parts);
    let mut signing_time = None;
    let mut archival = None;
    let message = match &signer_info.signed_attrs {
        Some(attrs) => {
            let mut digest = None;
            for a in attrs.iter() {
                let first = a.values.iter().next();
                if a.oid == oid(MESSAGE_DIGEST) {
                    digest = first
                        .and_then(|v| v.decode_as::<der::asn1::OctetString>().ok())
                        .map(|o| o.as_bytes().to_vec());
                } else if a.oid == oid(revocation::ARCHIVAL) {
                    archival = first.and_then(|v| v.to_der().ok());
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
    let value = signer_info.signature.as_bytes();
    let ok = verify_prehash(
        &cert.tbs_certificate.subject_public_key_info,
        &signer_info.signature_algorithm.oid,
        hash,
        &message,
        value,
    )
    .map_err(with_signer)?;
    if !ok {
        return Err(with_signer(Check::Broken(
            "Its signature doesn't match its certificate.".into(),
        )));
    }
    let token = signer_info
        .unsigned_attrs
        .as_ref()
        .and_then(|u| u.iter().find(|a| a.oid == oid(TIMESTAMP_TOKEN)))
        .and_then(|a| a.values.iter().next())
        .and_then(|v| v.to_der().ok());
    Ok(Checked {
        cert,
        certs,
        signing_time,
        value: value.to_vec(),
        token,
        archival,
    })
}

/// Check a PDF signature's CMS over `parts`.
#[allow(clippy::result_large_err)]
fn verify_cms(
    der: &[u8],
    parts: &[&[u8]],
    stored: &Evidence,
) -> Result<Verified, (Check, Option<Signer>)> {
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
    let c = check_signed_data(&signed, parts)?;
    let v = &c.cert.tbs_certificate.validity;
    let secs = |t: x509_cert::time::Time| t.to_unix_duration().as_secs() as i64;
    let path = CertPath::of(&c.cert, &c.certs);
    let mut evidence = stored.clone();
    if let Some(a) = &c.archival {
        evidence.add_archival(a);
    }
    let revocation = revocation::judge(&path.certificates(), &c.certs, &evidence, None);
    Ok(Verified {
        signer: describe(&c.cert),
        signing_time: c.signing_time,
        revocation,
        path,
        valid: Some((secs(v.not_before), secs(v.not_after))),
        certificate: c.cert.to_der().unwrap_or_default(),
        timestamp: c.token.map(|t| super::timestamp::check(&t, &c.value)),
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

/// A DER certificate as people read it, if it is one.
pub fn describe_certificate(der: &[u8]) -> Option<Signer> {
    Certificate::from_der(der).ok().map(|c| describe(&c))
}

/// A certificate as people read it.
pub(super) fn describe(cert: &Certificate) -> Signer {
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

/// The strictest certification any signature was made under: what the
/// document permits now.
pub fn certification(signatures: &[Signature]) -> Option<u8> {
    signatures.iter().filter_map(|s| s.allows).min()
}

/// The signed versions of one file, each read and fingerprinted once
/// however many signatures share it, and the file as it is now.
struct Versions<'b> {
    bytes: &'b [u8],
    now: Option<Snapshot>,
    /// By where the version ends; `None` if it couldn't be read.
    signed: HashMap<usize, Option<(Document, Option<Snapshot>)>>,
    /// Document timestamps that check out, by their signature objects.
    stamps: HashSet<ObjectIdentifier>,
}

impl Versions<'_> {
    /// Read the version ending at `end`: false if it can't be.
    fn open(&mut self, end: usize) -> bool {
        let bytes = self.bytes;
        self.signed
            .entry(end)
            .or_insert_with(|| {
                Document::open(Arc::new(bytes[..end].to_vec()), "")
                    .ok()
                    .map(|d| (d, None))
            })
            .is_some()
    }

    /// What differs between the version ending at `end` and `now`.
    fn changes(&mut self, end: usize, now: &Document) -> Changes {
        let stamps = &self.stamps;
        let now = self.now.get_or_insert_with(|| Snapshot::of(now, stamps));
        let Some(Some((doc, snap))) = self.signed.get_mut(&end) else {
            return Changes {
                unknown: true,
                ..Changes::default()
            };
        };
        let then = snap.get_or_insert_with(|| Snapshot::of(doc, stamps));
        then.against(now)
    }
}

/// Fingerprints of what a document shows, by kind.
struct Snapshot {
    /// Each page: its drawing and everything about it but its comments.
    pages: Vec<[u8; 32]>,
    /// The document beyond its pages: the catalog, less what is expected
    /// to change (the form field list, metadata, validation data).
    document: [u8; 32],
    /// Per page, its comments' fingerprints, sorted.
    comments: Vec<Vec<[u8; 32]>>,
    /// Form field widgets, by object, and any written in place.
    forms: HashMap<ObjectIdentifier, [u8; 32]>,
    loose_forms: Vec<[u8; 32]>,
    /// Signature widgets, the same way.
    signatures: HashMap<ObjectIdentifier, [u8; 32]>,
    loose_signatures: Vec<[u8; 32]>,
    /// Signature widgets that are unseen document timestamps: adding one
    /// (with validation data) is no change, whatever a signer allowed.
    stamps: HashSet<ObjectIdentifier>,
    /// All of it was read: nothing was cut short.
    complete: bool,
}

/// Catalog entries that may change without changing what the document is.
const CATALOG_SKIP: &[&[u8]] = &[
    b"Pages",          // fingerprinted page by page
    b"AcroForm",       // fingerprinted less its field list
    b"Metadata",       // rewritten by many apps on any save
    b"DSS",            // validation data added for long-term signatures
    b"Extensions",     // which PDF features later updates use
    b"Version",        // the same
    b"Outlines",       // walked on their own: they can be long chains
    b"StructTreeRoot", // tags for screen readers, rewritten by signing; no actions
    b"MarkInfo",       // flags
    b"PieceInfo",      // apps' private data
];
/// An outline item's links to its neighbours, followed by the walk.
const OUTLINE_LINKS: &[&[u8]] = &[b"Parent", b"Prev", b"Next", b"First", b"Last"];
/// Form settings that change when a field is filled or signed.
const ACROFORM_SKIP: &[&[u8]] = &[b"Fields", b"SigFlags", b"DR"];
/// Page entries fingerprinted on their own (comments), or that only lead
/// back up the page tree.
const PAGE_SKIP: &[&[u8]] = &[b"Annots", b"Parent"];

impl Snapshot {
    /// `stamps`: the document timestamps that check out.
    fn of(doc: &Document, stamps: &HashSet<ObjectIdentifier>) -> Snapshot {
        let xref = doc.pdf.xref();
        let pages = doc.pdf.pages();
        let page_ids: HashSet<ObjectIdentifier> =
            pages.iter().filter_map(|p| p.raw().obj_id()).collect();
        let mut f = Fingerprint::new(xref, page_ids);
        let mut snap = Snapshot {
            pages: Vec::new(),
            document: [0; 32],
            comments: Vec::new(),
            forms: HashMap::new(),
            loose_forms: Vec::new(),
            signatures: HashMap::new(),
            loose_signatures: Vec::new(),
            stamps: HashSet::new(),
            complete: true,
        };
        for page in pages.iter() {
            let mut h = sha2::Sha256::new();
            f.dict_without(&mut h, page.raw(), PAGE_SKIP, 0);
            // What the page takes from the page tree above it.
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
                f.dict(&mut h, d, 0);
            }
            h.update(
                format!(
                    "{:?}{:?}{:?}",
                    page.media_box(),
                    page.crop_box(),
                    page.rotation()
                )
                .as_bytes(),
            );
            snap.pages.push(h.finalize().into());
            let mut comments = Vec::new();
            if let Some(annots) = page.raw().get::<Array<'_>>(b"Annots") {
                for entry in annots.raw_iter() {
                    let (id, annot) = match entry {
                        MaybeRef::Ref(r) => {
                            let id = ObjectIdentifier::from(r);
                            (Some(id), xref.get::<Dict<'_>>(id))
                        }
                        MaybeRef::NotRef(Object::Dict(d)) => (None, Some(d)),
                        MaybeRef::NotRef(_) => (None, None),
                    };
                    let Some(annot) = annot else {
                        continue;
                    };
                    let print = match id {
                        Some(id) => f.object_digest(id, 0),
                        None => {
                            let mut h = sha2::Sha256::new();
                            f.dict(&mut h, &annot, 0);
                            h.finalize().into()
                        }
                    };
                    let widget = annot.get::<Name<'_>>(b"Subtype").as_ref().map(Name::as_str)
                        == Some("Widget");
                    let (by_id, loose) = if !widget {
                        comments.push(print);
                        continue;
                    } else if is_signature_widget(&annot) {
                        if let Some(id) = id
                            && is_unseen_timestamp(&annot, stamps)
                        {
                            snap.stamps.insert(id);
                        }
                        (&mut snap.signatures, &mut snap.loose_signatures)
                    } else {
                        (&mut snap.forms, &mut snap.loose_forms)
                    };
                    match id {
                        Some(id) => {
                            by_id.insert(id, print);
                        }
                        None => loose.push(print),
                    }
                }
            }
            comments.sort_unstable();
            snap.comments.push(comments);
        }
        let mut h = sha2::Sha256::new();
        if let Some(catalog) = xref.get::<Dict<'_>>(xref.root_id()) {
            f.dict_without(&mut h, &catalog, CATALOG_SKIP, 0);
            if let Some(outlines) = catalog.get::<Dict<'_>>(b"Outlines") {
                h.update(b"Outlines");
                f.outlines(&mut h, &outlines);
            }
            if let Some(form) = catalog.get::<Dict<'_>>(b"AcroForm") {
                h.update(b"AcroForm");
                f.dict_without(&mut h, &form, ACROFORM_SKIP, 0);
            }
        }
        snap.document = h.finalize().into();
        snap.loose_forms.sort_unstable();
        snap.loose_signatures.sort_unstable();
        snap.complete = f.complete;
        snap
    }

    /// What changed from this version to `now`.
    fn against(&self, now: &Snapshot) -> Changes {
        let added_or_gone = |a: &HashMap<ObjectIdentifier, [u8; 32]>,
                             b: &HashMap<ObjectIdentifier, [u8; 32]>| {
            a.keys().any(|k| !b.contains_key(k)) || b.keys().any(|k| !a.contains_key(k))
        };
        let altered = |a: &HashMap<ObjectIdentifier, [u8; 32]>,
                       b: &HashMap<ObjectIdentifier, [u8; 32]>| {
            a.iter().any(|(k, v)| b.get(k).is_some_and(|w| w != v))
        };
        Changes {
            pages: self.pages != now.pages,
            document: self.document != now.document,
            removed: self
                .signatures
                .keys()
                .any(|k| !now.signatures.contains_key(k))
                || self
                    .loose_signatures
                    .iter()
                    .any(|p| !now.loose_signatures.contains(p)),
            // A form field added or taken away is not filling one in.
            comments: self.comments != now.comments
                || added_or_gone(&self.forms, &now.forms)
                || self.loose_forms != now.loose_forms,
            forms: altered(&self.forms, &now.forms),
            signatures: now
                .signatures
                .keys()
                .any(|k| !self.signatures.contains_key(k) && !now.stamps.contains(k))
                || altered(&self.signatures, &now.signatures)
                || now
                    .loose_signatures
                    .iter()
                    .any(|p| !self.loose_signatures.contains(p)),
            unknown: !self.complete || !now.complete,
        }
    }
}

/// A widget with no size on the page, or hidden, that does nothing (no
/// actions, no fields below it) and whose field holds one of `stamps`, the
/// document timestamps that check out. PAdES lets these (and the
/// validation data with them) be added to any signed document: they show
/// nothing.
fn is_unseen_timestamp(annot: &Dict<'_>, stamps: &HashSet<ObjectIdentifier>) -> bool {
    if [b"A".as_slice(), b"AA", b"Kids"]
        .iter()
        .any(|k| annot.contains_key(k))
    {
        return false;
    }
    let rect: Vec<f64> = annot
        .get::<Array<'_>>(b"Rect")
        .map(|a| a.iter::<f64>().collect())
        .unwrap_or_default();
    let flat = match rect[..] {
        [x0, y0, x1, y1] => x0 == x1 || y0 == y1,
        _ => rect.is_empty(),
    };
    let hidden = annot.get::<i64>(b"F").is_some_and(|f| f & 2 != 0);
    if !flat && !hidden {
        return false;
    }
    let mut d = annot.clone();
    for _ in 0..MAX_FIELD_DEPTH {
        if let Some(v) = d.get_ref(b"V") {
            return stamps.contains(&ObjectIdentifier::from(v));
        }
        match d.get::<Dict<'_>>(b"Parent") {
            Some(p) => d = p,
            None => return false,
        }
    }
    false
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

/// SHA-256 over objects as they resolve: keys in order, streams decoded.
/// Each object is read once (its digest is remembered), a reference back
/// to one being read is marked rather than followed, and a page met from
/// elsewhere (a link, a bookmark) stands as itself: pages are compared on
/// their own. Running out of budget or depth marks it incomplete, so the
/// caller can say it can't tell instead of calling it unchanged.
struct Fingerprint<'x> {
    xref: &'x XRef,
    pages: HashSet<ObjectIdentifier>,
    known: HashMap<ObjectIdentifier, [u8; 32]>,
    reading: HashSet<ObjectIdentifier>,
    budget: usize,
    complete: bool,
}

fn id_bytes(id: ObjectIdentifier) -> [u8; 8] {
    let (n, g) = (id.obj_number, id.gen_number as u32);
    let mut out = [0; 8];
    out[..4].copy_from_slice(&n.to_le_bytes());
    out[4..].copy_from_slice(&g.to_le_bytes());
    out
}

impl<'x> Fingerprint<'x> {
    fn new(xref: &'x XRef, pages: HashSet<ObjectIdentifier>) -> Self {
        Fingerprint {
            xref,
            pages,
            known: HashMap::new(),
            reading: HashSet::new(),
            budget: HASH_BUDGET,
            complete: true,
        }
    }

    fn spend(&mut self, depth: u32) -> bool {
        if self.budget == 0 || depth > HASH_DEPTH {
            self.complete = false;
            return false;
        }
        self.budget -= 1;
        true
    }

    fn bytes(h: &mut sha2::Sha256, b: &[u8]) {
        h.update((b.len() as u64).to_le_bytes());
        h.update(b);
    }

    /// The digest of object `id`.
    fn object_digest(&mut self, id: ObjectIdentifier, depth: u32) -> [u8; 32] {
        if let Some(d) = self.known.get(&id) {
            return *d;
        }
        let mut h = sha2::Sha256::new();
        if self.pages.contains(&id) {
            h.update(b"page");
            h.update(id_bytes(id));
        } else if !self.reading.insert(id) {
            h.update(b"back to");
            h.update(id_bytes(id));
            return h.finalize().into();
        } else {
            match self.xref.get::<Object<'_>>(id) {
                Some(o) => self.object(&mut h, o, depth),
                None => h.update(b"missing"),
            }
            self.reading.remove(&id);
        }
        let d: [u8; 32] = h.finalize().into();
        self.known.insert(id, d);
        d
    }

    fn entry(&mut self, h: &mut sha2::Sha256, v: MaybeRef<Object<'_>>, depth: u32) {
        match v {
            MaybeRef::Ref(r) => {
                let d = self.object_digest(ObjectIdentifier::from(r), depth + 1);
                h.update(b"R");
                h.update(d);
            }
            MaybeRef::NotRef(o) => self.object(h, o, depth + 1),
        }
    }

    /// The bookmarks: each one's title, destination and action, in order
    /// and at its depth. Walked in a loop, as the items are chained.
    fn outlines(&mut self, h: &mut sha2::Sha256, root: &Dict<'_>) {
        self.dict_without(h, root, OUTLINE_LINKS, 0);
        let mut seen = HashSet::new();
        let mut todo: Vec<(Dict<'_>, u64)> = root
            .get::<Dict<'_>>(b"First")
            .map(|d| (d, 1))
            .into_iter()
            .collect();
        while let Some((item, depth)) = todo.pop() {
            if item.obj_id().is_some_and(|id| !seen.insert(id)) {
                h.update(b"again");
                continue;
            }
            if !self.spend(0) {
                return;
            }
            h.update(b"item");
            h.update(depth.to_le_bytes());
            self.dict_without(h, &item, OUTLINE_LINKS, 0);
            if let Some(next) = item.get::<Dict<'_>>(b"Next") {
                todo.push((next, depth));
            }
            if let Some(first) = item.get::<Dict<'_>>(b"First") {
                todo.push((first, depth + 1));
            }
        }
    }

    fn dict(&mut self, h: &mut sha2::Sha256, d: &Dict<'_>, depth: u32) {
        self.dict_without(h, d, &[], depth)
    }

    fn dict_without(&mut self, h: &mut sha2::Sha256, d: &Dict<'_>, skip: &[&[u8]], depth: u32) {
        if !self.spend(depth) {
            return;
        }
        let mut entries: Vec<(Vec<u8>, MaybeRef<Object<'_>>)> = d
            .entries()
            .filter(|(k, _)| !skip.contains(&k.as_ref()))
            .map(|(k, v)| (k.as_ref().to_vec(), v))
            .collect();
        entries.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        h.update(b"<<");
        for (k, v) in entries {
            Self::bytes(h, &k);
            self.entry(h, v, depth);
        }
        h.update(b">>");
    }

    fn object(&mut self, h: &mut sha2::Sha256, o: Object<'_>, depth: u32) {
        match o {
            Object::Null(_) => h.update(b"n"),
            Object::Boolean(b) => h.update(if b { b"t" } else { b"f" }),
            Object::Number(n) => {
                h.update(b"#");
                h.update(n.as_f64().to_bits().to_le_bytes());
            }
            Object::String(s) => {
                h.update(b"(");
                Self::bytes(h, s.as_bytes());
            }
            Object::Name(n) => {
                h.update(b"/");
                Self::bytes(h, n.as_ref());
            }
            Object::Dict(d) => self.dict(h, &d, depth),
            Object::Array(a) => {
                if !self.spend(depth) {
                    return;
                }
                h.update(b"[");
                for item in a.raw_iter() {
                    self.entry(h, item, depth);
                }
                h.update(b"]");
            }
            Object::Stream(s) => {
                self.dict(h, s.dict(), depth);
                match s.decoded() {
                    Ok(data) => Self::bytes(h, &data),
                    Err(_) => Self::bytes(h, &s.raw_data()),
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
        let sigs = doc.signatures(bytes);
        let certified = certification(&sigs);
        (sigs, certified)
    }

    fn nobody() -> Trust {
        Trust::default()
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
                s.status(&nobody()),
                Status::Good {
                    trusted: false,
                    changed: false,
                    note: None,
                }
            );
            let fp = signer.fingerprint.clone();
            assert_eq!(
                s.status(&Trust::new([fp.to_string()], [])),
                Status::Good {
                    trusted: true,
                    changed: false,
                    note: None,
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
        assert!(matches!(sigs[0].status(&nobody()), Status::Bad(_)));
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
            let (sigs, _) = signatures(&added);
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
            match s.status(&nobody()) {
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
        let (sigs, _) = signatures(&flat);
        assert!(sigs[0].later.pages);
        assert_eq!(
            sigs[0].status(&nobody()),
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

    /// `original` with its catalog replaced by `catalog` in an update.
    fn with_catalog(original: &[u8], catalog: &str) -> Arc<Vec<u8>> {
        let tail = crate::pdf::write::read_tail(original).unwrap();
        let (num, generation) = crate::pdf::write::parse_ref(&tail.root).unwrap();
        let obj = crate::pdf::write::Obj {
            num,
            generation,
            body: catalog.as_bytes().to_vec(),
        };
        let size = tail.size;
        Arc::new(crate::pdf::write::append(original, &tail, vec![obj], size))
    }

    #[test]
    fn a_later_update_cant_loosen_the_certification() {
        let original = fixture("certified-p1.pdf");
        // The lock taken off: no /Perms in the catalog any more.
        let unlocked = with_catalog(
            &original,
            "<< /Type /Catalog /Pages 2 0 R /AcroForm << /Fields [6 0 R] /SigFlags 3 >> >>",
        );
        let doc = Document::open(unlocked.clone(), "").unwrap();
        let sigs = doc.signatures(&unlocked);
        assert_eq!(sigs[0].check, Check::Valid);
        assert_eq!(sigs[0].allows, Some(1), "as signed");
        assert_eq!(certification(&sigs), Some(1));
        assert!(sigs[0].later.document);
        assert!(matches!(sigs[0].status(&nobody()), Status::Bad(_)));
        // And comments added on top are judged by the signed lock too.
        let tick = Item::new(0, Kind::Tick, (100., 100.), 20.);
        let added = Arc::new(save(&unlocked, &[tick]).unwrap());
        let (sigs, certified) = signatures(&added);
        assert_eq!(certified, Some(1));
        assert!(matches!(sigs[0].status(&nobody()), Status::Bad(_)));
    }

    #[test]
    fn changing_what_the_document_holds_beyond_its_pages_is_caught() {
        let original = fixture("signed-rsa.pdf");
        // Something that runs on opening, say.
        let scripted = with_catalog(
            &original,
            "<< /Type /Catalog /Pages 2 0 R /AcroForm << /Fields [6 0 R] /SigFlags 3 >> \
             /OpenAction << /S /JavaScript /JS (app.alert\\(1\\)) >> >>",
        );
        let (sigs, _) = signatures(&scripted);
        assert_eq!(sigs[0].check, Check::Valid);
        assert!(sigs[0].later.document, "{:?}", sigs[0].later);
        assert!(!sigs[0].later.pages);
        assert_eq!(
            sigs[0].status(&nobody()),
            Status::Bad(
                "The document's settings, attachments or scripts were changed after it was \
                 signed."
                    .into()
            )
        );
    }

    #[test]
    fn a_bookmark_added_after_signing_is_caught() {
        let original = fixture("signed-rsa.pdf");
        let catalog = "<< /Type /Catalog /Pages 2 0 R /AcroForm << /Fields [6 0 R] /SigFlags 3 >>";
        let marked = with_catalog(
            &original,
            &format!(
                "{catalog} /Outlines << /First << /Title (Open me) \
                 /A << /S /JavaScript /JS (app.alert\\(1\\)) >> >> >> >>"
            ),
        );
        let (sigs, _) = signatures(&marked);
        assert_eq!(sigs[0].check, Check::Valid);
        assert!(sigs[0].later.document, "{:?}", sigs[0].later);
    }

    #[test]
    fn a_long_chain_of_bookmarks_is_still_compared() {
        // 2,000 bookmarks in a row: far deeper than any nesting limit if
        // followed by recursion.
        let original = fixture("signed-rsa.pdf");
        let tail = crate::pdf::write::read_tail(&original).unwrap();
        let first = tail.size;
        let n = 2_000;
        let (root_num, root_gen) = crate::pdf::write::parse_ref(&tail.root).unwrap();
        let mut objects = vec![crate::pdf::write::Obj {
            num: root_num,
            generation: root_gen,
            body: format!(
                "<< /Type /Catalog /Pages 2 0 R /AcroForm << /Fields [6 0 R] /SigFlags 3 >> \
                 /Outlines << /First {first} 0 R /Last {} 0 R /Count {n} >> >>",
                first + n - 1
            )
            .into_bytes(),
        }];
        for i in 0..n {
            let next = if i + 1 < n {
                format!("/Next {} 0 R", first + i + 1)
            } else {
                String::new()
            };
            objects.push(crate::pdf::write::Obj {
                num: first + i,
                generation: 0,
                body: format!("<< /Title (Item {i}) /Dest [3 0 R /Fit] {next} >>").into_bytes(),
            });
        }
        let long = Arc::new(crate::pdf::write::append(
            &original,
            &tail,
            objects,
            first + n,
        ));
        let (sigs, _) = signatures(&long);
        assert!(!sigs[0].later.unknown, "compared, not given up on");
        assert!(sigs[0].later.document);
        // And the same file signed as it is compares as unchanged.
        let doc = Document::open(long.clone(), "").unwrap();
        let a = Snapshot::of(&doc, &HashSet::new());
        assert!(a.complete);
        assert_eq!(
            a.against(&Snapshot::of(&doc, &HashSet::new())),
            Changes::default()
        );
    }

    fn snap(forms: &[(u32, u8)], sigs: &[(u32, u8)]) -> Snapshot {
        let map = |v: &[(u32, u8)]| {
            v.iter()
                .map(|&(n, p)| (ObjectIdentifier::new(n, 0), [p; 32]))
                .collect()
        };
        Snapshot {
            pages: vec![[0; 32]],
            document: [0; 32],
            comments: vec![Vec::new()],
            forms: map(forms),
            loose_forms: Vec::new(),
            signatures: map(sigs),
            loose_signatures: Vec::new(),
            stamps: HashSet::new(),
            complete: true,
        }
    }

    #[test]
    fn widgets_are_told_apart_by_which_object_they_are() {
        let then = snap(&[(10, 1)], &[(20, 1)]);
        let only = |c: Changes| c;
        // A field filled in.
        assert_eq!(
            only(then.against(&snap(&[(10, 2)], &[(20, 1)]))),
            Changes {
                forms: true,
                ..Changes::default()
            }
        );
        // A new field is not form filling: it counts with comments.
        assert_eq!(
            then.against(&snap(&[(10, 1), (11, 1)], &[(20, 1)])),
            Changes {
                comments: true,
                ..Changes::default()
            }
        );
        // Signed again, in a new field.
        assert_eq!(
            then.against(&snap(&[(10, 1)], &[(20, 1), (21, 1)])),
            Changes {
                signatures: true,
                ..Changes::default()
            }
        );
        // A signature that was there has gone.
        let gone = then.against(&snap(&[(10, 1)], &[]));
        assert!(gone.removed);
        let s = Signature {
            kind: SignatureKind::Person,
            field: String::new(),
            signer: None,
            signed_at: None,
            reason: None,
            location: None,
            check: Check::Valid,
            signed_len: 0,
            later: gone,
            certifies: None,
            allows: None,
            timestamp: None,
            path: CertPath::default(),
            valid: None,
            certificate: None,
            revocation: Revocation::NotChecked,
            stamped_later: Vec::new(),
        };
        assert_eq!(
            s.status(&nobody()),
            Status::Bad("A signature was removed after it was signed.".into())
        );
        // Cut short: can't tell, so it doesn't say unchanged.
        let mut big = snap(&[(10, 1)], &[(20, 1)]);
        big.complete = false;
        let s = Signature {
            later: then.against(&big),
            ..s
        };
        assert!(matches!(s.status(&nobody()), Status::Unknown(_)));
    }

    #[test]
    fn a_fingerprint_that_runs_out_says_so() {
        let bytes = fixture("signed-rsa.pdf");
        let doc = Document::open(bytes, "").unwrap();
        let mut f = Fingerprint::new(doc.pdf.xref(), HashSet::new());
        f.budget = 2;
        let xref = doc.pdf.xref();
        let catalog = xref.get::<Dict<'_>>(xref.root_id()).unwrap();
        let mut h = sha2::Sha256::new();
        f.dict(&mut h, &catalog, 0);
        assert!(!f.complete);
        // With room, the whole document is read.
        assert!(Snapshot::of(&doc, &HashSet::new()).complete);
    }

    #[test]
    fn an_unsigned_document_has_no_signatures() {
        let pdf = Arc::new(crate::pdf::write::one_page(10., 10., "<< >>", b""));
        let doc = Document::open(pdf.clone(), "").unwrap();
        assert!(!doc.is_signed());
        assert!(doc.signatures(&pdf).is_empty());
    }
}
