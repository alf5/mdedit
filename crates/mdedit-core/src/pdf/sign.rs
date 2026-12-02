//! Signing a PDF with a Digital ID: a certificate and its private key, from
//! a PKCS#12 (`.p12`/`.pfx`) file or made here for the person themselves.
//!
//! A signature is one appended update, like any other save: a signature
//! field shown as a box on the page, the signature dictionary it points to,
//! and the catalog's form with the field added (and, to lock the document,
//! a certification). The update is written with a hole where the signature
//! goes; the file around the hole is hashed and signed (CMS, as
//! `ETSI.CAdES.detached`), and the signature written into the hole.

use std::sync::Arc;

use cms::builder::{SignedDataBuilder, SignerInfoBuilder};
use cms::cert::{CertificateChoices, IssuerAndSerialNumber};
use cms::signed_data::{EncapsulatedContentInfo, SignerIdentifier};
use der::asn1::{Any, ObjectIdentifier as Oid, SetOfVec};
use der::{Decode as _, Encode as _, Tag};
use hayro::hayro_interpret::util::TransformExt as _;
use hayro::hayro_syntax::object::{Array, Dict};
use hayro::kurbo::{Affine, Rect as KRect};
use rsa::pkcs8::{DecodePrivateKey as _, EncodePrivateKey as _, EncodePublicKey as _};
use sha2::Digest as _;
use x509_cert::Certificate;
use x509_cert::attr::{Attribute, AttributeTypeAndValue};
use x509_cert::builder::{Builder as _, CertificateBuilder, Profile};
use x509_cert::ext::pkix::ExtendedKeyUsage;
use x509_cert::name::{Name as DName, RdnSequence, RelativeDistinguishedName};
use x509_cert::serial_number::SerialNumber;
use x509_cert::spki::{AlgorithmIdentifierOwned, SubjectPublicKeyInfoOwned};
use x509_cert::time::Validity;

use super::annot::{FONT_RESOURCES, Item, Kind, text_width, win_ansi};
use super::signature::{Signer, describe, doc_mdp};
use super::write::{self, Obj, num};
use super::{Document, decode_text};

/// Room left for the signature: a few certificates, and a timestamp later.
const SIG_BYTES: usize = 16_384;
/// Room for a document timestamp: a token and its service's certificates.
const STAMP_BYTES: usize = 16_384;
const BYTE_RANGE_HOLE: &str = "[0 0000000000 0000000000 0000000000]";
/// How long a personal Digital ID made here lasts.
const PERSONAL_YEARS: u64 = 5;

const SHA256: &str = "2.16.840.1.101.3.4.2.1";
const SHA384: &str = "2.16.840.1.101.3.4.2.2";
const ID_DATA: &str = "1.2.840.113549.1.7.1";
const SIGNING_CERTIFICATE_V2: &str = "1.2.840.113549.1.9.16.2.47";
const EMAIL_PROTECTION: &str = "1.3.6.1.5.5.7.3.4";
const COMMON_NAME: &str = "2.5.4.3";
const EMAIL_ADDRESS: &str = "1.2.840.113549.1.9.1";

fn oid(s: &str) -> Oid {
    Oid::new_unwrap(s)
}

/// What can go wrong with a Digital ID, in words for people.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum IdError {
    WrongPassword,
    /// The file holds certificates but no private key to sign with.
    NoKey,
    /// A key mdedit can't sign with (says which).
    Unsupported(String),
    /// Not a Digital ID file, or a damaged one.
    Damaged,
    /// Making or saving one failed.
    Failed(String),
}

impl std::fmt::Display for IdError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            IdError::WrongPassword => write!(f, "That password isn't right for this Digital ID."),
            IdError::NoKey => write!(
                f,
                "This file holds certificates only: there's no key in it to sign with."
            ),
            IdError::Unsupported(what) => write!(
                f,
                "This Digital ID uses {what}, which mdedit can't sign with."
            ),
            IdError::Damaged => write!(f, "This isn't a Digital ID file mdedit can read."),
            IdError::Failed(why) => write!(f, "{why}"),
        }
    }
}

enum Key {
    Rsa(rsa::RsaPrivateKey),
    P256(p256::ecdsa::SigningKey),
    P384(p384::ecdsa::SigningKey),
}

/// What kind of key a new Digital ID gets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyKind {
    /// RSA, 2048 bits: what every PDF reader can check.
    Rsa,
    /// Elliptic curve P-256: small and quick, checked by current readers.
    P256,
}

/// A certificate with its private key, unlocked and ready to sign with.
pub struct DigitalId {
    pub signer: Signer,
    cert: Certificate,
    /// Certificates above it (issuers), if the file had them.
    chain: Vec<Certificate>,
    key: Key,
    /// The key as PKCS#8, for writing it out again.
    key_der: Vec<u8>,
}

impl DigitalId {
    /// Open a `.p12`/`.pfx` file.
    pub fn from_p12(data: &[u8], password: &str) -> Result<DigitalId, IdError> {
        use p12_keystore::error::Error as E;
        let store = p12_keystore::KeyStore::from_pkcs12(data, password).map_err(|e| match e {
            E::MacError(_) | E::UnpadError => IdError::WrongPassword,
            E::UnsupportedEncryptionScheme | E::UnsupportedMacAlgorithm => {
                IdError::Unsupported("a kind of encryption".into())
            }
            _ => IdError::Damaged,
        })?;
        let (_, chain) = store.private_key_chain().ok_or(IdError::NoKey)?;
        let mut certs = chain
            .chain()
            .iter()
            .map(|c| Certificate::from_der(c.as_der()).map_err(|_| IdError::Damaged));
        let cert = certs.next().ok_or(IdError::NoKey)??;
        let rest = certs.collect::<Result<Vec<_>, _>>()?;
        DigitalId::from_parts(cert, rest, chain.key())
    }

