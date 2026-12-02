//! The person's Digital IDs, kept in mdedit's config folder.
//!
//! Each is two files named by its certificate's fingerprint: the `.p12`
//! itself, still locked with its password (which is never stored), and the
//! certificate alone as `.cer`, so the list can be shown without unlocking
//! anything. An imported file is copied, so it keeps working if the
//! original moves.

use std::path::{Path, PathBuf};

use crate::pdf::{DigitalId, IdError, KeyKind, Signer};

/// Shortest password a new Digital ID may have.
pub const MIN_PASSWORD: usize = 8;

/// One Digital ID on file.
#[derive(Clone, Debug, PartialEq)]
pub struct StoredId {
    pub signer: Signer,
    /// The certificate alone, for giving to others.
    pub certificate: Vec<u8>,
}

impl StoredId {
    pub fn fingerprint(&self) -> &str {
        &self.signer.fingerprint
    }
}

pub struct IdStore {
    dir: PathBuf,
}

impl IdStore {
    /// `ids` in mdedit's config folder.
    pub fn default_location() -> Option<IdStore> {
        dirs::config_dir().map(|d| IdStore::at(d.join("mdedit").join("ids")))
    }

    pub fn at(dir: impl Into<PathBuf>) -> IdStore {
        IdStore { dir: dir.into() }
    }

    fn p12(&self, fingerprint: &str) -> PathBuf {
        self.dir.join(format!("{fingerprint}.p12"))
    }

    fn cer(&self, fingerprint: &str) -> PathBuf {
        self.dir.join(format!("{fingerprint}.cer"))
    }

    /// Every ID on file, by name.
    pub fn list(&self) -> Vec<StoredId> {
        let Ok(entries) = std::fs::read_dir(&self.dir) else {
            return Vec::new();
        };
        let mut out: Vec<StoredId> = entries
            .filter_map(Result::ok)
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|e| e == "cer"))
            .filter(|p| p.with_extension("p12").exists())
            .filter_map(|p| std::fs::read(&p).ok())
            .filter_map(|der| {
                let signer = crate::pdf::describe_certificate(&der)?;
                Some(StoredId {
                    signer,
                    certificate: der,
                })
            })
            .collect();
        out.sort_by(|a, b| {
            a.signer
                .name
                .to_lowercase()
                .cmp(&b.signer.name.to_lowercase())
                .then_with(|| a.signer.valid_to.cmp(&b.signer.valid_to))
        });
        out
    }

    /// Copy in a `.p12`/`.pfx` file, once its password proves it opens.
    pub fn import(&self, file: &[u8], password: &str) -> Result<StoredId, IdError> {
        let id = DigitalId::from_p12(file, password)?;
        self.keep(&id, file)
    }

    /// Make a personal Digital ID and keep it, locked with `password`.
    pub fn create(
        &self,
        name: &str,
        email: Option<&str>,
        password: &str,
        kind: KeyKind,
    ) -> Result<StoredId, IdError> {
        if password.chars().count() < MIN_PASSWORD {
            return Err(IdError::Failed(format!(
                "Choose a password of at least {MIN_PASSWORD} characters."
            )));
        }
        let id = DigitalId::create(name, email, kind)?;
        let file = id.to_p12(password)?;
        self.keep(&id, &file)
    }

    fn keep(&self, id: &DigitalId, file: &[u8]) -> Result<StoredId, IdError> {
        let failed =
            |e: std::io::Error| IdError::Failed(format!("The Digital ID couldn't be saved: {e}"));
        create_private_dir(&self.dir).map_err(failed)?;
        let fp = &id.signer.fingerprint;
        let certificate = id.certificate_der();
        write_private(&self.p12(fp), file).map_err(failed)?;
        write_private(&self.cer(fp), &certificate).map_err(failed)?;
        Ok(StoredId {
            signer: id.signer.clone(),
            certificate,
        })
    }

    /// Unlock one to sign with.
    pub fn unlock(&self, fingerprint: &str, password: &str) -> Result<DigitalId, IdError> {
        let file = std::fs::read(self.p12(fingerprint)).map_err(|_| {
            IdError::Failed("This Digital ID's file is missing from mdedit's settings.".into())
        })?;
        DigitalId::from_p12(&file, password)
    }

    /// Forget one: both its files go.
    pub fn remove(&self, fingerprint: &str) -> std::io::Result<()> {
        // Only names this store made: hex, nothing that leaves the folder.
        if fingerprint.is_empty() || !fingerprint.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Ok(());
        }
        for p in [self.p12(fingerprint), self.cer(fingerprint)] {
            match std::fs::remove_file(p) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e),
                _ => {}
            }
        }
        Ok(())
    }
}

