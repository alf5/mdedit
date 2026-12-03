//! Long-term validation: storing in a signed document what is needed to
//! check its signatures for years to come, after Digital IDs expire and
//! issuers stop answering (PAdES's "LT" and "LTA" levels).
//!
//! What goes in, each as an appended update so no signature breaks:
//!
//! 1. The issuers' answers that the signers' Digital IDs, and the timestamp
//!    services' certificates, weren't revoked, with the certificates needed
//!    to check those answers: the document's security store (`/DSS`).
//! 2. A document timestamp over all of it, when there is a timestamp
//!    service to ask: it shows the signatures and the answers existed then.
//! 3. The answers for that document timestamp's own service.
//!
//! Adding these is no change to a signed document, whatever its signers
//! allowed: PAdES exempts them, and the checking here does too.

use std::collections::HashSet;
use std::sync::Arc;

use hayro::hayro_syntax::object::{Array, Dict, MaybeRef, ObjectIdentifier};
use x509_cert::Certificate;

use super::Document;
use super::revocation::{self, Evidence, Fetch, Revocation};
use super::sign::{SignError, Stamp, rewrite, timestamp_document, wrap};
use super::signature::{Check, Signature, SignatureKind};
use super::write::{self, Obj};

/// What adding long-term validation made.
#[derive(Clone, Debug)]
pub struct LongTerm {
    /// The document with it added (as it was, if there was nothing to add).
    pub bytes: Vec<u8>,
    /// What couldn't be had, in words for people.
    pub problems: Vec<String>,
    /// Answers or certificates were stored.
    pub stored: bool,
    /// A document timestamp was added.
    pub stamped: bool,
}

/// A chain of certificates to ask about, the one in question first, and
/// what it is, for messages.
struct Chain {
    what: String,
    certs: Vec<Certificate>,
}

impl Signature {
    /// The certificate chains checking it later needs answers about: its
    /// Digital ID's (unless the signer made it), and its timestamp
    /// service's.
    fn chains(&self) -> Vec<Chain> {
        let mut out = Vec::new();
        if self.check != Check::Valid {
            return out;
        }
        let made_by_signer = self.signer.as_ref().is_none_or(|s| s.self_made);
        if self.kind == SignatureKind::Person && !made_by_signer {
            out.push(Chain {
                what: format!("{}'s Digital ID", self.who()),
                certs: self.path.certificates(),
            });
        }
        if let Some(ts) = &self.timestamp
            && ts.check == Check::Valid
        {
            out.push(Chain {
                what: format!("the timestamp service {}", ts.service),
                certs: ts.path.certificates(),
            });
        }
        out.retain(|c| !c.certs.is_empty());
        out
    }
}

/// Ask online about each chain not `asked` about already, at `now`: the
/// answers and certificates got, and what couldn't be had.
fn ask(
    chains: Vec<Chain>,
    asked: &mut HashSet<Vec<u8>>,
    fetch: Fetch<'_>,
    now: i64,
) -> (Evidence, Vec<String>) {
    let mut evidence = Evidence::default();
    let mut problems = Vec::new();
    for chain in chains {
        let Some(first) = chain
            .certs
            .first()
            .and_then(|c| der::Encode::to_der(c).ok())
        else {
            continue;
        };
        if !asked.insert(first) {
            continue;
        }
        for c in &chain.certs {
            if let Ok(d) = der::Encode::to_der(c) {
                evidence.add_cert(&d);
            }
        }
        let got = revocation::check_online(&chain.certs, fetch, now);
        evidence.extend(&got.evidence);
        match &got.revocation {
            Revocation::Unknown(why) => {
                problems.push(format!("Nothing could be stored for {}: {why}", chain.what))
            }
            r @ Revocation::Revoked { .. } => {
                if let Some(p) = r.problem() {
                    problems.push(format!("{}: {p}", capitalised(&chain.what)));
                }
            }
            _ => {}
        }
    }
    (evidence, problems)
}

fn capitalised(s: &str) -> String {
    let mut c = s.chars();
    c.next()
        .map(|f| f.to_uppercase().chain(c).collect())
        .unwrap_or_default()
}