    fn from_parts(
        cert: Certificate,
        chain: Vec<Certificate>,
        key_der: &[u8],
    ) -> Result<DigitalId, IdError> {
        let alg = cert
            .tbs_certificate
            .subject_public_key_info
            .algorithm
            .clone();
        let key = match alg.oid.to_string().as_str() {
            "1.2.840.113549.1.1.1" => {
                Key::Rsa(rsa::RsaPrivateKey::from_pkcs8_der(key_der).map_err(|_| IdError::Damaged)?)
            }
            "1.2.840.10045.2.1" => {
                let curve = alg
                    .parameters
                    .as_ref()
                    .and_then(|p| p.decode_as::<Oid>().ok())
                    .map(|o| o.to_string());
                match curve.as_deref() {
                    Some("1.2.840.10045.3.1.7") => Key::P256(
                        p256::ecdsa::SigningKey::from_pkcs8_der(key_der)
                            .map_err(|_| IdError::Damaged)?,
                    ),
                    Some("1.3.132.0.34") => Key::P384(
                        p384::ecdsa::SigningKey::from_pkcs8_der(key_der)
                            .map_err(|_| IdError::Damaged)?,
                    ),
                    _ => return Err(IdError::Unsupported("an uncommon elliptic curve".into())),
                }
            }
            "1.2.840.113549.1.1.10" => return Err(IdError::Unsupported("RSA-PSS".into())),
            "1.3.101.112" => return Err(IdError::Unsupported("Ed25519".into())),
            _ => return Err(IdError::Unsupported("an uncommon kind of key".into())),
        };
        // The certificate must be for this key.
        let public = match &key {
            Key::Rsa(k) => k.to_public_key().to_public_key_der().map(|d| d.into_vec()),
            Key::P256(k) => k.verifying_key().to_public_key_der().map(|d| d.into_vec()),
            Key::P384(k) => k.verifying_key().to_public_key_der().map(|d| d.into_vec()),
        }
        .map_err(|_| IdError::Damaged)?;
        let in_cert = cert
            .tbs_certificate
            .subject_public_key_info
            .to_der()
            .map_err(|_| IdError::Damaged)?;
        if public != in_cert {
            return Err(IdError::Damaged);
        }
        Ok(DigitalId {
            signer: describe(&cert),
            cert,
            chain,
            key,
            key_der: key_der.to_vec(),
        })
    }

    /// A personal Digital ID: made here, for `name`, lasting five years.
    /// Others see its signatures as "identity not verified" until they
    /// choose to trust it.
    pub fn create(name: &str, email: Option<&str>, kind: KeyKind) -> Result<DigitalId, IdError> {
        let failed = |e: &dyn std::fmt::Display| {
            IdError::Failed(format!("The Digital ID couldn't be made: {e}"))
        };
        let name = name.trim();
        if name.is_empty() {
            return Err(IdError::Failed("A Digital ID needs a name.".into()));
        }
        let mut rdns = vec![rdn(COMMON_NAME, Tag::Utf8String, name).map_err(|e| failed(&e))?];
        if let Some(email) = email.map(str::trim).filter(|e| !e.is_empty()) {
            if !email.is_ascii() || !email.contains('@') {
                return Err(IdError::Failed(
                    "That doesn't look like an email address.".into(),
                ));
            }
            rdns.push(rdn(EMAIL_ADDRESS, Tag::Ia5String, email).map_err(|e| failed(&e))?);
        }
        let subject = DName::from(RdnSequence(rdns));
        let mut serial = [0u8; 16];
        rand_core::RngCore::fill_bytes(&mut rand_core::OsRng, &mut serial);
        serial[0] &= 0x7f;
        serial[0] |= 0x40;
        let serial = SerialNumber::new(&serial).map_err(|e| failed(&e))?;
        // From a day ago, so a clock a little behind still accepts it.
        let day = std::time::Duration::from_secs(24 * 3600);
        let start = std::time::SystemTime::now() - day;
        let end = start + day * (365 * PERSONAL_YEARS as u32 + 1);
        let validity = Validity {
            not_before: x509_cert::time::Time::try_from(start).map_err(|e| failed(&e))?,
            not_after: x509_cert::time::Time::try_from(end).map_err(|e| failed(&e))?,
        };
        let profile = Profile::Leaf {
            issuer: subject.clone(),
            enable_key_agreement: false,
            enable_key_encipherment: false,
        };
        let usage = ExtendedKeyUsage(vec![oid(EMAIL_PROTECTION)]);
        let (cert, key_der) = match kind {
            KeyKind::Rsa => {
                let key =
                    rsa::RsaPrivateKey::new(&mut rand_core::OsRng, 2048).map_err(|e| failed(&e))?;
                let spki = SubjectPublicKeyInfoOwned::from_key(key.to_public_key())
                    .map_err(|e| failed(&e))?;
                let signer = rsa::pkcs1v15::SigningKey::<sha2::Sha256>::new(key.clone());
                let mut b =
                    CertificateBuilder::new(profile, serial, validity, subject, spki, &signer)
                        .map_err(|e| failed(&e))?;
                b.add_extension(&usage).map_err(|e| failed(&e))?;
                let cert = b
                    .build::<rsa::pkcs1v15::Signature>()
                    .map_err(|e| failed(&e))?;
                (
                    cert,
                    key.to_pkcs8_der()
                        .map_err(|e| failed(&e))?
                        .as_bytes()
                        .to_vec(),
                )
            }
            KeyKind::P256 => {
                let key = p256::ecdsa::SigningKey::random(&mut rand_core::OsRng);
                let spki = SubjectPublicKeyInfoOwned::from_key(*key.verifying_key())
                    .map_err(|e| failed(&e))?;
                let mut b = CertificateBuilder::new(profile, serial, validity, subject, spki, &key)
                    .map_err(|e| failed(&e))?;
                b.add_extension(&usage).map_err(|e| failed(&e))?;
                let cert = b
                    .build::<p256::ecdsa::DerSignature>()
                    .map_err(|e| failed(&e))?;
                (
                    cert,
                    key.to_pkcs8_der()
                        .map_err(|e| failed(&e))?
                        .as_bytes()
                        .to_vec(),
                )
            }
        };
        DigitalId::from_parts(cert, Vec::new(), &key_der)
    }

    /// One from an issuer, for tests: its certificate, the issuers above,
    /// and its key.
    #[cfg(test)]
    pub(crate) fn from_keyed(
        cert: Certificate,
        chain: Vec<Certificate>,
        key: &p256::ecdsa::SigningKey,
    ) -> DigitalId {
        let der = key.to_pkcs8_der().unwrap();
        DigitalId::from_parts(cert, chain, der.as_bytes()).unwrap()
    }

    /// Write it as a `.p12` file, locked with `password`.
    pub fn to_p12(&self, password: &str) -> Result<Vec<u8>, IdError> {
        let failed = |e: &dyn std::fmt::Display| {
            IdError::Failed(format!("The Digital ID couldn't be saved: {e}"))
        };
        let mut certs = Vec::new();
        for c in std::iter::once(&self.cert).chain(&self.chain) {
            let der = c.to_der().map_err(|e| failed(&e))?;
            certs.push(p12_keystore::Certificate::from_der(&der).map_err(|e| failed(&e))?);
        }
        let id = sha2::Sha256::digest(self.certificate_der());
        let chain = p12_keystore::PrivateKeyChain::new(&self.key_der, &id[..20], certs);
        let mut store = p12_keystore::KeyStore::new();
        store.add_entry(
            &self.signer.name,
            p12_keystore::KeyStoreEntry::PrivateKeyChain(chain),
        );
        store.writer(password).write().map_err(|e| failed(&e))
    }

    /// The certificate alone (no key): what others need to trust it.
    pub fn certificate_der(&self) -> Vec<u8> {
        self.cert.to_der().unwrap_or_default()
    }

