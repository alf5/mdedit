//! The EU trusted lists: who may issue qualified certificates and give
//! qualified timestamps in the EU (eIDAS), so a signature from one of them
//! can show as verified without anyone trusting it by hand.
//!
//! The European Commission publishes a list of lists (the "LOTL"), signed,
//! naming each country's list and the certificates that country signs it
//! with. Each country's list names its trust service providers and their
//! services: each service's certificate, what it is for, and its standing
//! over time (granted, withdrawn, ...).
//!
//! Everything here is checked before it is believed:
//!
//! - The list of lists must be signed by a certificate mdedit ships with
//!   (see `eu/README.md`) or one a list they signed names for the job.
//! - A country's list must be signed by a certificate the list of lists
//!   names for that country.
//! - The signature must cover the whole document: one signature, its
//!   reference to the whole document transformed only by removing the
//!   signature itself and canonicalizing, so nothing outside what was signed
//!   is read.
//!
//! A signer counts as vouched for when their certificate is a qualified one
//! (it says so, as eIDAS asks) issued through a qualified certificate
//! service in good standing at the time it was signed; a timestamp, when
//! its service is a qualified timestamp service in good standing then.
//!
//! This makes no network calls: the caller fetches, and hands the lists
//! in.

use std::collections::HashMap;
use std::str::FromStr as _;

use base64::Engine as _;
use der::asn1::ObjectIdentifier as Oid;
use der::{Decode as _, Encode as _};
use roxmltree::{Document as Xml, Node};
use x509_cert::Certificate;

use super::trust::{reaches, signed_by, valid_at};

/// Where the EU list of lists is published.
pub const LOTL_URL: &str = "https://ec.europa.eu/tools/lotl/eu-lotl.xml";

/// The certificates the Commission signs the list of lists with, as of
/// sequence 399 (see `eu/README.md`).
const LOTL_SIGNERS: [&[u8]; 6] = [
    include_bytes!("eu/lotl-signer-1.der"),
    include_bytes!("eu/lotl-signer-2.der"),
    include_bytes!("eu/lotl-signer-3.der"),
    include_bytes!("eu/lotl-signer-4.der"),
    include_bytes!("eu/lotl-signer-5.der"),
    include_bytes!("eu/lotl-signer-6.der"),
];

const TSL: &str = "http://uri.etsi.org/02231/v2#";
const DSIG: &str = "http://www.w3.org/2000/09/xmldsig#";
const XML: &str = "http://www.w3.org/XML/1998/namespace";
const TSL_MIME: &str = "application/vnd.etsi.tsl+xml";
const LOTL_TYPE: &str = "http://uri.etsi.org/TrstSvc/TrustedList/TSLType/EUlistofthelists";

const QUALIFIED_CERTIFICATES: &str = "http://uri.etsi.org/TrstSvc/Svctype/CA/QC";
const QUALIFIED_TIMESTAMPS: &str = "http://uri.etsi.org/TrstSvc/Svctype/TSA/QTST";
/// Standings in which a service may be relied on: granted, and before
/// eIDAS (2016) the directive's equivalents.
const GOOD: [&str; 4] = [
    "http://uri.etsi.org/TrstSvc/TrustedList/Svcstatus/granted",
    "http://uri.etsi.org/TrstSvc/TrustedList/Svcstatus/undersupervision",
    "http://uri.etsi.org/TrstSvc/TrustedList/Svcstatus/accredited",
    "http://uri.etsi.org/TrstSvc/TrustedList/Svcstatus/supervisionincessation",
];
const EXT: &str = "http://uri.etsi.org/TrstSvc/TrustedList/SvcInfoExt/";

/// The transforms a whole-document reference may use: dropping the
/// signature, and canonicalizing. Anything else (an XPath filter, say)
/// could leave part of the document out of what was signed.
const ALLOWED_TRANSFORMS: [&str; 6] = [
    "http://www.w3.org/2000/09/xmldsig#enveloped-signature",
    "http://www.w3.org/2001/10/xml-exc-c14n#",
    "http://www.w3.org/2001/10/xml-exc-c14n#WithComments",
    "http://www.w3.org/TR/2001/REC-xml-c14n-20010315",
    "http://www.w3.org/TR/2001/REC-xml-c14n-20010315#WithComments",
    "http://www.w3.org/2006/12/xml-c14n11",
];
const ENVELOPED: &str = "http://www.w3.org/2000/09/xmldsig#enveloped-signature";

/// eIDAS: a certificate saying it is qualified (ETSI EN 319 412-5).
const QC_STATEMENTS: &str = "1.3.6.1.5.5.7.1.3";
const QC_COMPLIANCE: &str = "0.4.0.1862.1.1";

/// The certificates mdedit starts from to believe a list of lists.
pub fn lotl_signers() -> Vec<Vec<u8>> {
    LOTL_SIGNERS.iter().map(|d| d.to_vec()).collect()
}

/// A country's list, as the list of lists points to it.
#[derive(Clone, Debug, PartialEq)]
pub struct Pointer {
    /// The country code, as the lists write it ("DE", "EL" for Greece).
    pub territory: String,
    pub url: String,
    /// The certificates the country signs its list with (DER).
    signers: Vec<Vec<u8>>,
}

/// The EU list of lists, checked.
#[derive(Clone, Debug)]
pub struct ListOfLists {
    pub sequence: u64,
    /// When the next one is due (seconds since 1970).
    pub next_update: Option<i64>,
    /// The certificates the Commission may sign the next one with.
    pub signers: Vec<Vec<u8>>,
    /// The countries' lists.
    pub lists: Vec<Pointer>,
}

/// One trust service, as a country's list gives it.
#[derive(Clone, Debug)]
pub struct Service {
    /// Who provides it.
    pub provider: String,
    pub name: String,
    qualified_timestamps: bool,
    certs: Vec<Certificate>,
    /// Its standing from each time on (seconds since 1970), oldest first:
    /// whether it could be relied on (for certificates, for signatures or
    /// seals).
    standing: Vec<(i64, bool)>,
}