/// A certificate the person trusts.
#[derive(Clone, Debug, PartialEq)]
pub struct TrustedCert {
    pub signer: Signer,
    pub certificate: Vec<u8>,
    /// It is an issuer: it vouches for the Digital IDs it issued.
    pub issuer: bool,
}

impl TrustedCert {
    pub fn fingerprint(&self) -> &str {
        &self.signer.fingerprint
    }
}

/// The certificates the person trusts, kept in mdedit's config folder as
/// `<fingerprint>.cer`.
pub struct TrustStore {
    dir: PathBuf,
}

impl TrustStore {
    /// `trusted` in mdedit's config folder.
    pub fn default_location() -> Option<TrustStore> {
        dirs::config_dir().map(|d| TrustStore::at(d.join("mdedit").join("trusted")))
    }

    pub fn at(dir: impl Into<PathBuf>) -> TrustStore {
        TrustStore { dir: dir.into() }
    }

    fn file(&self, fingerprint: &str) -> PathBuf {
        self.dir.join(format!("{fingerprint}.cer"))
    }

    /// Every trusted certificate, by name.
    pub fn list(&self) -> Vec<TrustedCert> {
        let Ok(entries) = std::fs::read_dir(&self.dir) else {
            return Vec::new();
        };
        let mut out: Vec<TrustedCert> = entries
            .filter_map(Result::ok)
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|e| e == "cer"))
            .filter_map(|p| std::fs::read(&p).ok())
            .filter_map(describe)
            .collect();
        out.sort_by(|a, b| {
            a.signer
                .name
                .to_lowercase()
                .cmp(&b.signer.name.to_lowercase())
        });
        out
    }

    /// Trust a certificate: a file's contents (DER or PEM).
    pub fn add(&self, data: &[u8]) -> Result<TrustedCert, String> {
        let der = crate::pdf::read_certificate(data)
            .ok_or("That file doesn't hold a certificate mdedit can read.")?;
        let cert = describe(der).ok_or("That file doesn't hold a certificate mdedit can read.")?;
        create_private_dir(&self.dir)
            .and_then(|_| write_private(&self.file(cert.fingerprint()), &cert.certificate))
            .map_err(|e| format!("The certificate couldn't be saved: {e}"))?;
        Ok(cert)
    }

    /// Stop trusting one.
    pub fn remove(&self, fingerprint: &str) -> std::io::Result<()> {
        if fingerprint.is_empty() || !fingerprint.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Ok(());
        }
        match std::fs::remove_file(self.file(fingerprint)) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        }
    }
}

fn describe(der: Vec<u8>) -> Option<TrustedCert> {
    Some(TrustedCert {
        signer: crate::pdf::describe_certificate(&der)?,
        issuer: crate::pdf::certificate_is_issuer(&der),
        certificate: der,
    })
}

#[cfg(unix)]
fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)?;
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
}

#[cfg(not(unix))]
fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)
}