    /// Can it sign at `now`? If not, why not.
    pub fn usable_at(&self, now: std::time::SystemTime) -> Result<(), String> {
        let v = &self.cert.tbs_certificate.validity;
        if now < v.not_before.to_system_time() {
            return Err(format!(
                "This Digital ID can't be used until {}.",
                self.signer.valid_from
            ));
        }
        if now > v.not_after.to_system_time() {
            return Err(format!(
                "This Digital ID expired on {}: signatures made with it now would show as invalid.",
                self.signer.valid_to
            ));
        }
        Ok(())
    }

    /// The CMS signature over a document whose signed bytes hash to
    /// `digest` (with this ID's hash).
    fn cms(&self, digest: &[u8]) -> Result<Vec<u8>, String> {
        let e = |e: &dyn std::fmt::Display| format!("The signature couldn't be made: {e}");
        let econtent = EncapsulatedContentInfo {
            econtent_type: oid(ID_DATA),
            econtent: None,
        };
        let digest_alg = AlgorithmIdentifierOwned {
            oid: oid(self.hash_oid()),
            parameters: None,
        };
        let sid = SignerIdentifier::IssuerAndSerialNumber(IssuerAndSerialNumber {
            issuer: self.cert.tbs_certificate.issuer.clone(),
            serial_number: self.cert.tbs_certificate.serial_number.clone(),
        });
        let scv2 = self.signing_certificate_v2().map_err(|x| e(&x))?;
        let mut data = SignedDataBuilder::new(&econtent);
        data.add_digest_algorithm(digest_alg.clone())
            .map_err(|x| e(&x))?;
        for c in std::iter::once(&self.cert).chain(&self.chain) {
            data.add_certificate(CertificateChoices::Certificate(c.clone()))
                .map_err(|x| e(&x))?;
        }
        macro_rules! signed_by {
            ($signer:expr, $sig:ty) => {{
                let signer = $signer;
                let mut info =
                    SignerInfoBuilder::new(&signer, sid, digest_alg, &econtent, Some(digest))
                        .map_err(|x| e(&x))?;
                info.add_signed_attribute(scv2).map_err(|x| e(&x))?;
                data.add_signer_info::<_, $sig>(info).map_err(|x| e(&x))?;
            }};
        }
        match &self.key {
            Key::Rsa(k) => signed_by!(
                rsa::pkcs1v15::SigningKey::<sha2::Sha256>::new(k.clone()),
                rsa::pkcs1v15::Signature
            ),
            Key::P256(k) => signed_by!(k.clone(), p256::ecdsa::DerSignature),
            Key::P384(k) => signed_by!(k.clone(), p384::ecdsa::DerSignature),
        }
        data.build().map_err(|x| e(&x))?.to_der().map_err(|x| e(&x))
    }

    fn hash_oid(&self) -> &'static str {
        match self.key {
            Key::P384(_) => SHA384,
            _ => SHA256,
        }
    }

    fn hash(&self, parts: &[&[u8]]) -> Vec<u8> {
        fn run<D: sha2::Digest>(parts: &[&[u8]]) -> Vec<u8> {
            let mut h = D::new();
            for p in parts {
                h.update(p);
            }
            h.finalize().to_vec()
        }
        match self.key {
            Key::P384(_) => run::<sha2::Sha384>(parts),
            _ => run::<sha2::Sha256>(parts),
        }
    }

    /// The signed attribute naming the certificate (ESS
    /// signing-certificate-v2, which CAdES requires), so it can't be
    /// swapped for another with the same key.
    fn signing_certificate_v2(&self) -> der::Result<Attribute> {
        let der = self.certificate_der();
        let mut ess = Vec::new();
        if self.hash_oid() != SHA256 {
            // Not the default: named.
            ess.extend(tlv(0x30, &oid(self.hash_oid()).to_der()?));
        }
        ess.extend(tlv(0x04, &self.hash(&[&der])));
        let value = tlv(0x30, &tlv(0x30, &tlv(0x30, &ess)));
        Ok(Attribute {
            oid: oid(SIGNING_CERTIFICATE_V2),
            values: SetOfVec::try_from(vec![Any::from_der(&value)?])?,
        })
    }
}

/// One DER tag-length-value.
fn tlv(tag: u8, content: &[u8]) -> Vec<u8> {
    let mut out = vec![tag];
    let n = content.len();
    if n < 0x80 {
        out.push(n as u8);
    } else {
        let bytes: Vec<u8> = n
            .to_be_bytes()
            .into_iter()
            .skip_while(|b| *b == 0)
            .collect();
        out.push(0x80 | bytes.len() as u8);
        out.extend(bytes);
    }
    out.extend_from_slice(content);
    out
}

fn rdn(which: &str, tag: Tag, value: &str) -> der::Result<RelativeDistinguishedName> {
    let atv = AttributeTypeAndValue {
        oid: oid(which),
        value: Any::new(tag, value.as_bytes())?,
    };
    Ok(RelativeDistinguishedName(SetOfVec::try_from(vec![atv])?))
}

// ---------- the signature in the document ----------

/// What the signature box shows beside the signer's details.
#[derive(Clone, Debug, PartialEq)]
pub enum Look {
    /// The person's drawn signature (as kept in the settings).
    Drawn(Vec<Vec<[f32; 2]>>),
    /// Their name, written large.
    Name,
}

/// Where and how to sign.
#[derive(Clone, Debug, PartialEq)]
pub struct SignSpec {
    pub page: usize,
    /// The box on the page as shown: left, top, right, bottom, in points,
    /// y down (as items are placed).
    pub rect: [f32; 4],
    pub look: Look,
    pub reason: Option<String>,
    pub location: Option<String>,
    /// Lock the document: certify it, permitting no changes after. Only
    /// the first signature can.
    pub lock: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SignError {
    Damaged,
    Encrypted,
    /// A signer locked it.
    Locked,
    /// Already signed, so it can't be locked now.
    CantLock,
    NoSuchPage,
    /// No timestamp could be had (says why).
    Timestamp(String),
    Failed(String),
}

impl std::fmt::Display for SignError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SignError::Damaged => write!(f, "This PDF is damaged, so it can't be signed."),
            SignError::Encrypted => write!(f, "This PDF is encrypted, so it can't be signed."),
            SignError::Locked => write!(
                f,
                "A signer locked this document: it can't be signed again."
            ),
            SignError::CantLock => write!(
                f,
                "Only the first signature can lock a document, and this one is already signed."
            ),
            SignError::NoSuchPage => write!(f, "That page isn't in the document."),
            SignError::Timestamp(why) | SignError::Failed(why) => write!(f, "{why}"),
        }
    }
}

/// The time of signing, as the signature dictionary and the box show it.
pub struct SignTime {
    /// `D:YYYYMMDDHHmmSS+HH'mm'`.
    pub pdf: String,
    /// `YYYY-MM-DD HH:MM +HH:MM`.
    pub shown: String,
    pub at: std::time::SystemTime,
}

impl SignTime {
    pub fn now() -> SignTime {
        SignTime::of(&jiff::Zoned::now())
    }

