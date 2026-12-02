//! App-wide state: the settings, shared by every view and saved on change.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use gpui_kit::*;
use mdedit_core::digital_ids::IdStore;
use mdedit_core::pdf::DigitalId;
use mdedit_core::prefs::Prefs;

pub struct AppState {
    pub prefs: Prefs,
    /// Off in tests, so they never write the real settings file.
    persist: bool,
    /// Where Digital IDs are kept (a scratch folder in tests).
    ids_dir: Option<PathBuf>,
    /// Digital IDs unlocked to sign with until mdedit quits, by
    /// fingerprint. Only in memory.
    pub unlocked: HashMap<String, Arc<DigitalId>>,
}

impl Global for AppState {}

impl AppState {
    pub fn init(cx: &mut App) {
        cx.set_global(AppState {
            prefs: Prefs::load(),
            persist: true,
            ids_dir: dirs::config_dir().map(|d| d.join("mdedit").join("ids")),
            unlocked: HashMap::new(),
        });
    }

    /// Settings that live only in memory.
    #[cfg(test)]
    pub fn init_ephemeral(cx: &mut App) {
        cx.set_global(AppState {
            prefs: Prefs::default(),
            persist: false,
            ids_dir: None,
            unlocked: HashMap::new(),
        });
    }

    /// Keep Digital IDs in `dir` (tests).
    #[cfg(test)]
    pub fn set_ids_dir(cx: &mut App, dir: PathBuf) {
        cx.global_mut::<AppState>().ids_dir = Some(dir);
    }

    /// The Digital IDs on file, if there's anywhere to keep them.
    pub fn ids(cx: &App) -> Option<IdStore> {
        cx.try_global::<AppState>()?
            .ids_dir
            .clone()
            .map(IdStore::at)
    }

    /// Is the Digital ID with this fingerprint trusted: one of the
    /// person's own, or one they chose to trust?
    pub fn is_trusted(cx: &App, fingerprint: &str) -> bool {
        let Some(state) = cx.try_global::<AppState>() else {
            return false;
        };
        state.prefs.trusted_ids.iter().any(|f| f == fingerprint)
            || state.unlocked.contains_key(fingerprint)
            || state
                .ids_dir
                .as_ref()
                .is_some_and(|d| d.join(format!("{fingerprint}.cer")).exists())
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
        if state.persist {
            state.prefs.save();
        }
    }
}
