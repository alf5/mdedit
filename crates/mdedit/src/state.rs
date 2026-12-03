//! App-wide state: the settings, shared by every view and saved on change.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use gpui_kit::*;
use mdedit_core::digital_ids::{IdStore, TrustStore};
use mdedit_core::pdf::{DigitalId, Trust};
use mdedit_core::prefs::Prefs;

pub struct AppState {
    pub prefs: Prefs,
    /// Off in tests, so they never write the real settings file.
    persist: bool,
    /// Where Digital IDs are kept (a scratch folder in tests).
    ids_dir: Option<PathBuf>,
    /// Where trusted certificates are kept.
    trusted_dir: Option<PathBuf>,
    /// Digital IDs unlocked to sign with until mdedit quits, by
    /// fingerprint. Only in memory.
    pub unlocked: HashMap<String, Arc<DigitalId>>,
    /// Who is trusted, made when first asked and again after a change.
    trust: std::cell::RefCell<Option<Arc<Trust>>>,
    /// Where the EU trusted lists are kept.
    eu_dir: Option<PathBuf>,
    /// The EU trusted lists, once read.
    pub eu: crate::eu_lists::EuStatus,
}

impl Global for AppState {}

impl AppState {
    pub fn init(cx: &mut App) {
        cx.set_global(AppState {
            prefs: Prefs::load(),
            persist: true,
            ids_dir: dirs::config_dir().map(|d| d.join("mdedit").join("ids")),
            trusted_dir: dirs::config_dir().map(|d| d.join("mdedit").join("trusted")),
            unlocked: HashMap::new(),
            trust: Default::default(),
            eu_dir: dirs::cache_dir().map(|d| d.join("mdedit").join("eu-lists")),
            eu: Default::default(),
        });
    }

    /// Settings that live only in memory.
    #[cfg(test)]
    pub fn init_ephemeral(cx: &mut App) {
        cx.set_global(AppState {
            prefs: Prefs::default(),
            persist: false,
            ids_dir: None,
            trusted_dir: None,
            unlocked: HashMap::new(),
            trust: Default::default(),
            eu_dir: None,
            eu: Default::default(),
        });
    }

    /// Keep Digital IDs in `dir` (tests).
    #[cfg(test)]
    pub fn set_ids_dir(cx: &mut App, dir: PathBuf) {
        let state = cx.global_mut::<AppState>();
        state.trusted_dir = Some(dir.join("trusted"));
        state.ids_dir = Some(dir);
        state.trust.take();
    }

    /// Where the EU trusted lists are kept, if anywhere.
    pub fn eu_dir(&self) -> Option<PathBuf> {
        self.eu_dir.clone()
    }

    /// The Digital IDs on file, if there's anywhere to keep them.
    pub fn ids(cx: &App) -> Option<IdStore> {
        cx.try_global::<AppState>()?
            .ids_dir
            .clone()
            .map(IdStore::at)
    }

    /// The certificates the person trusts, if there's anywhere to keep
    /// them.
    pub fn trusted(cx: &App) -> Option<TrustStore> {
        cx.try_global::<AppState>()?
            .trusted_dir
            .clone()
            .map(TrustStore::at)
    }

    /// Who is trusted: the person's own Digital IDs, and the certificates
    /// they chose to trust (people, or issuers that vouch for theirs).
    pub fn trust(cx: &App) -> Arc<Trust> {
        let Some(state) = cx.try_global::<AppState>() else {
            return Arc::new(Trust::default());
        };
        if let Some(t) = &*state.trust.borrow() {
            return t.clone();
        }
        // Signers: the person's own IDs and those trusted from signatures.
        // Issuers only as the person added them in Settings.
        let mut signers = state.prefs.trusted_ids.clone();
        let mut issuers: Vec<Vec<u8>> = Vec::new();
        if let Some(ids) = Self::ids(cx) {
            signers.extend(ids.list().into_iter().map(|i| i.signer.fingerprint));
        }
        if let Some(store) = Self::trusted(cx) {
            for c in store.list() {
                if c.issuer {
                    issuers.push(c.certificate);
                } else {
                    signers.push(c.signer.fingerprint);
                }
            }
        }
        signers.extend(
            state
                .unlocked
                .values()
                .map(|id| id.signer.fingerprint.clone()),
        );
        let eu = state
            .prefs
            .eu_lists
            .then(|| state.eu.lists.clone())
            .flatten();
        let trust = Arc::new(Trust::new(signers, issuers).with_eu(eu));
        *state.trust.borrow_mut() = Some(trust.clone());
        trust
    }

    /// The trusted certificates or Digital IDs changed.
    pub fn trust_changed(cx: &mut App) {
        cx.global_mut::<AppState>().trust.take();
    }

    /// Is the certificate with this fingerprint trusted itself?
    #[cfg(test)]
    pub fn is_trusted(cx: &App, fingerprint: &str) -> bool {
        Self::trust(cx).trusts(fingerprint)
    }

    pub fn prefs(cx: &App) -> &Prefs {
        &cx.global::<AppState>().prefs
    }

    /// The settings, where there may be none yet (some tests).
    pub fn try_prefs(cx: &App) -> Option<&Prefs> {
        cx.try_global::<AppState>().map(|s| &s.prefs)
    }

    /// Change the settings and write them out. Saving is cheap and rare
    /// (a theme pick, an open), so it happens on every change rather than
    /// on exit, which a crash would skip.
    pub fn update_prefs(cx: &mut App, f: impl FnOnce(&mut Prefs)) {
        let state = cx.global_mut::<AppState>();
        f(&mut state.prefs);
        // Cheap, and the old list of trusted fingerprints lives here.
        state.trust.take();
        if state.persist {
            state.prefs.save();
        }
    }
}