/// Add long-term validation to `original`: ask online (with `fetch`, at
/// `now`) about every signature that checks out, or only the newest
/// person's with `newest_only` (just after signing), store the answers
/// with those in `known` (got earlier), and with `stamp`, add a document
/// timestamp and its own service's answers.
pub fn add_long_term(
    original: &Arc<Vec<u8>>,
    known: &Evidence,
    fetch: Fetch<'_>,
    stamp: Option<Stamp<'_>>,
    now: i64,
    newest_only: bool,
) -> Result<LongTerm, SignError> {
    let doc = Document::open(original.clone(), "").map_err(|_| SignError::Damaged)?;
    let mut signatures = doc.signatures(original);
    signatures.retain(|s| s.check == Check::Valid);
    if newest_only {
        signatures.retain(|s| s.kind == SignatureKind::Person);
        let newest = signatures.iter().map(|s| s.signed_len).max();
        signatures.retain(|s| Some(s.signed_len) == newest);
    }
    if signatures.is_empty() {
        return Err(SignError::Failed(
            "There's no signature that checks out to keep checkable.".into(),
        ));
    }
    let chains = signatures.iter().flat_map(Signature::chains).collect();
    let mut asked = HashSet::new();
    let (mut evidence, mut problems) = ask(chains, &mut asked, fetch, now);
    evidence.extend(known);
    let mut bytes = original.clone();
    let mut stored = false;
    if let Some(b) = store_validation(&bytes, &evidence)? {
        bytes = Arc::new(b);
        stored = true;
    }
    let mut stamped = false;
    if let Some(stamp) = stamp {
        bytes = Arc::new(timestamp_document(&bytes, stamp)?);
        stamped = true;
        // The document timestamp's own service, so it too can be checked
        // later.
        let doc = Document::open(bytes.clone(), "").map_err(|_| SignError::Damaged)?;
        let newest = doc
            .signatures(&bytes)
            .into_iter()
            .filter(|s| s.kind == SignatureKind::Timestamp)
            .max_by_key(|s| s.signed_len);
        if let Some(s) = newest {
            let (more, p) = ask(s.chains(), &mut asked, fetch, now);
            problems.extend(p);
            if let Some(b) = store_validation(&bytes, &more)? {
                bytes = Arc::new(b);
                stored = true;
            }
        }
    }
    Ok(LongTerm {
        bytes: Arc::unwrap_or_clone(bytes),
        problems,
        stored,
        stamped,
    })
}