impl Service {
    /// Could it be relied on at `at`?
    fn good_at(&self, at: i64) -> bool {
        self.standing
            .iter()
            .rev()
            .find(|(from, _)| *from <= at)
            .is_some_and(|(_, good)| *good)
    }
}

/// A country's list, checked: its qualified certificate and timestamp
/// services.
#[derive(Clone, Debug)]
pub struct TrustedList {
    pub territory: String,
    pub sequence: u64,
    /// When it was issued, and the next is due (seconds since 1970).
    pub issued: i64,
    pub next_update: Option<i64>,
    pub services: Vec<Service>,
}

/// Why a signer or timestamp is vouched for: the service, and whose list
/// it is on.
#[derive(Clone, Debug, PartialEq)]
pub struct Vouch {
    pub provider: String,
    pub territory: String,
}

/// The countries' lists, ready to ask.
#[derive(Debug, Default)]
pub struct EuTrust {
    lists: Vec<TrustedList>,
    /// For each certificate subject (DER), the services with a certificate
    /// for it: (list, service, certificate).
    by_subject: HashMap<Vec<u8>, Vec<(usize, usize, usize)>>,
}

impl EuTrust {
    pub fn new(lists: Vec<TrustedList>) -> EuTrust {
        let mut by_subject: HashMap<Vec<u8>, Vec<(usize, usize, usize)>> = HashMap::new();
        for (l, list) in lists.iter().enumerate() {
            for (s, service) in list.services.iter().enumerate() {
                for (c, cert) in service.certs.iter().enumerate() {
                    if let Ok(subject) = cert.tbs_certificate.subject.to_der() {
                        by_subject.entry(subject).or_default().push((l, s, c));
                    }
                }
            }
        }
        EuTrust { lists, by_subject }
    }

    /// The lists, each country's once.
    pub fn lists(&self) -> &[TrustedList] {
        &self.lists
    }

    /// A service in good standing at `at`, of the kind wanted, whose
    /// certificate is `cert` itself (same name and key) or issued `cert`.
    /// The dates and reach judged are the listed certificate's, not those
    /// of whatever copy came with the document: it must be valid at `at`
    /// and allow `below` issuers under it.
    fn service_for(
        &self,
        cert: &Certificate,
        at: i64,
        timestamps: bool,
        itself: bool,
        below: usize,
    ) -> Option<(usize, usize)> {
        let tbs = &cert.tbs_certificate;
        let key = if itself { &tbs.subject } else { &tbs.issuer };
        let found = self.by_subject.get(&key.to_der().ok()?)?;
        found.iter().find_map(|&(l, s, c)| {
            let service = &self.lists[l].services[s];
            let listed = &service.certs[c];
            let theirs = &listed.tbs_certificate;
            let matches = if itself {
                theirs.subject_public_key_info == tbs.subject_public_key_info
            } else {
                signed_by(cert, &theirs.subject_public_key_info)
            };
            (matches
                && service.qualified_timestamps == timestamps
                && service.good_at(at)
                && valid_at(listed, at)
                && reaches(listed, below))
            .then_some((l, s))
        })
    }

    fn vouch(&self, (l, s): (usize, usize)) -> Vouch {
        Vouch {
            provider: self.lists[l].services[s].provider.clone(),
            territory: self.lists[l].territory.clone(),
        }
    }

    /// Is the signer of `chain` (their certificate first, then its
    /// issuers) vouched for at `at`: a qualified certificate, from a
    /// qualified certificate service in good standing then, every issuer
    /// between valid then?
    pub(super) fn signer(&self, chain: &[Certificate], at: i64) -> Option<Vouch> {
        let leaf = chain.first()?;
        if !is_qualified(leaf) {
            return None;
        }
        for (i, cert) in chain.iter().enumerate().skip(1) {
            if !valid_at(cert, at) {
                return None;
            }
            if let Some(found) = self.service_for(cert, at, false, true, i - 1) {
                return Some(self.vouch(found));
            }
        }
        // The service's certificate issued the last one shown.
        let top = chain.last()?;
        self.service_for(top, at, false, false, chain.len() - 1)
            .map(|found| self.vouch(found))
    }

    /// Is the timestamp service whose certificate starts `chain` a
    /// qualified one, in good standing at `at`? (That its certificate is
    /// one for timestamps, and its chain valid then, is checked with the
    /// timestamp.)
    pub(super) fn timestamp(&self, chain: &[Certificate], at: i64) -> Option<Vouch> {
        for (i, cert) in chain.iter().enumerate() {
            if let Some(found) = self.service_for(cert, at, true, true, i.saturating_sub(1)) {
                return Some(self.vouch(found));
            }
        }
        // Some lists name the timestamp service by its issuer's certificate.
        let top = chain.last()?;
        self.service_for(top, at, true, false, chain.len() - 1)
            .map(|found| self.vouch(found))
    }
}

/// Does the certificate say it is a qualified one (eIDAS)?
pub(super) fn is_qualified(cert: &Certificate) -> bool {
    #[derive(der::Sequence)]
    struct Statement {
        id: Oid,
        info: Option<der::Any>,
    }
    let Some(ext) = cert.tbs_certificate.extensions.as_ref().and_then(|e| {
        e.iter()
            .find(|e| e.extn_id == Oid::new_unwrap(QC_STATEMENTS))
    }) else {
        return false;
    };
    Vec::<Statement>::from_der(ext.extn_value.as_bytes())
        .is_ok_and(|s| s.iter().any(|s| s.id == Oid::new_unwrap(QC_COMPLIANCE)))
}