    pub fn of(z: &jiff::Zoned) -> SignTime {
        let secs = z.offset().seconds();
        let sign = if secs < 0 { '-' } else { '+' };
        let (h, m) = (secs.abs() / 3600, secs.abs() % 3600 / 60);
        SignTime {
            pdf: format!("D:{}{sign}{h:02}'{m:02}'", z.strftime("%Y%m%d%H%M%S")),
            shown: format!("{} {sign}{h:02}:{m:02}", z.strftime("%Y-%m-%d %H:%M")),
            at: std::time::SystemTime::from(z.timestamp()),
        }
    }
}

/// Gets a timestamp (RFC 3161 token, DER) for a signature value.
pub type Stamp<'a> = &'a dyn Fn(&[u8]) -> Result<Vec<u8>, String>;

/// `original` signed with `id` as `spec` says, at `time`.
pub fn sign(
    original: &Arc<Vec<u8>>,
    id: &DigitalId,
    spec: &SignSpec,
    time: &SignTime,
) -> Result<Vec<u8>, SignError> {
    sign_with(original, id, spec, time, None)
}

/// As [`sign`], with a timestamp from `stamp` added to the signature.
pub fn sign_with(
    original: &Arc<Vec<u8>>,
    id: &DigitalId,
    spec: &SignSpec,
    time: &SignTime,
    stamp: Option<Stamp<'_>>,
) -> Result<Vec<u8>, SignError> {
    id.usable_at(time.at).map_err(SignError::Failed)?;
    let tail = write::read_tail(original).ok_or(SignError::Damaged)?;
    if tail.encrypted {
        return Err(SignError::Encrypted);
    }
    let doc = Document::open(original.clone(), "").map_err(|_| SignError::Damaged)?;
    let xref = doc.pdf.xref();
    let catalog = xref
        .get::<Dict<'_>>(xref.root_id())
        .ok_or(SignError::Damaged)?;
    if let Some(p) = catalog
        .get::<Dict<'_>>(b"Perms")
        .and_then(|p| p.get::<Dict<'_>>(b"DocMDP"))
        && doc_mdp(&p).unwrap_or(2) == 1
    {
        return Err(SignError::Locked);
    }
    if spec.lock && doc.is_signed() {
        return Err(SignError::CantLock);
    }
    let pages = doc.pdf.pages();
    let page = pages.get(spec.page).ok_or(SignError::NoSuchPage)?;
    let page_id = page.raw().obj_id().ok_or(SignError::Damaged)?;

    let mut next = tail.size;
    let (sig, widget, look) = (next, next + 1, next + 2);
    next += 3;
    let mut objects = Vec::new();

    // The box: its drawing, placed on the page as shown.
    let [x0, y0, x1, y1] = spec.rect;
    let (w, h) = ((x1 - x0).abs().max(8.), (y1 - y0).abs().max(8.));
    let shown = page.initial_transform(true).to_kurbo();
    let flip = Affine::new([1., 0., 0., -1., 0., h as f64]);
    let m = shown.inverse() * Affine::translate((x0.min(x1) as f64, y0.min(y1) as f64)) * flip;
    let rect = m.transform_rect_bbox(KRect::new(0., 0., w as f64, h as f64));
    let content = appearance(
        w,
        h,
        &spec.look,
        &id.signer.name,
        &time.shown,
        spec.reason.as_deref(),
    );
    objects.push(Obj {
        num: look,
        generation: 0,
        body: write::stream(
            &format!(
                "/Type /XObject /Subtype /Form /BBox [0 0 {} {}] /Matrix [{}] /Resources {FONT_RESOURCES}",
                num(w as f64),
                num(h as f64),
                matrix(m)
            ),
            &content,
        ),
    });

    // The field and its widget, as one.
    let name = field_name(&doc, "Signature");
    objects.push(Obj {
        num: widget,
        generation: 0,
        body: format!(
            "<< /Type /Annot /Subtype /Widget /FT /Sig /T {} /V {sig} 0 R /F 132 /P {} {} R \
             /Rect [{} {} {} {}] /AP << /N {look} 0 R >> >>",
            write::text_string(&name),
            page_id.obj_number,
            page_id.gen_number,
            num(rect.x0),
            num(rect.y0),
            num(rect.x1),
            num(rect.y1)
        )
        .into_bytes(),
    });

    // The signature, with holes for where it covers and what it is.
    let mut dict = format!(
        "<< /Type /Sig /Filter /Adobe.PPKLite /SubFilter /ETSI.CAdES.detached \
         /ByteRange {BYTE_RANGE_HOLE} /Contents <{}> /M {} /Name {}",
        "0".repeat(SIG_BYTES * 2),
        write::text_string(&time.pdf),
        write::text_string(&id.signer.name)
    );
    if let Some(r) = spec
        .reason
        .as_deref()
        .map(str::trim)
        .filter(|r| !r.is_empty())
    {
        dict.push_str(&format!(" /Reason {}", write::text_string(r)));
    }
    if let Some(l) = spec
        .location
        .as_deref()
        .map(str::trim)
        .filter(|l| !l.is_empty())
    {
        dict.push_str(&format!(" /Location {}", write::text_string(l)));
    }
    if spec.lock {
        dict.push_str(
            " /Reference [<< /Type /SigRef /TransformMethod /DocMDP \
             /TransformParams << /Type /TransformParams /P 1 /V /1.2 >> >>]",
        );
    }
    dict.push_str(" >>");
    objects.push(Obj {
        num: sig,
        generation: 0,
        body: dict.into_bytes(),
    });

    finish(
        original,
        &tail,
        &catalog,
        page.raw(),
        objects,
        next,
        (sig, widget),
        spec.lock,
        SIG_BYTES,
        |parts| {
            let digest = id.hash(parts);
            let cms = id.cms(&digest).map_err(SignError::Failed)?;
            match stamp {
                Some(stamp) => with_timestamp(&cms, stamp),
                None => Ok(cms),
            }
        },
    )
}

/// `original` with a document timestamp from `stamp` added: a timestamp
/// service's signed word that the whole file, as it is, existed now. It
/// shows nothing on the pages, and it is what keeps the signatures before
/// it (and the validation data stored for them) checkable for years.
pub fn timestamp_document(original: &Arc<Vec<u8>>, stamp: Stamp<'_>) -> Result<Vec<u8>, SignError> {
    let tail = write::read_tail(original).ok_or(SignError::Damaged)?;
    if tail.encrypted {
        return Err(SignError::Encrypted);
    }
    let doc = Document::open(original.clone(), "").map_err(|_| SignError::Damaged)?;
    let xref = doc.pdf.xref();
    let catalog = xref
        .get::<Dict<'_>>(xref.root_id())
        .ok_or(SignError::Damaged)?;
    let pages = doc.pdf.pages();
    let page = pages.first().ok_or(SignError::NoSuchPage)?;
    let page_id = page.raw().obj_id().ok_or(SignError::Damaged)?;
    let mut next = tail.size;
    let (sig, widget) = (next, next + 1);
    next += 2;
    let objects = vec![
        Obj {
            num: widget,
            generation: 0,
            body: format!(
                "<< /Type /Annot /Subtype /Widget /FT /Sig /T {} /V {sig} 0 R /F 132 /P {} {} R \
                 /Rect [0 0 0 0] >>",
                write::text_string(&field_name(&doc, "Timestamp")),
                page_id.obj_number,
                page_id.gen_number,
            )
            .into_bytes(),
        },
        Obj {
            num: sig,
            generation: 0,
            body: format!(
                "<< /Type /DocTimeStamp /Filter /Adobe.PPKLite /SubFilter /ETSI.RFC3161 \
                 /ByteRange {BYTE_RANGE_HOLE} /Contents <{}> >>",
                "0".repeat(STAMP_BYTES * 2)
            )
            .into_bytes(),
        },
    ];
    finish(
        original,
        &tail,
        &catalog,
        page.raw(),
        objects,
        next,
        (sig, widget),
        false,
        STAMP_BYTES,
        |parts| stamp(&parts.concat()).map_err(SignError::Timestamp),
    )
}

/// The rest of adding signature field `widget`, whose signature is `sig`,
/// to `page`: the page's annotations, the form's field list and the
/// catalog (with the lock, if `lock`). Then the update is appended, the
/// hole (`room` bytes) placed, and what `contents` makes of the signed
/// parts written into it.
#[allow(clippy::too_many_arguments)]
fn finish(
    original: &[u8],
    tail: &write::Tail,
    catalog: &Dict<'_>,
    page: &Dict<'_>,
    mut objects: Vec<Obj>,
    next: u32,
    (sig, widget): (u32, u32),
    lock: bool,
    room: usize,
    contents: impl FnOnce(&[&[u8]]) -> Result<Vec<u8>, SignError>,
) -> Result<Vec<u8>, SignError> {
    let page_id = page.obj_id().ok_or(SignError::Damaged)?;
    let root = write::parse_ref(&tail.root).ok_or(SignError::Damaged)?;
    // The page, with the widget among its annotations.
    let raw = page;
    let mut annots: Vec<String> = raw
        .get::<Array<'_>>(b"Annots")
        .map(|a| wrap(a.data(), b"[", b"]"))
        .as_deref()
        .and_then(write::array_items)
        .unwrap_or_default()
        .into_iter()
        .map(|a| String::from_utf8_lossy(a).into_owned())
        .collect();
    annots.push(format!("{widget} 0 R"));
    objects.push(Obj {
        num: page_id.obj_number,
        generation: page_id.gen_number,
        body: rewrite(
            raw.data(),
            &[b"Annots"],
            &format!("/Annots [{}]", annots.join(" ")),
        )?,
    });

    // The form, with the field in its list; the catalog, if the form or
    // the lock is in it.
    let mut catalog_extra = String::new();
    let form_raw = catalog
        .entries()
        .find(|(k, _)| k.as_ref() == b"AcroForm")
        .map(|(_, v)| v);
    let form = catalog.get::<Dict<'_>>(b"AcroForm");
    let fields: Vec<String> = form
        .as_ref()
        .and_then(|f| f.get::<Array<'_>>(b"Fields"))
        .map(|a| wrap(a.data(), b"[", b"]"))
        .as_deref()
        .and_then(write::array_items)
        .unwrap_or_default()
        .into_iter()
        .map(|a| String::from_utf8_lossy(a).into_owned())
        .chain([format!("{widget} 0 R")])
        .collect();
    let new_form = |old: Option<&Dict<'_>>| -> Result<Vec<u8>, SignError> {
        let extra = format!("/Fields [{}] /SigFlags 3", fields.join(" "));
        match old {
            Some(d) => rewrite(d.data(), &[b"Fields", b"SigFlags"], &extra),
            None => Ok(format!("<< {extra} >>").into_bytes()),
        }
    };
    match (form_raw, &form) {
        (Some(hayro::hayro_syntax::object::MaybeRef::Ref(r)), Some(d)) => {
            let id = hayro::hayro_syntax::object::ObjectIdentifier::from(r);
            objects.push(Obj {
                num: id.obj_number,
                generation: id.gen_number,
                body: new_form(Some(d))?,
            });
        }
        (_, form) => {
            catalog_extra.push_str("/AcroForm ");
            catalog_extra.push_str(&String::from_utf8_lossy(&new_form(form.as_ref())?));
        }
    }
    let mut replaced: Vec<&[u8]> = Vec::new();
    if !catalog_extra.is_empty() {
        replaced.push(b"AcroForm");
    }
    if lock {
        replaced.push(b"Perms");
        catalog_extra.push_str(&format!(" /Perms << /DocMDP {sig} 0 R >>"));
    }
    if !catalog_extra.is_empty() {
        objects.push(Obj {
            num: root.0,
            generation: root.1,
            body: rewrite(catalog.data(), &replaced, &catalog_extra)?,
        });
    }

    let mut out = write::append(original, tail, objects, next);

    // Where the holes ended up, then what they hold.
    let find = |hay: &[u8], needle: &[u8], from: usize| {
        hay[from..]
            .windows(needle.len())
            .position(|w| w == needle)
            .map(|p| p + from)
    };
    let range_at = find(
        &out,
        format!("/ByteRange {BYTE_RANGE_HOLE}").as_bytes(),
        original.len(),
    )
    .ok_or(SignError::Damaged)?
        + "/ByteRange ".len();
    let b = find(&out, b"/Contents <", range_at).ok_or(SignError::Damaged)? + "/Contents ".len();
    let c = b + room * 2 + 2;
    let d = out.len() - c;
    let range = format!("[0 {b} {c} {d}]");
    if range.len() > BYTE_RANGE_HOLE.len() {
        return Err(SignError::Failed(
            "The document is too large to sign.".into(),
        ));
    }
    let padded = format!("{range:<width$}", width = BYTE_RANGE_HOLE.len());
    out[range_at..range_at + padded.len()].copy_from_slice(padded.as_bytes());
    let cms = contents(&[&out[..b], &out[c..]])?;
    if cms.len() > room {
        return Err(SignError::Failed(
            "The signature is too large for the room left for it.".into(),
        ));
    }
    let hex = write::hex_string(&cms);
    // hex_string is `<…>`: only the digits go in.
    let digits = &hex.as_bytes()[1..hex.len() - 1];
    out[b + 1..b + 1 + digits.len()].copy_from_slice(digits);
    Ok(out)
}

/// `cms` with a timestamp on its signature, as an unsigned attribute.
fn with_timestamp(cms: &[u8], stamp: Stamp<'_>) -> Result<Vec<u8>, SignError> {
    use cms::content_info::ContentInfo;
    use cms::signed_data::{SignedData, SignerInfos};
    let failed = |_| SignError::Failed("The signature couldn't be made.".into());
    let info = ContentInfo::from_der(cms).map_err(failed)?;
    let mut signed = info.content.decode_as::<SignedData>().map_err(failed)?;
    let mut infos: Vec<_> = signed.signer_infos.0.iter().cloned().collect();
    let first = infos
        .first_mut()
        .ok_or(SignError::Failed("The signature couldn't be made.".into()))?;
    let token = stamp(first.signature.as_bytes()).map_err(SignError::Timestamp)?;
    let token = Any::from_der(&token).map_err(|_| {
        SignError::Timestamp("The timestamp service's timestamp can't be read.".into())
    })?;
    let attr = Attribute {
        oid: oid(super::signature::TIMESTAMP_TOKEN),
        values: SetOfVec::try_from(vec![token]).map_err(failed)?,
    };
    let mut unsigned = first.unsigned_attrs.take().unwrap_or_default();
    unsigned.insert(attr).map_err(failed)?;
    first.unsigned_attrs = Some(unsigned);
    signed.signer_infos = SignerInfos(SetOfVec::try_from(infos).map_err(failed)?);
    ContentInfo {
        content_type: info.content_type,
        content: Any::encode_from(&signed).map_err(failed)?,
    }
    .to_der()
    .map_err(failed)
}

/// A name for the new field, `prefix` and a number, that no other
/// top-level field has.
fn field_name(doc: &Document, prefix: &str) -> String {
    let xref = doc.pdf.xref();
    let taken: Vec<String> = xref
        .get::<Dict<'_>>(xref.root_id())
        .and_then(|c| c.get::<Dict<'_>>(b"AcroForm"))
        .and_then(|f| f.get::<Array<'_>>(b"Fields"))
        .map(|a| {
            a.iter::<Dict<'_>>()
                .filter_map(|f| {
                    f.get::<hayro::hayro_syntax::object::String<'_>>(b"T")
                        .map(|s| decode_text(s.as_bytes()))
                })
                .collect()
        })
        .unwrap_or_default();
    (1..)
        .map(|n| format!("{prefix}{n}"))
        .find(|n| !taken.contains(n))
        .unwrap_or_default()
}

/// A dictionary's body (`data`, without its `<< >>`) less `drop`, plus
/// `extra`, as a whole dictionary.
pub(super) fn rewrite(data: &[u8], drop: &[&[u8]], extra: &str) -> Result<Vec<u8>, SignError> {
    let whole = wrap(data, b"<<", b">>");
    let entries = write::dict_entries(&whole).ok_or(SignError::Damaged)?;
    let mut body = b"<< ".to_vec();
    for (k, v) in entries {
        if drop.contains(&k) {
            continue;
        }
        body.push(b'/');
        body.extend_from_slice(k);
        body.push(b' ');
        body.extend_from_slice(v);
        body.push(b'\n');
    }
    body.extend_from_slice(extra.as_bytes());
    body.extend_from_slice(b" >>");
    Ok(body)
}

/// `data` between `open` and `close`, unless it already is.
pub(super) fn wrap(data: &[u8], open: &[u8], close: &[u8]) -> Vec<u8> {
    let t = data.trim_ascii();
    if t.starts_with(open) && t.ends_with(close) {
        t.to_vec()
    } else {
        [open, t, close].concat()
    }
}

fn matrix(m: Affine) -> String {
    m.as_coeffs()
        .iter()
        .map(|v| num(*v))
        .collect::<Vec<_>>()
        .join(" ")
}

/// The box's drawing, `w` by `h` points, y up: the drawn signature or the
/// name on the left, and on the right who signed and when.
fn appearance(
    w: f32,
    h: f32,
    look: &Look,
    name: &str,
    when: &str,
    reason: Option<&str>,
) -> Vec<u8> {
    let pad = (w.min(h) * 0.08).max(2.);
    let half = w / 2.;
    let mut out = String::new();
    // Left: the signature itself; a clear gap, then who and when.
    let (lw, lh) = (half - pad * 2., h - pad * 2.);
    match look {
        Look::Drawn(strokes) => {
            let strokes: Vec<Vec<(f32, f32)>> = strokes
                .iter()
                .map(|s| s.iter().map(|p| (p[0], p[1])).collect())
                .collect();
            if let Some(kind) = Kind::signature(&strokes) {
                let (nw, nh) = kind.natural();
                let size = (lw / nw).min(lh / nh);
                let item = Item::new(0, kind, (0., 0.), 1.);
                let item = Item { size, ..item };
                let (iw, ih, _, content) = item.appearance();
                out.push_str(&format!(
                    "q 1 0 0 1 {} {} cm\n",
                    num((pad + (lw - iw) / 2.) as f64),
                    num((pad + (lh - ih) / 2.) as f64)
                ));
                out.push_str(&String::from_utf8_lossy(&content));
                out.push_str("\nQ\n");
            }
        }
        Look::Name => {
            let size = fit(name, lw, lh * 0.45);
            let x = pad + (lw - text_width(name) * size) / 2.;
            text(&mut out, name, x, h / 2. - size * 0.35, size);
        }
    }
    // Right: who and when.
    let mut lines = vec![
        "Digitally signed by".to_string(),
        name.to_string(),
        when.to_string(),
    ];
    if let Some(r) = reason.map(str::trim).filter(|r| !r.is_empty()) {
        lines.push(format!("Reason: {r}"));
    }
    let (rw, rh) = (half - pad * 2., h - pad * 2.);
    let size = lines
        .iter()
        .map(|l| fit(l, rw, rh / (lines.len() as f32 * 1.25)))
        .fold(f32::INFINITY, f32::min);
    let top = h - pad - (rh - size * 1.25 * lines.len() as f32) / 2.;
    for (i, line) in lines.iter().enumerate() {
        let base = top - size * (0.95 + 1.25 * i as f32);
        text(&mut out, line, half + pad, base, size);
    }
    out.into_bytes()
}

/// What a signature box `w` by `h` points will look like, drawn at
/// `scale` pixels per point on white: the same drawing signing writes.
pub fn sign_preview(
    w: f32,
    h: f32,
    look: &Look,
    name: &str,
    when: &str,
    reason: Option<&str>,
    scale: f32,
) -> Option<super::Bitmap> {
    let content = appearance(w, h, look, name, when, reason);
    let pdf = write::one_page(w as f64, h as f64, FONT_RESOURCES, &content);
    Document::open(Arc::new(pdf), "").ok()?.render(0, scale)
}

/// The font size at which `line` fits `w`, at most `h`.
fn fit(line: &str, w: f32, h: f32) -> f32 {
    let at_one = text_width(line).max(0.01);
    (w / at_one).min(h).max(1.)
}

fn text(out: &mut String, line: &str, x: f32, y: f32, size: f32) {
    let bytes: Vec<u8> = line.chars().map(win_ansi).collect();
    out.push_str(&format!(
        "BT /Helv {} Tf 0 g 1 0 0 1 {} {} Tm {} Tj ET\n",
        num(size as f64),
        num(x as f64),
        num(y as f64),
        write::hex_string(&bytes)
    ));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pdf::{Check, Status, Trust};
    use std::str::FromStr as _;

    fn sample() -> Arc<Vec<u8>> {
        Arc::new(write::one_page(
            300.,
            200.,
            "<< /Font << /F1 << /Type /Font /Subtype /Type1 /BaseFont /Helvetica >> >> >>",
            b"BT /F1 24 Tf 40 120 Td (Agreement) Tj ET",
        ))
    }

    fn spec() -> SignSpec {
        SignSpec {
            page: 0,
            rect: [20., 120., 280., 180.],
            look: Look::Name,
            reason: Some("I approve this document".into()),
            location: None,
            lock: false,
        }
    }

    fn time() -> SignTime {
        SignTime::now()
    }

    fn check(bytes: &Arc<Vec<u8>>) -> Vec<crate::pdf::Signature> {
        Document::open(bytes.clone(), "").unwrap().signatures(bytes)
    }

    #[test]
    fn a_personal_id_signs_and_the_signature_checks_out() {
        let id =
            DigitalId::create("Alex Example", Some("alex@example.org"), KeyKind::P256).unwrap();
        assert_eq!(id.signer.name, "Alex Example");
        assert_eq!(id.signer.email.as_deref(), Some("alex@example.org"));
        assert!(id.signer.self_made);
        let original = sample();
        let t = time();
        let signed = Arc::new(sign(&original, &id, &spec(), &t).unwrap());
        assert!(signed.starts_with(&original), "appended, not rewritten");
        let sigs = check(&signed);
        assert_eq!(sigs.len(), 1);
        let s = &sigs[0];
        assert_eq!(s.check, Check::Valid, "{:?}", s.check);
        assert_eq!(s.field, "Signature1");
        assert_eq!(s.who(), "Alex Example");
        assert_eq!(s.reason.as_deref(), Some("I approve this document"));
        assert_eq!(s.signed_at.as_deref(), Some(t.shown.as_str()));
        assert_eq!(s.signed_len, signed.len());
        assert_eq!(s.allows, None);
        let fp = id.signer.fingerprint.clone();
        assert_eq!(
            s.status(&Trust::new([fp.to_string()], [])),
            Status::Good {
                trusted: true,
                changed: false,
                note: None,
            }
        );
    }

    #[test]
    fn an_rsa_id_signs_too() {
        let id = DigitalId::create("Robin Rsa", None, KeyKind::Rsa).unwrap();
        let signed = Arc::new(sign(&sample(), &id, &spec(), &time()).unwrap());
        assert_eq!(check(&signed)[0].check, Check::Valid);
    }

    #[test]
    fn a_second_signature_keeps_the_first() {
        let a = DigitalId::create("First Person", None, KeyKind::P256).unwrap();
        let b = DigitalId::create("Second Person", None, KeyKind::P256).unwrap();
        let once = Arc::new(sign(&sample(), &a, &spec(), &time()).unwrap());
        let mut lower = spec();
        lower.rect = [20., 20., 280., 80.];
        lower.look = Look::Drawn(vec![vec![[0., 0.], [10., 5.], [20., 0.]]]);
        let twice = Arc::new(sign(&once, &b, &lower, &time()).unwrap());
        let sigs = check(&twice);
        assert_eq!(sigs.len(), 2);
        let first = sigs.iter().find(|s| s.who() == "First Person").unwrap();
        let second = sigs.iter().find(|s| s.who() == "Second Person").unwrap();
        assert_eq!(first.check, Check::Valid);
        assert_eq!(second.check, Check::Valid);
        assert_eq!(second.field, "Signature2");
        assert_eq!(
            first.later,
            crate::pdf::Changes {
                signatures: true,
                ..Default::default()
            },
            "signed again, nothing else"
        );
        assert!(matches!(
            first.status(&Trust::default()),
            Status::Good { changed: true, .. }
        ));
    }

    #[test]
    fn locking_certifies_and_refuses_more() {
        let id = DigitalId::create("Locker", None, KeyKind::P256).unwrap();
        let mut locked = spec();
        locked.lock = true;
        let signed = Arc::new(sign(&sample(), &id, &locked, &time()).unwrap());
        let sigs = check(&signed);
        assert_eq!(sigs[0].check, Check::Valid);
        assert_eq!(sigs[0].certifies, Some(1));
        assert_eq!(crate::pdf::certification(&sigs), Some(1));
        assert_eq!(sign(&signed, &id, &spec(), &time()), Err(SignError::Locked));
        // And a signed document can't be locked afterwards.
        let plain = Arc::new(sign(&sample(), &id, &spec(), &time()).unwrap());
        assert_eq!(
            sign(&plain, &id, &locked, &time()),
            Err(SignError::CantLock)
        );
    }

    #[test]
    fn a_digital_id_goes_through_a_p12_file() {
        let id = DigitalId::create("Pat Twelve", None, KeyKind::P256).unwrap();
        let file = id.to_p12("correct horse").unwrap();
        assert!(matches!(
            DigitalId::from_p12(&file, "wrong"),
            Err(IdError::WrongPassword)
        ));
        let back = DigitalId::from_p12(&file, "correct horse").unwrap();
        assert_eq!(back.signer, id.signer);
        let signed = Arc::new(sign(&sample(), &back, &spec(), &time()).unwrap());
        assert_eq!(check(&signed)[0].check, Check::Valid);
        assert!(matches!(
            DigitalId::from_p12(b"not a p12", ""),
            Err(IdError::Damaged)
        ));
    }

    #[test]
    fn an_expired_id_doesnt_sign() {
        let id = DigitalId::create("Old Timer", None, KeyKind::P256).unwrap();
        let later = SignTime::of(&jiff::Zoned::from_str("2040-01-01T00:00:00+00:00[UTC]").unwrap());
        assert!(matches!(
            sign(&sample(), &id, &spec(), &later),
            Err(SignError::Failed(_))
        ));
    }

    /// Signed with `id`, timestamped by `service`.
    fn stamped(
        id: &DigitalId,
        service: &crate::pdf::timestamp::tests::FakeService,
    ) -> Arc<Vec<u8>> {
        let stamp = |value: &[u8]| {
            let (req, nonce) = crate::pdf::timestamp::request(value);
            crate::pdf::timestamp::token_from_reply(&service.answer(&req), value, &nonce)
        };
        Arc::new(sign_with(&sample(), id, &spec(), &time(), Some(&stamp)).unwrap())
    }

    fn now() -> i64 {
        jiff::Timestamp::now().as_second()
    }

    #[test]
    fn a_timestamp_keeps_a_signature_good_after_its_id_expires() {
        use crate::pdf::timestamp::tests::FakeService;
        let id = DigitalId::create("Tim Stamp", None, KeyKind::P256).unwrap();
        let fp = id.signer.fingerprint.clone();
        let service = FakeService::new(now());
        let signed = stamped(&id, &service);
        let sigs = check(&signed);
        assert_eq!(sigs[0].check, Check::Valid);
        let ts = sigs[0].timestamp.as_ref().expect("a timestamp");
        assert_eq!(ts.check, Check::Valid);
        assert_eq!(ts.service, "Test Time Service");
        assert!(!ts.known);
        let ten_years = now() + 10 * 365 * 24 * 3600;
        let good = |note: Option<String>, trusted| Status::Good {
            trusted,
            changed: false,
            note,
        };

        // The service is trusted: the time is, and the ID was valid then.
        let trust = Trust::new([fp.clone()], [service.root.1.to_der().unwrap()]);
        assert_eq!(sigs[0].trusted_time(&trust), Some(service.at));
        assert_eq!(sigs[0].status_at(&trust, now()), good(None, true));
        assert_eq!(sigs[0].status_at(&trust, ten_years), good(None, true));

        // An unknown service's time counts for nothing: past the ID's
        // expiry it can't be vouched for.
        let only_signer = Trust::new([fp.clone()], []);
        assert_eq!(sigs[0].trusted_time(&only_signer), None);
        assert_eq!(sigs[0].status_at(&only_signer, now()), good(None, true));
        match sigs[0].status_at(&only_signer, ten_years) {
            Status::Good {
                trusted: false,
                note: Some(n),
                ..
            } => assert!(n.starts_with("its Digital ID expired on"), "{n}"),
            other => panic!("{other:?}"),
        }

        // Without a timestamp, likewise.
        let plain = check(&Arc::new(sign(&sample(), &id, &spec(), &time()).unwrap()));
        assert!(plain[0].timestamp.is_none());
        assert!(matches!(
            plain[0].status_at(&trust, ten_years),
            Status::Good {
                trusted: false,
                note: Some(_),
                ..
            }
        ));
    }

    #[test]
    fn a_revoked_id_breaks_a_signature_unless_trusted_time_came_first() {
        use crate::pdf::timestamp::tests::FakeService;
        use crate::pdf::{Revocation, Whose};
        let id = DigitalId::create("Revoked Later", None, KeyKind::P256).unwrap();
        let service = FakeService::new(now());
        let mut sigs = check(&stamped(&id, &service));
        let fp = id.signer.fingerprint.clone();
        let trust = Trust::new([fp.clone()], [service.root.1.to_der().unwrap()]);
        let revoked = |at| Revocation::Revoked {
            at,
            shown: "then".into(),
            whose: Whose::Signer,
            reason: None,
            online: true,
        };
        // Revoked after the trusted time it was signed at: still good.
        sigs[0].revocation = revoked(service.at + 3600);
        assert!(matches!(
            sigs[0].status(&trust),
            Status::Good { trusted: true, .. }
        ));
        // Without a trusted time, nothing shows it came first.
        let only_signer = Trust::new([fp], []);
        assert_eq!(
            sigs[0].status(&only_signer),
            Status::Bad("Its Digital ID was revoked on then.".into())
        );
        // Revoked before it was signed.
        sigs[0].revocation = revoked(service.at - 10);
        assert!(matches!(sigs[0].status(&trust), Status::Bad(_)));
    }

    #[test]
    fn a_trusted_time_after_the_id_expired_is_bad() {
        use crate::pdf::timestamp::tests::FakeService;
        let id = DigitalId::create("Late Signer", None, KeyKind::P256).unwrap();
        // The service says it was signed in ten years' time.
        let service = FakeService::new(now() + 10 * 365 * 24 * 3600);
        let sigs = check(&stamped(&id, &service));
        let trust = Trust::new([], [service.root.1.to_der().unwrap()]);
        match sigs[0].status_at(&trust, now()) {
            Status::Bad(why) => assert!(
                why.starts_with("It was signed when its Digital ID wasn't valid"),
                "{why}"
            ),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_failed_timestamp_signs_nothing() {
        let id = DigitalId::create("No Time", None, KeyKind::P256).unwrap();
        let stamp = |_: &[u8]| Err("The timestamp service didn't answer.".to_string());
        assert_eq!(
            sign_with(&sample(), &id, &spec(), &time(), Some(&stamp)),
            Err(SignError::Timestamp(
                "The timestamp service didn't answer.".into()
            ))
        );
    }

    #[test]
    fn the_box_is_drawn_where_it_was_put() {
        let id = DigitalId::create("Box Drawer", None, KeyKind::P256).unwrap();
        let signed = Arc::new(sign(&sample(), &id, &spec(), &time()).unwrap());
        let doc = Document::open(signed.clone(), "").unwrap();
        // Shown as part of the page: some ink where the box is, none
        // outside it.
        let img = doc.render(0, 1.0).unwrap();
        assert_eq!((img.width, img.height), (300, 200));
        let dark = |x0: u32, y0: u32, x1: u32, y1: u32| {
            (y0..y1).any(|y| (x0..x1).any(|x| img.rgba[((y * img.width + x) * 4) as usize] < 128))
        };
        assert!(dark(20, 120, 280, 180), "the box has the signer in it");
        assert!(!dark(0, 185, 300, 200), "nothing below it");
    }

    #[test]
    fn times_read_as_pdf_and_people_write_them() {
        let t = SignTime::of(
            &jiff::Zoned::from_str("2026-12-02T16:20:00+10:00[Australia/Brisbane]").unwrap(),
        );
        assert_eq!(t.pdf, "D:20261202162000+10'00'");
        assert_eq!(t.shown, "2026-12-02 16:20 +10:00");
    }

    /// Writes signed files for checking with other software:
    /// `MDEDIT_SIGNED_OUT=dir cargo test -p mdedit-core write_signed -- --ignored`.
    #[test]
    #[ignore]
    fn write_signed_files_for_other_readers() {
        let dir = std::path::PathBuf::from(std::env::var("MDEDIT_SIGNED_OUT").unwrap());
        let rsa = DigitalId::create("Robin Rsa", Some("robin@example.org"), KeyKind::Rsa).unwrap();
        let ec = DigitalId::create("Elliot Curve", None, KeyKind::P256).unwrap();
        let one = Arc::new(sign(&sample(), &rsa, &spec(), &time()).unwrap());
        std::fs::write(dir.join("signed-once.pdf"), &*one).unwrap();
        let mut lower = spec();
        lower.rect = [20., 20., 280., 80.];
        lower.look = Look::Drawn(vec![vec![[0., 10.], [10., 0.], [20., 10.], [30., 0.]]]);
        let two = sign(&one, &ec, &lower, &time()).unwrap();
        std::fs::write(dir.join("signed-twice.pdf"), &two).unwrap();
        let mut locked = spec();
        locked.lock = true;
        std::fs::write(
            dir.join("locked.pdf"),
            sign(&sample(), &rsa, &locked, &time()).unwrap(),
        )
        .unwrap();
        std::fs::write(dir.join("rsa.p12"), rsa.to_p12("pw").unwrap()).unwrap();
    }

    #[test]
    fn tlv_lengths() {
        assert_eq!(tlv(4, &[1, 2]), [4, 2, 1, 2]);
        let long = tlv(4, &[0; 300]);
        assert_eq!(&long[..4], &[4, 0x82, 1, 44]);
    }
}