/// `original` with `evidence` added to its security store (`/DSS`), what
/// it already holds kept; `None` if it holds all of it already.
pub fn store_validation(
    original: &Arc<Vec<u8>>,
    evidence: &Evidence,
) -> Result<Option<Vec<u8>>, SignError> {
    let tail = write::read_tail(original).ok_or(SignError::Damaged)?;
    if tail.encrypted {
        return Err(SignError::Encrypted);
    }
    let doc = Document::open(original.clone(), "").map_err(|_| SignError::Damaged)?;
    let have = doc.stored_evidence();
    let have: HashSet<&[u8]> = have
        .ocsps()
        .chain(have.crls())
        .chain(have.certificates())
        .collect();
    let xref = doc.pdf.xref();
    let catalog = xref
        .get::<Dict<'_>>(xref.root_id())
        .ok_or(SignError::Damaged)?;
    let dss = catalog.get::<Dict<'_>>(b"DSS");
    let dss_ref = catalog
        .entries()
        .find(|(k, _)| k.as_ref() == b"DSS")
        .and_then(|(_, v)| match v {
            MaybeRef::Ref(r) => Some(ObjectIdentifier::from(r)),
            MaybeRef::NotRef(_) => None,
        })
        .filter(|_| dss.is_some());

    let mut next = tail.size;
    let mut objects = Vec::new();
    let mut lists = Vec::new();
    let kinds: [(&[u8], Vec<&[u8]>); 3] = [
        (b"Certs", evidence.certificates().collect()),
        (b"OCSPs", evidence.ocsps().collect()),
        (b"CRLs", evidence.crls().collect()),
    ];
    let mut added = false;
    for (key, ders) in kinds {
        // What the store lists already, as written.
        let mut items: Vec<String> = dss
            .as_ref()
            .and_then(|d| d.get::<Array<'_>>(key))
            .map(|a| wrap(a.data(), b"[", b"]"))
            .as_deref()
            .and_then(write::array_items)
            .unwrap_or_default()
            .into_iter()
            .map(|a| String::from_utf8_lossy(a).into_owned())
            .collect();
        let mut new_here = HashSet::new();
        for der in ders {
            if have.contains(der) || !new_here.insert(der) {
                continue;
            }
            objects.push(Obj {
                num: next,
                generation: 0,
                body: write::stream("", der),
            });
            items.push(format!("{next} 0 R"));
            next += 1;
            added = true;
        }
        if !items.is_empty() {
            lists.push(format!(
                "/{} [{}]",
                String::from_utf8_lossy(key),
                items.join(" ")
            ));
        }
    }
    if !added {
        return Ok(None);
    }
    let lists = lists.join(" ");
    let body = match &dss {
        Some(d) => rewrite(d.data(), &[b"Certs", b"OCSPs", b"CRLs"], &lists)?,
        None => format!("<< /Type /DSS {lists} >>").into_bytes(),
    };
    match dss_ref {
        // The store is an object of its own: a new version of it.
        Some(id) => objects.push(Obj {
            num: id.obj_number,
            generation: id.gen_number,
            body,
        }),
        // In the catalog itself, or not there yet: a new object, and the
        // catalog pointing to it.
        None => {
            let num = next;
            next += 1;
            objects.push(Obj {
                num,
                generation: 0,
                body,
            });
            let root = write::parse_ref(&tail.root).ok_or(SignError::Damaged)?;
            objects.push(Obj {
                num: root.0,
                generation: root.1,
                body: rewrite(catalog.data(), &[b"DSS"], &format!("/DSS {num} 0 R"))?,
            });
        }
    }
    Ok(Some(write::append(original, &tail, objects, next)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pdf::revocation::tests::{Net, now, ocsp, person};
    use crate::pdf::timestamp::tests::FakeService;
    use crate::pdf::{
        DigitalId, KeyKind, Look, SignSpec, SignTime, Status, Trust, Whose, sign_with, test_cert,
    };
    use der::Encode as _;
    use x509_ocsp::CertStatus;

    const YEAR: i64 = 365 * 24 * 3600;

    fn sample() -> Arc<Vec<u8>> {
        Arc::new(write::one_page(
            300.,
            200.,
            "<< /Font << /F1 << /Type /Font /Subtype /Type1 /BaseFont /Helvetica >> >> >>",
            b"BT /F1 24 Tf 40 120 Td (Agreement) Tj ET",
        ))
    }

    fn spec(lock: bool) -> SignSpec {
        SignSpec {
            page: 0,
            rect: [20., 120., 280., 180.],
            look: Look::Name,
            reason: None,
            location: None,
            lock,
        }
    }

    fn stamper(service: &FakeService) -> impl Fn(&[u8]) -> Result<Vec<u8>, String> + '_ {
        move |data: &[u8]| {
            let (req, nonce) = crate::pdf::timestamp::request(data);
            crate::pdf::timestamp::token_from_reply(&service.answer(&req), data, &nonce)
        }
    }

    fn check(bytes: &[u8]) -> Vec<Signature> {
        let bytes = Arc::new(bytes.to_vec());
        Document::open(bytes.clone(), "")
            .unwrap()
            .signatures(&bytes)
    }

    fn no_net() -> Net {
        Net {
            answers: Vec::new(),
            asked: Default::default(),
        }
    }

    #[test]
    fn answers_and_a_document_timestamp_are_stored() {
        let ca = test_cert("Issuer CA", true, None);
        let alice = person("Alice", &ca, 1, Some("http://ocsp.example"), None, None);
        let id = DigitalId::from_keyed(alice.1.clone(), vec![ca.1.clone()], &alice.0);
        let service = FakeService::new(now());
        let stamp = stamper(&service);
        let signed = Arc::new(
            sign_with(&sample(), &id, &spec(false), &SignTime::now(), Some(&stamp)).unwrap(),
        );
        let n = now();
        let answer = ocsp(
            &alice.1,
            &ca.1,
            &ca.0,
            CertStatus::Good(der::asn1::Null),
            n - 60,
            Some(n + 86400),
            None,
        );
        let net = Net {
            answers: vec![("http://ocsp.example".into(), Ok(answer.clone()))],
            asked: Default::default(),
        };
        let lt = add_long_term(
            &signed,
            &Evidence::default(),
            &|r| net.fetch(r),
            Some(&stamp),
            n,
            false,
        )
        .unwrap();
        assert!(lt.stored && lt.stamped);
        assert!(lt.bytes.starts_with(&signed), "appended, not rewritten");
        // The service's certificate says nowhere to ask about it: said once.
        assert_eq!(
            lt.problems,
            [
                "Nothing could be stored for the timestamp service Test Time Service: Its issuer \
              gives no way to ask online."
            ]
        );
        assert_eq!(*net.asked.borrow(), ["http://ocsp.example"]);

        let sigs = check(&lt.bytes);
        assert_eq!(sigs.len(), 2);
        let (alice_sig, stamp_sig) = (&sigs[0], &sigs[1]);
        assert_eq!(alice_sig.kind, SignatureKind::Person);
        assert_eq!(stamp_sig.kind, SignatureKind::Timestamp);
        assert_eq!(stamp_sig.check, Check::Valid);
        assert_eq!(stamp_sig.who(), "Test Time Service");
        // The answer was stored, and adding it all is no change.
        assert!(
            matches!(alice_sig.revocation, Revocation::Good { online: false, .. }),
            "{:?}",
            alice_sig.revocation
        );
        assert!(!alice_sig.later.any(), "{:?}", alice_sig.later);
        assert_eq!(alice_sig.stamped_later.len(), 1);
        let trust = Trust::new([], [ca.1.to_der().unwrap()]);
        assert_eq!(
            alice_sig.status(&trust),
            Status::Good {
                trusted: true,
                changed: false,
                note: None
            }
        );
        // The document timestamp checks out, from a service not trusted.
        assert!(matches!(
            stamp_sig.status(&trust),
            Status::Good { trusted: false, .. }
        ));
        let stored = Document::open(Arc::new(lt.bytes.clone()), "")
            .unwrap()
            .stored_evidence();
        assert!(stored.ocsps().any(|o| o == answer));
        assert!(stored.certificates().any(|c| c == ca.1.to_der().unwrap()));

        // Again: nothing more to store, so only a new document timestamp.
        let again = add_long_term(
            &Arc::new(lt.bytes.clone()),
            &Evidence::default(),
            &|r| net.fetch(r),
            Some(&stamp),
            n,
            false,
        )
        .unwrap();
        assert!(!again.stored && again.stamped);
        let sigs = check(&again.bytes);
        assert_eq!(sigs.len(), 3);
        assert!(sigs.iter().all(|s| s.check == Check::Valid));
        assert!(!sigs[0].later.any());
    }

    #[test]
    fn a_document_timestamp_shows_when_a_signature_existed() {
        let id = DigitalId::create("Self Made", None, KeyKind::P256).unwrap();
        let fp = id.signer.fingerprint.clone();
        let service = FakeService::new(now());
        let stamp = stamper(&service);
        // Signed without trusted time.
        let signed =
            Arc::new(sign_with(&sample(), &id, &spec(false), &SignTime::now(), None).unwrap());
        let net = no_net();
        let lt = add_long_term(
            &signed,
            &Evidence::default(),
            &|r| net.fetch(r),
            Some(&stamp),
            now(),
            false,
        )
        .unwrap();
        assert!(lt.stamped);
        assert!(
            net.asked.borrow().is_empty(),
            "a self-made ID has no issuer"
        );
        let mut sigs = check(&lt.bytes);
        let sig = &mut sigs[0];
        assert_eq!(sig.trusted_time(&Trust::new([], [])), None);
        let ten_years = now() + 10 * YEAR;
        let trust = Trust::new([fp.clone()], [service.root.1.to_der().unwrap()]);
        assert_eq!(sig.existed_by(&trust), Some(service.at));
        // Long after the ID expired, the timestamp shows it was signed
        // while it was valid.
        assert_eq!(
            sig.status_at(&trust, ten_years),
            Status::Good {
                trusted: true,
                changed: false,
                note: None
            }
        );
        // An unrecognised service's time shows nothing.
        let only_signer = Trust::new([fp], []);
        assert!(matches!(
            sig.status_at(&only_signer, ten_years),
            Status::Good {
                trusted: false,
                note: Some(_),
                ..
            }
        ));
        // Revoked after it existed: still good.
        sig.revocation = Revocation::Revoked {
            at: service.at + 60,
            shown: "then".into(),
            whose: Whose::Signer,
            reason: None,
            online: true,
        };
        assert!(matches!(
            sig.status_at(&trust, now()),
            Status::Good { trusted: true, .. }
        ));
    }

    #[test]
    fn a_locked_document_still_takes_long_term_validation() {
        let ca = test_cert("Issuer CA", true, None);
        let alice = person("Alice", &ca, 1, Some("http://ocsp.example"), None, None);
        let id = DigitalId::create("Locker", None, KeyKind::P256).unwrap();
        let service = FakeService::new(now());
        let stamp = stamper(&service);
        let signed =
            Arc::new(sign_with(&sample(), &id, &spec(true), &SignTime::now(), None).unwrap());
        // Something to store: an answer got earlier.
        let n = now();
        let mut known = Evidence::default();
        known.add_ocsp(&ocsp(
            &alice.1,
            &ca.1,
            &ca.0,
            CertStatus::Good(der::asn1::Null),
            n - 60,
            Some(n + 86400),
            None,
        ));
        let net = no_net();
        let lt = add_long_term(&signed, &known, &|r| net.fetch(r), Some(&stamp), n, false).unwrap();
        assert!(lt.stored && lt.stamped);
        let sigs = check(&lt.bytes);
        assert_eq!(sigs[0].certifies, Some(1));
        let trust = Trust::new([id.signer.fingerprint.clone()], []);
        assert_eq!(
            sigs[0].status(&trust),
            Status::Good {
                trusted: true,
                changed: false,
                note: None
            }
        );
    }

    /// `stamped` (signed, then timestamped) with the timestamp's widget
    /// written again, as `change` makes it, in an update after.
    fn rewidget(stamped: &[u8], from: usize, change: impl Fn(&str) -> String) -> Vec<u8> {
        let text = String::from_utf8_lossy(&stamped[from..]).into_owned();
        let at = text.find("/Subtype /Widget").unwrap();
        let head = &text[..at];
        let obj = head.rfind(" 0 obj").unwrap();
        let num: u32 = head[..obj]
            .rsplit(char::is_whitespace)
            .next()
            .unwrap()
            .parse()
            .unwrap();
        let body_start = obj + " 0 obj\n".len();
        let body_end = body_start + text[body_start..].find("\nendobj").unwrap();
        let body = change(&text[body_start..body_end]);
        let tail = write::read_tail(stamped).unwrap();
        write::append(
            stamped,
            &tail,
            vec![Obj {
                num,
                generation: 0,
                body: body.into_bytes(),
            }],
            tail.size,
        )
    }

    #[test]
    fn a_timestamp_widget_that_shows_or_does_something_is_a_change() {
        let id = DigitalId::create("Locker", None, KeyKind::P256).unwrap();
        let service = FakeService::new(now());
        let stamp = stamper(&service);
        let signed =
            Arc::new(sign_with(&sample(), &id, &spec(true), &SignTime::now(), None).unwrap());
        let stamped = timestamp_document(&signed, &stamp).unwrap();
        let trust = Trust::new([id.signer.fingerprint.clone()], []);
        let changes: [&dyn Fn(&str) -> String; 3] = [
            // Drawn on the page.
            &|b| b.replace("/Rect [0 0 0 0]", "/Rect [0 0 90 90]"),
            // Running something when the page opens.
            &|b| {
                b.replace(
                    " >>",
                    " /AA << /PO << /S /JavaScript /JS (app.alert(1)) >> >> >>",
                )
            },
            // Acting when clicked.
            &|b| b.replace(" >>", " /A << /S /URI /URI (http://example.org) >> >>"),
        ];
        for change in changes {
            let bytes = rewidget(&stamped, signed.len(), change);
            let sigs = check(&bytes);
            assert_eq!(sigs[1].check, Check::Valid, "the timestamp still holds");
            assert!(sigs[0].later.signatures);
            assert!(matches!(sigs[0].status(&trust), Status::Bad(_)));
        }
        // Left as it was: no change.
        let same = rewidget(&stamped, signed.len(), str::to_string);
        assert!(!check(&same)[0].later.any());
    }

    #[test]
    fn a_widget_for_a_timestamp_that_doesnt_hold_is_a_change() {
        let id = DigitalId::create("Locker", None, KeyKind::P256).unwrap();
        let service = FakeService::new(now());
        let stamp = stamper(&service);
        let signed =
            Arc::new(sign_with(&sample(), &id, &spec(true), &SignTime::now(), None).unwrap());
        let mut stamped = timestamp_document(&signed, &stamp).unwrap();
        // Damage the token's own signature, at its end: `30 82 len len`.
        let hole = signed.len()
            + String::from_utf8_lossy(&stamped[signed.len()..])
                .find("/Contents <")
                .unwrap()
            + "/Contents <".len();
        let digits = std::str::from_utf8(&stamped[hole + 4..hole + 8]).unwrap();
        let len = usize::from_str_radix(digits, 16).unwrap() + 4;
        let at = hole + (len - 4) * 2;
        stamped[at] = if stamped[at] == b'0' { b'1' } else { b'0' };
        let sigs = check(&stamped);
        assert!(matches!(sigs[1].check, Check::Broken(_)));
        assert!(sigs[0].later.signatures);
        assert!(matches!(
            sigs[0].status(&Trust::new([id.signer.fingerprint.clone()], [])),
            Status::Bad(_)
        ));
    }

    #[test]
    fn a_timestamp_services_certificate_vouches_for_no_person() {
        // Someone signs with the service's own certificate and key.
        let service = FakeService::new(now());
        let id = DigitalId::from_keyed(
            service.service.1.clone(),
            vec![service.root.1.clone()],
            &service.service.0,
        );
        let signed =
            Arc::new(sign_with(&sample(), &id, &spec(false), &SignTime::now(), None).unwrap());
        let sigs = check(&signed);
        assert_eq!(sigs[0].check, Check::Valid);
        // Trusted as a service: its certificate, or its issuer.
        for trust in [
            Trust::new([id.signer.fingerprint.clone()], []),
            Trust::new([], [service.root.1.to_der().unwrap()]),
        ] {
            assert!(!sigs[0].vouched(&trust));
            assert!(matches!(
                sigs[0].status(&trust),
                Status::Good { trusted: false, .. }
            ));
        }
    }

    #[test]
    fn the_store_keeps_what_it_had() {
        let ca = test_cert("Issuer CA", true, None);
        let id = DigitalId::create("Keeper", None, KeyKind::P256).unwrap();
        let signed =
            Arc::new(sign_with(&sample(), &id, &spec(false), &SignTime::now(), None).unwrap());
        let mut first = Evidence::default();
        first.add_cert(&ca.1.to_der().unwrap());
        let once = Arc::new(store_validation(&signed, &first).unwrap().unwrap());
        assert_eq!(store_validation(&once, &first).unwrap(), None);
        let other = test_cert("Other CA", true, None);
        let mut second = Evidence::default();
        second.add_cert(&other.1.to_der().unwrap());
        let twice = Arc::new(store_validation(&once, &second).unwrap().unwrap());
        let stored = Document::open(twice.clone(), "").unwrap().stored_evidence();
        assert_eq!(stored.certificates().count(), 2);
        let sigs = check(&twice);
        assert!(!sigs[0].later.any());
    }
}