/// Read the EU list of lists, believing it only if one of `signers`
/// signed it.
pub fn read_list_of_lists(xml: &[u8], signers: &[Vec<u8>]) -> Result<ListOfLists, String> {
    let text = checked(xml, signers)?;
    let doc = parse(&text)?;
    let info =
        child(doc.root_element(), "SchemeInformation").ok_or("It has no scheme information.")?;
    if text_of(child(info, "TSLType")) != LOTL_TYPE {
        return Err("It isn't the EU list of lists.".into());
    }
    let mut own = Vec::new();
    let mut lists = Vec::new();
    for ptr in descendants(info, "OtherTSLPointer") {
        let Some(location) = child(ptr, "TSLLocation").map(|n| text_of(Some(n))) else {
            continue;
        };
        let other = descendants(ptr, "OtherInformation").collect::<Vec<_>>();
        let find = |name: &str| {
            other
                .iter()
                .flat_map(|o| o.children())
                .find(|n| n.is_element() && n.tag_name().name() == name)
                .map(|n| text_of(Some(n)))
        };
        if find("MimeType").as_deref() != Some(TSL_MIME) {
            continue;
        }
        let Some(territory) = find("SchemeTerritory") else {
            continue;
        };
        let certs = certificates_in(child(ptr, "ServiceDigitalIdentities"));
        if territory == "EU" {
            own.extend(certs);
        } else {
            lists.push(Pointer {
                territory,
                url: location,
                signers: certs,
            });
        }
    }
    if own.is_empty() {
        return Err("It doesn't name who signs it.".into());
    }
    Ok(ListOfLists {
        sequence: text_of(child(info, "TSLSequenceNumber"))
            .parse()
            .unwrap_or(0),
        next_update: child(info, "NextUpdate").and_then(|n| time(&text_of(child(n, "dateTime")))),
        signers: own,
        lists,
    })
}

/// The pivot lists a list of lists names, oldest first, unchecked: where
/// to look for the certificates that hand over from older signers to the
/// current ones. Only the Commission's own addresses.
pub fn pivots(xml: &[u8]) -> Vec<String> {
    let Ok(text) = std::str::from_utf8(xml) else {
        return Vec::new();
    };
    let Ok(doc) = parse(text) else {
        return Vec::new();
    };
    let Some(info) = child(doc.root_element(), "SchemeInformation") else {
        return Vec::new();
    };
    let mut out: Vec<String> = descendants(info, "SchemeInformationURI")
        .flat_map(|n| n.children())
        .filter(|n| n.is_element() && n.tag_name().name() == "URI")
        .map(|n| text_of(Some(n)))
        .filter(|u| {
            u.starts_with("https://ec.europa.eu/tools/lotl/eu-lotl-pivot-") && u.ends_with(".xml")
        })
        .collect();
    // Written newest first.
    out.reverse();
    out.dedup();
    out
}

/// Read a country's list, believing it only if a certificate the list of
/// lists names for that country signed it.
pub fn read_trusted_list(xml: &[u8], pointer: &Pointer) -> Result<TrustedList, String> {
    let text = checked(xml, &pointer.signers)?;
    let doc = parse(&text)?;
    let root = doc.root_element();
    let info = child(root, "SchemeInformation").ok_or("It has no scheme information.")?;
    let territory = text_of(child(info, "SchemeTerritory"));
    if territory != pointer.territory {
        return Err(format!(
            "It is {territory}'s list, not {}'s.",
            pointer.territory
        ));
    }
    let mut services = Vec::new();
    for tsp in descendants(root, "TrustServiceProvider") {
        let provider = name_in(child(tsp, "TSPInformation").and_then(|i| child(i, "TSPName")));
        for svc in descendants(tsp, "TSPService") {
            if let Some(service) = read_service(svc, &provider) {
                services.push(service);
            }
        }
    }
    Ok(TrustedList {
        territory,
        sequence: text_of(child(info, "TSLSequenceNumber"))
            .parse()
            .unwrap_or(0),
        issued: time(&text_of(child(info, "ListIssueDateTime"))).unwrap_or(0),
        next_update: child(info, "NextUpdate").and_then(|n| time(&text_of(child(n, "dateTime")))),
        services,
    })
}

/// One service, if it is a qualified certificate or timestamp service
/// with certificates given.
fn read_service(svc: Node, provider: &str) -> Option<Service> {
    let info = child(svc, "ServiceInformation")?;
    let kind = text_of(child(info, "ServiceTypeIdentifier"));
    let qualified_timestamps = match kind.as_str() {
        QUALIFIED_CERTIFICATES => false,
        QUALIFIED_TIMESTAMPS => true,
        _ => return None,
    };
    let certs: Vec<Certificate> = certificates_in(child(info, "ServiceDigitalIdentity"))
        .iter()
        .filter_map(|d| Certificate::from_der(d).ok())
        .collect();
    if certs.is_empty() {
        return None;
    }
    // The standing now, and each before it.
    let mut standing = Vec::new();
    let entries = std::iter::once(info).chain(
        child(svc, "ServiceHistory")
            .into_iter()
            .flat_map(|h| h.children())
            .filter(|n| is(n, "ServiceHistoryInstance")),
    );
    for entry in entries {
        let Some(from) = time(&text_of(child(entry, "StatusStartingTime"))) else {
            continue;
        };
        let status = text_of(child(entry, "ServiceStatus"));
        let same_kind = text_of(child(entry, "ServiceTypeIdentifier")) == kind;
        let good = same_kind
            && GOOD.contains(&status.as_str())
            && (qualified_timestamps || for_signatures(entry));
        standing.push((from, good));
    }
    standing.sort_by_key(|(from, _)| *from);
    Some(Service {
        provider: provider.to_string(),
        name: name_in(child(info, "ServiceName")),
        qualified_timestamps,
        certs,
        standing,
    })
}

/// Is a certificate service (at one point in its history) for
/// signatures or seals? Unless it says what it is for, for everything.
fn for_signatures(entry: Node) -> bool {
    let uses: Vec<String> = descendants(entry, "AdditionalServiceInformation")
        .filter_map(|a| child(a, "URI"))
        .map(|u| text_of(Some(u)))
        .filter_map(|u| u.strip_prefix(EXT).map(str::to_string))
        .filter(|u| {
            ["ForeSignatures", "ForeSeals", "ForWebSiteAuthentication"].contains(&u.as_str())
        })
        .collect();
    uses.is_empty() || uses.iter().any(|u| u != "ForWebSiteAuthentication")
}

// ---------- the signature ----------