/// Written so only the person can read it, and whole or not at all.
fn write_private(path: &Path, data: &[u8]) -> std::io::Result<()> {
    use std::io::Write as _;
    let tmp = path.with_extension("part");
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.mode(0o600);
    }
    let mut f = opts.open(&tmp)?;
    f.write_all(data)?;
    f.sync_all()?;
    std::fs::rename(tmp, path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store(name: &str) -> IdStore {
        let dir = std::env::temp_dir().join(format!("mdedit-ids-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        IdStore::at(dir)
    }

    #[test]
    fn a_personal_id_is_kept_listed_unlocked_and_removed() {
        let ids = store("personal");
        assert!(ids.list().is_empty());
        assert!(matches!(
            ids.create("Sam", None, "short", KeyKind::P256),
            Err(IdError::Failed(_))
        ));
        let made = ids
            .create(
                "Sam Signer",
                Some("sam@example.org"),
                "long enough",
                KeyKind::P256,
            )
            .unwrap();
        let listed = ids.list();
        assert_eq!(listed, std::slice::from_ref(&made));
        assert_eq!(listed[0].signer.email.as_deref(), Some("sam@example.org"));
        assert!(matches!(
            ids.unlock(made.fingerprint(), "nope"),
            Err(IdError::WrongPassword)
        ));
        let id = ids.unlock(made.fingerprint(), "long enough").unwrap();
        assert_eq!(id.signer, made.signer);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = |p: PathBuf| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(ids.p12(made.fingerprint())), 0o600);
            assert_eq!(mode(ids.dir.clone()), 0o700);
        }
        ids.remove(made.fingerprint()).unwrap();
        assert!(ids.list().is_empty());
        // Names that aren't ours are left alone.
        ids.remove("../settings").unwrap();
    }

    #[test]
    fn certificates_are_trusted_from_der_or_pem_and_forgotten() {
        let dir = std::env::temp_dir().join(format!("mdedit-trusted-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let store = TrustStore::at(&dir);
        assert!(store.list().is_empty());
        assert!(store.add(b"not a certificate").is_err());
        let id = DigitalId::create("Terry Trusted", None, KeyKind::P256).unwrap();
        let der = id.certificate_der();
        let b64 = {
            // PEM by hand: base64 in lines of 64.
            const T: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
            let mut out = String::new();
            for c in der.chunks(3) {
                let n = c
                    .iter()
                    .enumerate()
                    .fold(0u32, |n, (i, b)| n | (*b as u32) << (16 - 8 * i));
                for i in 0..4 {
                    out.push(if i <= c.len() {
                        T[(n >> (18 - 6 * i) & 63) as usize] as char
                    } else {
                        '='
                    });
                }
            }
            out.as_bytes()
                .chunks(64)
                .map(|l| String::from_utf8_lossy(l).into_owned())
                .collect::<Vec<_>>()
                .join("\n")
        };
        let pem = format!("-----BEGIN CERTIFICATE-----\n{b64}\n-----END CERTIFICATE-----\n");
        let kept = store.add(pem.as_bytes()).unwrap();
        assert_eq!(kept.certificate, der);
        assert!(!kept.issuer, "a person, not an issuer");
        assert_eq!(store.add(&der).unwrap(), kept, "the same again");
        assert_eq!(store.list(), std::slice::from_ref(&kept));
        store.remove(kept.fingerprint()).unwrap();
        assert!(store.list().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_imported_file_is_copied_once_its_password_opens_it() {
        let ids = store("import");
        let id = DigitalId::create("Imp Orted", None, KeyKind::P256).unwrap();
        let file = id.to_p12("pfx password").unwrap();
        assert!(matches!(
            ids.import(&file, "wrong"),
            Err(IdError::WrongPassword)
        ));
        assert!(ids.list().is_empty(), "nothing kept on a wrong password");
        let kept = ids.import(&file, "pfx password").unwrap();
        assert_eq!(std::fs::read(ids.p12(kept.fingerprint())).unwrap(), file);
        assert!(ids.unlock(kept.fingerprint(), "pfx password").is_ok());
    }
}