/// The document as text, if one of `signers` signed all of it.
fn checked(xml: &[u8], signers: &[Vec<u8>]) -> Result<String, String> {
    let text = std::str::from_utf8(xml)
        .map_err(|_| "It isn't a trusted list.".to_string())?
        .to_string();
    // No document type: its entities are a way to make a parser do
    // endless work, and no trusted list has one.
    if text.contains("<!DOCTYPE") || text.contains("<!ENTITY") {
        return Err("It isn't a trusted list.".into());
    }
    let doc = parse(&text)?;
    let root = doc.root_element();
    if !(root.tag_name().namespace() == Some(TSL)
        && root.tag_name().name() == "TrustServiceStatusList")
    {
        return Err("It isn't a trusted list.".into());
    }
    // Exactly one signature, on the list itself, signing all of it.
    let sigs: Vec<Node> = doc
        .descendants()
        .filter(|n| n.tag_name().namespace() == Some(DSIG) && n.tag_name().name() == "Signature")
        .collect();
    let [sig] = sigs[..] else {
        return Err("It isn't signed once.".into());
    };
    if sig.parent() != Some(root) {
        return Err("Its signature isn't on the list itself.".into());
    }
    let whole: Vec<Node> = sig
        .children()
        .filter(|n| is_dsig(n, "SignedInfo"))
        .flat_map(|si| si.children())
        .filter(|n| is_dsig(n, "Reference") && n.attribute("URI") == Some(""))
        .collect();
    let [whole] = whole[..] else {
        return Err("Its signature doesn't cover the whole list.".into());
    };
    let transforms: Vec<&str> = whole
        .children()
        .filter(|n| is_dsig(n, "Transforms"))
        .flat_map(|t| t.children())
        .filter(|n| is_dsig(n, "Transform"))
        .map(|t| t.attribute("Algorithm").unwrap_or(""))
        .collect();
    if !transforms.contains(&ENVELOPED)
        || transforms.iter().any(|t| !ALLOWED_TRANSFORMS.contains(t))
    {
        return Err("Its signature doesn't cover the whole list.".into());
    }
    drop(doc);

    let mut keys = bergshamra_keys::KeysManager::new();
    for der in signers {
        if let Ok(key) = bergshamra_keys::loader::load_x509_cert_der(der) {
            keys.add_key(key);
        }
    }
    let mut ctx = bergshamra_dsig::DsigContext::new(keys);
    // Only the keys given, never one the document carries; their
    // certificates are believed because the list of lists names them, so
    // no chain or dates are checked here.
    ctx.trusted_keys_only = true;
    ctx.insecure = true;
    // XAdES signs properties kept inside the signature, which strict mode
    // refuses; the whole-document reference is checked above instead.
    ctx.strict_verification = false;
    match bergshamra_dsig::verify::verify(&ctx, &text) {
        Ok(bergshamra_dsig::verify::VerifyResult::Valid { references, .. })
            if references.iter().all(|r| r.digest_verified)
                && references.iter().any(|r| r.uri.is_empty()) =>
        {
            Ok(text)
        }
        Ok(_) | Err(_) => Err("Its signature doesn't check out.".into()),
    }
}

// ---------- reading ----------

fn parse(text: &str) -> Result<Xml<'_>, String> {
    Xml::parse(text).map_err(|e| format!("It can't be read ({e})."))
}

fn is(n: &Node, name: &str) -> bool {
    n.is_element() && n.tag_name().namespace() == Some(TSL) && n.tag_name().name() == name
}

fn is_dsig(n: &Node, name: &str) -> bool {
    n.is_element() && n.tag_name().namespace() == Some(DSIG) && n.tag_name().name() == name
}

fn child<'a, 'i>(n: Node<'a, 'i>, name: &str) -> Option<Node<'a, 'i>> {
    n.children().find(|c| is(c, name))
}

/// Elements named `name` under `n`, not looking inside a signature.
fn descendants<'a, 'i: 'a>(
    n: Node<'a, 'i>,
    name: &'a str,
) -> impl Iterator<Item = Node<'a, 'i>> + 'a {
    let mut stack: Vec<Node<'a, 'i>> = n.children().collect::<Vec<_>>();
    stack.reverse();
    std::iter::from_fn(move || {
        while let Some(next) = stack.pop() {
            if is_dsig(&next, "Signature") {
                continue;
            }
            let mut kids: Vec<Node> = next.children().collect();
            kids.reverse();
            stack.extend(kids);
            if next.is_element() && next.tag_name().name() == name {
                return Some(next);
            }
        }
        None
    })
}

fn text_of(n: Option<Node>) -> String {
    n.map(|n| {
        n.children()
            .filter(|c| c.is_text())
            .filter_map(|c| c.text())
            .collect::<String>()
            .trim()
            .to_string()
    })
    .unwrap_or_default()
}

/// A name, in English where there is one.
fn name_in(n: Option<Node>) -> String {
    let names: Vec<Node> = n
        .into_iter()
        .flat_map(|n| n.children())
        .filter(|c| is(c, "Name"))
        .collect();
    let en = names.iter().find(|c| {
        c.attribute((XML, "lang"))
            .is_some_and(|l| l.eq_ignore_ascii_case("en"))
    });
    text_of(en.or(names.first()).copied())
}

/// The X.509 certificates (DER) given under `n`.
fn certificates_in(n: Option<Node>) -> Vec<Vec<u8>> {
    let Some(n) = n else {
        return Vec::new();
    };
    let mut out: Vec<Vec<u8>> = Vec::new();
    for c in descendants(n, "X509Certificate").filter(|c| c.tag_name().namespace() == Some(TSL)) {
        let b64: String = text_of(Some(c)).split_whitespace().collect();
        if let Ok(der) = base64::engine::general_purpose::STANDARD.decode(b64)
            && !out.contains(&der)
        {
            out.push(der);
        }
    }
    out
}

/// An `xsd:dateTime` in seconds since 1970.
fn time(s: &str) -> Option<i64> {
    jiff::Timestamp::from_str(s.trim())
        .ok()
        .map(|t| t.as_second())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::pdf::trust::tests::{cert, validity};
    use p256::pkcs8::EncodePrivateKey as _;
    use x509_cert::builder::{Builder as _, CertificateBuilder, Profile};
    use x509_cert::name::Name;
    use x509_cert::serial_number::SerialNumber;
    use x509_cert::spki::SubjectPublicKeyInfoOwned;

    type Keyed = (p256::ecdsa::SigningKey, Certificate);

    fn now() -> i64 {
        jiff::Timestamp::now().as_second()
    }

    fn when(t: i64) -> String {
        jiff::Timestamp::from_second(t).unwrap().to_string()
    }

    fn b64(c: &Certificate) -> String {
        base64::engine::general_purpose::STANDARD.encode(c.to_der().unwrap())
    }

    /// The statement that makes a certificate a qualified one.
    struct QcCompliance;

    impl der::oid::AssociatedOid for QcCompliance {
        const OID: Oid = Oid::new_unwrap(QC_STATEMENTS);
    }

    impl der::Encode for QcCompliance {
        fn encoded_len(&self) -> der::Result<der::Length> {
            vec![vec![Oid::new_unwrap(QC_COMPLIANCE)]].encoded_len()
        }

        fn encode(&self, w: &mut impl der::Writer) -> der::Result<()> {
            vec![vec![Oid::new_unwrap(QC_COMPLIANCE)]].encode(w)
        }
    }

    impl x509_cert::ext::AsExtension for QcCompliance {
        fn critical(&self, _: &Name, _: &[x509_cert::ext::Extension]) -> bool {
            false
        }
    }

    /// A person's certificate from `issuer`, qualified or not.
    pub(crate) fn person(name: &str, issuer: &Keyed, qualified: bool) -> Keyed {
        let key = p256::ecdsa::SigningKey::random(&mut rand_core::OsRng);
        let spki = SubjectPublicKeyInfoOwned::from_key(*key.verifying_key()).unwrap();
        let profile = Profile::Leaf {
            issuer: issuer.1.tbs_certificate.subject.clone(),
            enable_key_agreement: false,
            enable_key_encipherment: false,
        };
        let subject = Name::from_str(&format!("CN={name}")).unwrap();
        let mut b = CertificateBuilder::new(
            profile,
            SerialNumber::new(&[9, 9]).unwrap(),
            validity(3600 * 24 * 365 * 5),
            subject,
            spki,
            &issuer.0,
        )
        .unwrap();
        if qualified {
            b.add_extension(&QcCompliance).unwrap();
        }
        (key, b.build::<p256::ecdsa::DerSignature>().unwrap())
    }

    /// A service's entry: its type, certificate, and standing from each
    /// time, with what it is for (`None`: unsaid).
    pub(crate) struct Entry<'a> {
        pub kind: &'a str,
        pub cert: &'a Certificate,
        pub standing: Vec<(&'a str, i64)>,
        pub uses: Option<&'a str>,
    }

    fn status(s: &str) -> String {
        format!("http://uri.etsi.org/TrstSvc/TrustedList/Svcstatus/{s}")
    }

    fn info(e: &Entry, (s, from): (&str, i64), history: bool) -> String {
        let tag = if history {
            "ServiceHistoryInstance"
        } else {
            "ServiceInformation"
        };
        let uses = e.uses.map_or(String::new(), |u| {
            format!(
                "<ServiceInformationExtensions><Extension Critical=\"true\"><AdditionalServiceInformation>\
                 <URI>{EXT}{u}</URI></AdditionalServiceInformation></Extension></ServiceInformationExtensions>"
            )
        });
        format!(
            "<{tag}><ServiceTypeIdentifier>{}</ServiceTypeIdentifier>\
             <ServiceName><Name xml:lang=\"en\">Test Service</Name></ServiceName>\
             <ServiceDigitalIdentity><DigitalId><X509Certificate>{}</X509Certificate></DigitalId></ServiceDigitalIdentity>\
             <ServiceStatus>{}</ServiceStatus><StatusStartingTime>{}</StatusStartingTime>{uses}</{tag}>",
            e.kind,
            b64(e.cert),
            status(s),
            when(from)
        )
    }

    /// A country's list, unsigned (with a signature to fill in).
    pub(crate) fn list_xml(territory: &str, entries: &[Entry], reference: &str) -> String {
        let services: String = entries
            .iter()
            .map(|e| {
                let (now, before) = e.standing.split_last().unwrap();
                let history: String = before.iter().rev().map(|&st| info(e, st, true)).collect();
                let history = if history.is_empty() {
                    String::new()
                } else {
                    format!("<ServiceHistory>{history}</ServiceHistory>")
                };
                format!("<TSPService>{}{history}</TSPService>", info(e, *now, false))
            })
            .collect();
        format!(
            "<TrustServiceStatusList xmlns=\"{TSL}\" Id=\"tsl\"><SchemeInformation>\
             <TSLSequenceNumber>7</TSLSequenceNumber>\
             <TSLType>http://uri.etsi.org/TrstSvc/TrustedList/TSLType/EUgeneric</TSLType>\
             <SchemeTerritory>{territory}</SchemeTerritory>\
             <ListIssueDateTime>2026-11-01T00:00:00Z</ListIssueDateTime>\
             <NextUpdate><dateTime>2027-05-01T00:00:00Z</dateTime></NextUpdate></SchemeInformation>\
             <TrustServiceProviderList><TrustServiceProvider><TSPInformation><TSPName>\
             <Name xml:lang=\"de\">Testanbieter</Name><Name xml:lang=\"en\">Test Provider</Name>\
             </TSPName></TSPInformation><TSPServices>{services}</TSPServices></TrustServiceProvider>\
             </TrustServiceProviderList>{}</TrustServiceStatusList>",
            template(reference)
        )
    }

    /// An enveloped signature to fill in, its one reference `reference`.
    fn template(reference: &str) -> String {
        format!(
            "<ds:Signature xmlns:ds=\"{DSIG}\"><ds:SignedInfo>\
             <ds:CanonicalizationMethod Algorithm=\"http://www.w3.org/2001/10/xml-exc-c14n#\"/>\
             <ds:SignatureMethod Algorithm=\"http://www.w3.org/2001/04/xmldsig-more#ecdsa-sha256\"/>\
             {reference}</ds:SignedInfo><ds:SignatureValue></ds:SignatureValue></ds:Signature>"
        )
    }

    fn reference(uri: &str, transforms: &[&str]) -> String {
        let t: String = transforms
            .iter()
            .map(|a| format!("<ds:Transform Algorithm=\"{a}\"/>"))
            .collect();
        format!(
            "<ds:Reference URI=\"{uri}\"><ds:Transforms>{t}</ds:Transforms>\
             <ds:DigestMethod Algorithm=\"http://www.w3.org/2001/04/xmlenc#sha256\"/>\
             <ds:DigestValue></ds:DigestValue></ds:Reference>"
        )
    }

    pub(crate) fn whole() -> String {
        reference("", &[ENVELOPED, "http://www.w3.org/2001/10/xml-exc-c14n#"])
    }

    /// `xml` with its signature filled in by `signer`.
    pub(crate) fn sign(xml: &str, signer: &Keyed) -> Vec<u8> {
        let pem = signer.0.to_pkcs8_pem(p256::pkcs8::LineEnding::LF).unwrap();
        let mut keys = bergshamra_keys::KeysManager::new();
        keys.add_key(bergshamra_keys::loader::load_ec_p256_private_pem(pem.as_bytes()).unwrap());
        let ctx = bergshamra_dsig::DsigContext::new(keys);
        bergshamra_dsig::sign::sign(&ctx, xml).unwrap().into_bytes()
    }

    fn pointer(territory: &str, signer: &Keyed) -> Pointer {
        Pointer {
            territory: territory.into(),
            url: "https://example.org/tl.xml".into(),
            signers: vec![signer.1.to_der().unwrap()],
        }
    }

    const QC: &str = QUALIFIED_CERTIFICATES;

    #[test]
    fn a_list_is_believed_only_as_its_country_signed_it() {
        let signer = cert("DE List Signer", false, None);
        let ca = cert("Test QCA", true, None);
        let e = [Entry {
            kind: QC,
            cert: &ca.1,
            standing: vec![("granted", 1_500_000_000)],
            uses: None,
        }];
        let xml = list_xml("DE", &e, &whole());
        let signed = sign(&xml, &signer);
        let list = read_trusted_list(&signed, &pointer("DE", &signer)).unwrap();
        assert_eq!(list.territory, "DE");
        assert_eq!(list.sequence, 7);
        assert_eq!(list.services.len(), 1);
        assert_eq!(list.services[0].provider, "Test Provider");
        assert_eq!(list.services[0].name, "Test Service");

        // Anyone else's signature,
        let other = cert("Someone Else", false, None);
        let err = read_trusted_list(&sign(&xml, &other), &pointer("DE", &signer)).unwrap_err();
        assert_eq!(err, "Its signature doesn't check out.");
        // a change after signing,
        let text = String::from_utf8(signed.clone()).unwrap();
        let changed = text.replace("Test Provider", "Evil Provider");
        let err = read_trusted_list(changed.as_bytes(), &pointer("DE", &signer)).unwrap_err();
        assert_eq!(err, "Its signature doesn't check out.");
        // a service slipped in after signing,
        let extra = text.replacen(
            "<TSPServices>",
            &format!("<TSPServices>{}", "<TSPService/>"),
            1,
        );
        let err = read_trusted_list(extra.as_bytes(), &pointer("DE", &signer)).unwrap_err();
        assert_eq!(err, "Its signature doesn't check out.");
        // another country's list,
        let err = read_trusted_list(&signed, &pointer("FR", &signer)).unwrap_err();
        assert!(err.contains("DE's list"), "{err}");
        // and a document type are all refused.
        let doctype = format!("<!DOCTYPE x [<!ENTITY a \"b\">]>{text}");
        assert!(read_trusted_list(doctype.as_bytes(), &pointer("DE", &signer)).is_err());
    }

    #[test]
    fn the_signature_must_cover_the_whole_list() {
        let signer = cert("DE List Signer", false, None);
        let ca = cert("Test QCA", true, None);
        let e = [Entry {
            kind: QC,
            cert: &ca.1,
            standing: vec![("granted", 1_500_000_000)],
            uses: None,
        }];
        let p = pointer("DE", &signer);
        // Only part of it.
        let part = list_xml("DE", &e, &reference("#tsl", &[ENVELOPED]));
        let err = read_trusted_list(&sign(&part, &signer), &p).unwrap_err();
        assert!(err.contains("whole list"), "{err}");
        // The whole, but filtered.
        let filtered = list_xml(
            "DE",
            &e,
            &reference(
                "",
                &[ENVELOPED, "http://www.w3.org/2002/06/xmldsig-filter2"],
            ),
        );
        let err = read_trusted_list(filtered.as_bytes(), &p).unwrap_err();
        assert!(err.contains("whole list"), "{err}");
        // Signed twice: a second signature hidden in the list.
        let good = String::from_utf8(sign(&list_xml("DE", &e, &whole()), &signer)).unwrap();
        let start = good.find("<ds:Signature").unwrap();
        let twice = good.replacen(
            "</SchemeInformation>",
            &format!(
                "{}</SchemeInformation>",
                &good[start..good.len() - "</TrustServiceStatusList>".len()]
            ),
            1,
        );
        let err = read_trusted_list(twice.as_bytes(), &p).unwrap_err();
        assert!(err.contains("signed once"), "{err}");
    }

    fn trust_of(entries: &[Entry]) -> EuTrust {
        let signer = cert("List Signer", false, None);
        let xml = sign(&list_xml("AT", entries, &whole()), &signer);
        EuTrust::new(vec![
            read_trusted_list(&xml, &pointer("AT", &signer)).unwrap(),
        ])
    }

    #[test]
    fn a_qualified_signer_is_vouched_for_while_the_service_stands() {
        let n = now();
        let year = 365 * 24 * 3600;
        let ca = cert("Qualified CA", true, None);
        let e = [Entry {
            kind: QC,
            cert: &ca.1,
            standing: vec![("granted", n - 3600), ("withdrawn", n + year)],
            uses: Some("ForeSignatures"),
        }];
        let eu = trust_of(&e);
        let alice = person("Alice", &ca, true);
        let chain = [alice.1.clone(), ca.1.clone()];
        let vouch = eu.signer(&chain, n).unwrap();
        assert_eq!(
            vouch,
            Vouch {
                provider: "Test Provider".into(),
                territory: "AT".into()
            }
        );
        // Before it was granted, and after it was withdrawn: no.
        assert_eq!(eu.signer(&chain, n - 7200), None);
        assert_eq!(eu.signer(&chain, n + 2 * year), None);
        // Without its issuer in the signature: the service's certificate
        // issued it.
        assert!(eu.signer(&chain[..1], n).is_some());
        // A certificate that doesn't say it is qualified: no.
        let bob = person("Bob", &ca, false);
        assert_eq!(eu.signer(&[bob.1, ca.1.clone()], n), None);
        // Nor a qualified one from anyone else.
        let other = cert("Other CA", true, None);
        let carol = person("Carol", &other, true);
        assert_eq!(eu.signer(&[carol.1, other.1], n), None);
    }

    #[test]
    fn the_listed_certificate_s_dates_count_not_the_document_s_copy() {
        let n = now();
        let year = 365 * 24 * 3600;
        let ca = cert("Qualified CA", true, None);
        let e = [Entry {
            kind: QC,
            cert: &ca.1,
            standing: vec![("granted", n - 10 * year)],
            uses: Some("ForeSignatures"),
        }];
        let eu = trust_of(&e);
        let alice = person("Alice", &ca, true);
        // The service's certificate, as listed, starts a day ago; a copy
        // with the same name and key but dates reaching back years (its
        // own signature no longer holds) comes with the signature.
        let mut copy = ca.1.clone();
        copy.tbs_certificate.validity.not_before = x509_cert::time::Time::try_from(
            std::time::SystemTime::now() - std::time::Duration::from_secs(20 * year as u64),
        )
        .unwrap();
        let then = n - 5 * year;
        assert_eq!(eu.signer(&[alice.1.clone(), copy], then), None);
        assert_eq!(eu.signer(&[alice.1.clone(), ca.1.clone()], then), None);
        assert!(eu.signer(&[alice.1, ca.1], n).is_some());
    }

    #[test]
    fn services_for_websites_or_timestamps_vouch_for_no_signer() {
        let n = now();
        let ca = cert("Web CA", true, None);
        let alice = person("Alice", &ca, true);
        let web = [Entry {
            kind: QC,
            cert: &ca.1,
            standing: vec![("granted", n - 3600)],
            uses: Some("ForWebSiteAuthentication"),
        }];
        assert_eq!(
            trust_of(&web).signer(&[alice.1.clone(), ca.1.clone()], n),
            None
        );
        let tsa = [Entry {
            kind: QUALIFIED_TIMESTAMPS,
            cert: &ca.1,
            standing: vec![("granted", n - 3600)],
            uses: None,
        }];
        assert_eq!(trust_of(&tsa).signer(&[alice.1, ca.1], n), None);
    }

    #[test]
    fn qualified_timestamp_services_are_recognised() {
        let n = now();
        let root = cert("TSA Root", true, None);
        let tsa = crate::pdf::trust::tests::service_cert("Qualified TSA", &root, 5, true);
        let e = [Entry {
            kind: QUALIFIED_TIMESTAMPS,
            cert: &tsa.1,
            standing: vec![("granted", n - 3600)],
            uses: None,
        }];
        let eu = trust_of(&e);
        let chain = [tsa.1.clone(), root.1.clone()];
        assert_eq!(eu.timestamp(&chain, n).unwrap().territory, "AT");
        assert_eq!(eu.timestamp(&chain, n - 7200), None);
        // A certificate service isn't a timestamp service.
        let qc = [Entry {
            kind: QC,
            cert: &tsa.1,
            standing: vec![("granted", n - 3600)],
            uses: None,
        }];
        assert_eq!(trust_of(&qc).timestamp(&chain, n), None);
    }

    #[test]
    fn the_list_of_lists_points_to_each_country() {
        let commission = cert("European Commission", false, None);
        let de = cert("DE Signer", false, None);
        let ptr = |t: &str, c: &Certificate| {
            format!(
                "<OtherTSLPointer><ServiceDigitalIdentities><ServiceDigitalIdentity><DigitalId>\
                 <X509Certificate>{}</X509Certificate></DigitalId></ServiceDigitalIdentity>\
                 </ServiceDigitalIdentities><TSLLocation>https://{t}.example/tl.xml</TSLLocation>\
                 <AdditionalInformation><OtherInformation><SchemeTerritory>{t}</SchemeTerritory>\
                 </OtherInformation><OtherInformation><ns3:MimeType xmlns:ns3=\"http://uri.etsi.org/02231/v2/additionaltypes#\">{TSL_MIME}</ns3:MimeType>\
                 </OtherInformation></AdditionalInformation></OtherTSLPointer>",
                b64(c)
            )
        };
        let xml = format!(
            "<TrustServiceStatusList xmlns=\"{TSL}\"><SchemeInformation>\
             <TSLSequenceNumber>400</TSLSequenceNumber><TSLType>{LOTL_TYPE}</TSLType>\
             <PointersToOtherTSL>{}{}</PointersToOtherTSL>\
             <SchemeInformationURI><URI xml:lang=\"en\">https://eur-lex.europa.eu/eli/C/2026/1944/oj</URI>\
             <URI xml:lang=\"en\">https://ec.europa.eu/tools/lotl/eu-lotl-pivot-378.xml</URI>\
             <URI xml:lang=\"en\">https://ec.europa.eu/tools/lotl/eu-lotl-pivot-341.xml</URI>\
             <URI xml:lang=\"en\">https://evil.example/tools/lotl/eu-lotl-pivot-999.xml</URI></SchemeInformationURI>\
             <NextUpdate><dateTime>2027-06-01T00:00:00Z</dateTime></NextUpdate>\
             </SchemeInformation>{}</TrustServiceStatusList>",
            ptr("EU", &commission.1),
            ptr("DE", &de.1),
            template(&whole())
        );
        let signed = sign(&xml, &commission);
        let lotl = read_list_of_lists(&signed, &[commission.1.to_der().unwrap()]).unwrap();
        assert_eq!(lotl.sequence, 400);
        assert_eq!(lotl.signers, vec![commission.1.to_der().unwrap()]);
        assert_eq!(
            lotl.lists,
            vec![pointer("DE", &de)]
                .into_iter()
                .map(|p| Pointer {
                    url: "https://DE.example/tl.xml".into(),
                    ..p
                })
                .collect::<Vec<_>>()
        );
        assert_eq!(lotl.next_update, time("2027-06-01T00:00:00Z"));
        // Only the Commission's pivots, oldest first.
        assert_eq!(
            pivots(&signed),
            [
                "https://ec.europa.eu/tools/lotl/eu-lotl-pivot-341.xml",
                "https://ec.europa.eu/tools/lotl/eu-lotl-pivot-378.xml"
            ]
        );
        // Not signed by a certificate mdedit starts from.
        assert!(read_list_of_lists(&signed, &lotl_signers()).is_err());
        // A country's list isn't a list of lists.
        let ca = cert("CA", true, None);
        let e = [Entry {
            kind: QC,
            cert: &ca.1,
            standing: vec![("granted", 1)],
            uses: None,
        }];
        let country = sign(&list_xml("DE", &e, &whole()), &commission);
        assert!(read_list_of_lists(&country, &[commission.1.to_der().unwrap()]).is_err());
    }

    /// The real lists, from a folder of them (`MDEDIT_EU_DIR`: the list of
    /// lists as `lotl.xml`, and the countries' lists as any other `.xml`).
    #[test]
    #[ignore]
    fn the_real_lists() {
        let dir = std::path::PathBuf::from(std::env::var("MDEDIT_EU_DIR").unwrap());
        let lotl = read_list_of_lists(
            &std::fs::read(dir.join("lotl.xml")).unwrap(),
            &lotl_signers(),
        )
        .unwrap();
        println!(
            "list of lists {} with {} countries",
            lotl.sequence,
            lotl.lists.len()
        );
        let mut read = Vec::new();
        for entry in std::fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().is_none_or(|e| e != "xml") || path.ends_with("lotl.xml") {
                continue;
            }
            let xml = std::fs::read(&path).unwrap();
            let Ok(text) = std::str::from_utf8(&xml) else {
                continue;
            };
            let Some(t) = text.find("SchemeTerritory>").map(|i| &text[i + 16..i + 18]) else {
                println!("{}: no territory", path.display());
                continue;
            };
            let Some(ptr) = lotl.lists.iter().find(|p| p.territory == t) else {
                println!("{}: {t} isn't in the list of lists", path.display());
                continue;
            };
            match read_trusted_list(&xml, ptr) {
                Ok(l) => {
                    let ts = l.services.iter().filter(|s| s.qualified_timestamps).count();
                    println!(
                        "{t}: seq {} · {} certificate services, {ts} timestamp services",
                        l.sequence,
                        l.services.len() - ts
                    );
                    read.push(l);
                }
                Err(e) => println!("{t} ({}): {e}", path.display()),
            }
        }
        let eu = EuTrust::new(read);
        assert!(!eu.lists().is_empty());
        // Every other country's pointer refuses this one.
        let first = lotl
            .lists
            .iter()
            .find(|p| p.territory == eu.lists()[0].territory)
            .unwrap();
        let wrong = Pointer {
            signers: lotl
                .lists
                .iter()
                .find(|p| p.territory != first.territory)
                .unwrap()
                .signers
                .clone(),
            ..first.clone()
        };
        let path = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .find(|p| {
                std::fs::read_to_string(p).is_ok_and(|t| {
                    !p.ends_with("lotl.xml")
                        && t.contains(&format!("SchemeTerritory>{}<", first.territory))
                })
            })
            .unwrap();
        assert!(read_trusted_list(&std::fs::read(path).unwrap(), &wrong).is_err());
    }

    #[test]
    fn a_qualified_signature_shows_as_verified_with_the_eu_lists() {
        use crate::pdf::{DigitalId, Document, Look, SignSpec, SignTime, Status, Trust, sign_with};
        use std::sync::Arc;
        let n = now();
        let ca = cert("Qualified CA", true, None);
        let alice = person("Alice Qualified", &ca, true);
        let id = DigitalId::from_keyed(alice.1.clone(), vec![ca.1.clone()], &alice.0);
        let pdf = Arc::new(crate::pdf::write::one_page(300., 200., "<< >>", b""));
        let spec = SignSpec {
            page: 0,
            rect: [20., 20., 200., 60.],
            look: Look::Name,
            reason: None,
            location: None,
            lock: false,
        };
        let signed = Arc::new(sign_with(&pdf, &id, &spec, &SignTime::now(), None).unwrap());
        let sigs = Document::open(signed.clone(), "")
            .unwrap()
            .signatures(&signed);
        let sig = &sigs[0];
        let e = [Entry {
            kind: QC,
            cert: &ca.1,
            standing: vec![("granted", n - 3600)],
            uses: None,
        }];
        let eu = Arc::new(trust_of(&e));

        let without = Trust::default();
        assert!(matches!(
            sig.status(&without),
            Status::Good { trusted: false, .. }
        ));
        assert_eq!(sig.eu_vouch(&without), None);
        let with = Trust::default().with_eu(Some(eu));
        assert!(
            matches!(sig.status(&with), Status::Good { trusted: true, .. }),
            "{:?}",
            sig.status(&with)
        );
        assert_eq!(sig.eu_vouch(&with).unwrap().territory, "AT");
    }
}
