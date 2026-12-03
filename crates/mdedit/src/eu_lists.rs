//! The EU trusted lists, fetched and kept on this computer, only when the
//! person turns them on in Settings.
//!
//! The list of lists comes from the European Commission, then each
//! country's list from where it names. Each is checked before it is kept
//! (see `mdedit_core::pdf::read_list_of_lists`), and checked again when
//! read back, so what's on disk is never simply believed. They're fetched
//! again after a week, or when the Commission's says a new one is due; a
//! country whose list can't be fetched keeps the one it had.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use gpui_kit::*;
use mdedit_core::pdf::{
    EuTrust, LOTL_URL, ListOfLists, lotl_signers, pivots, read_list_of_lists, read_trusted_list,
};
use sha2::Digest as _;

use crate::state::AppState;

/// Lists are fetched again after this long.
const STALE: i64 = 7 * 24 * 3600;
/// A list fetched this long past its own next update is refused: it may be
/// an old one served again.
const LATE: i64 = 30 * 24 * 3600;
/// The biggest list (Germany's) is a few megabytes.
const MAX_LIST: u64 = 32 << 20;
/// Some countries' servers are slow.
const TIMEOUT: Duration = Duration::from_secs(90);
/// Countries' lists fetched at once.
const AT_ONCE: usize = 6;

/// What the settings show about the lists.
#[derive(Clone, Debug, Default)]
pub struct EuStatus {
    /// The lists, checked, once read.
    pub lists: Option<Arc<EuTrust>>,
    /// When they were last fetched (seconds since 1970).
    pub updated: Option<i64>,
    /// Countries whose lists couldn't be had, and why; or why none could.
    pub problems: Vec<String>,
    /// Reading or fetching now.
    pub busy: bool,
}

/// A country's name, from the code the lists use.
pub fn country(code: &str) -> &str {
    match code {
        "AT" => "Austria",
        "BE" => "Belgium",
        "BG" => "Bulgaria",
        "CY" => "Cyprus",
        "CZ" => "Czechia",
        "DE" => "Germany",
        "DK" => "Denmark",
        "EE" => "Estonia",
        "EL" => "Greece",
        "ES" => "Spain",
        "FI" => "Finland",
        "FR" => "France",
        "HR" => "Croatia",
        "HU" => "Hungary",
        "IE" => "Ireland",
        "IS" => "Iceland",
        "IT" => "Italy",
        "LI" => "Liechtenstein",
        "LT" => "Lithuania",
        "LU" => "Luxembourg",
        "LV" => "Latvia",
        "MT" => "Malta",
        "NL" => "the Netherlands",
        "NO" => "Norway",
        "PL" => "Poland",
        "PT" => "Portugal",
        "RO" => "Romania",
        "SE" => "Sweden",
        "SI" => "Slovenia",
        "SK" => "Slovakia",
        "UK" => "the United Kingdom",
        other => other,
    }
}

/// How long ago `secs` seconds was, in words.
fn ago(secs: i64) -> String {
    match secs / 86_400 {
        ..=0 if secs < 3600 => "just now".to_string(),
        ..=0 => "today".to_string(),
        1 => "yesterday".to_string(),
        d => format!("{d} days ago"),
    }
}

/// The line the settings show under the switch, if any.
pub fn summary(status: &EuStatus, at: i64) -> Option<String> {
    if status.busy {
        return Some("Getting the lists…".to_string());
    }
    let lists = status.lists.as_ref()?;
    let n = lists.lists().len();
    let countries = if n == 1 {
        "1 country".to_string()
    } else {
        format!("{n} countries")
    };
    Some(match status.updated {
        Some(u) => format!("Lists from {countries}, fetched {}.", ago(at - u)),
        None => format!("Lists from {countries}."),
    })
}

pub(crate) fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

/// The lists as last kept, checked again.
struct Kept {
    lotl: ListOfLists,
    trust: EuTrust,
    updated: Option<i64>,
}

/// Certificates mdedit believes for the list of lists: those it ships
/// with, and those learned since through the Commission's pivot lists.
fn known_signers(dir: &Path) -> Vec<Vec<u8>> {
    let mut out = lotl_signers();
    if let Ok(entries) = std::fs::read_dir(dir.join("signers")) {
        for e in entries.flatten() {
            if let Ok(der) = std::fs::read(e.path())
                && !out.contains(&der)
            {
                out.push(der);
            }
        }
    }
    out
}

fn learn_signers(dir: &Path, signers: &[Vec<u8>]) {
    let to = dir.join("signers");
    let _ = std::fs::create_dir_all(&to);
    for der in signers {
        let name: String = sha2::Sha256::digest(der)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        let _ = write(&to.join(format!("{name}.der")), der);
    }
}

/// Write `bytes` to `path` whole or not at all.
fn write(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let tmp = path.with_extension("part");
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(&tmp, path)
}

fn list_path(dir: &Path, territory: &str) -> PathBuf {
    // Codes are two capital letters; anything else isn't a file name.
    let code: String = territory
        .chars()
        .filter(char::is_ascii_alphabetic)
        .take(2)
        .collect();
    dir.join(format!("{code}.xml"))
}

/// Read back what was kept in `dir`, checking it all again.
fn read_kept(dir: &Path) -> Result<Kept, String> {
    let xml = std::fs::read(dir.join("lotl.xml")).map_err(|_| "Not fetched yet.".to_string())?;
    let lotl = read_list_of_lists(&xml, &known_signers(dir))
        .map_err(|e| format!("The EU list kept here doesn't check out: {e}"))?;
    let mut lists = Vec::new();
    for ptr in &lotl.lists {
        if let Ok(xml) = std::fs::read(list_path(dir, &ptr.territory))
            && let Ok(list) = read_trusted_list(&xml, ptr)
        {
            lists.push(list);
        }
    }
    let updated = std::fs::read_to_string(dir.join("updated"))
        .ok()
        .and_then(|s| s.trim().parse().ok());
    Ok(Kept {
        lotl,
        trust: EuTrust::new(lists),
        updated,
    })
}

/// Should a list just fetched replace the one kept? Not if it's older than
/// that (an old list, signed then, served again), nor long past its own
/// next update.
fn current(
    sequence: u64,
    next_update: Option<i64>,
    kept: Option<u64>,
    at: i64,
) -> Result<(), String> {
    if let Some(kept) = kept
        && sequence < kept
    {
        return Err(format!(
            "the list fetched (number {sequence}) is older than the one kept (number {kept})"
        ));
    }
    if next_update.is_some_and(|due| at - due > LATE) {
        return Err("the list fetched is long out of date".to_string());
    }
    Ok(())
}

/// Fetch a list.
fn get(url: &str) -> Result<Vec<u8>, String> {
    let host = crate::net::host(url);
    if let Some(why) = crate::net::url_problem(url) {
        return Err(why);
    }
    let agent = crate::net::Ask {
        timeout: TIMEOUT,
        public_only: true,
        redirects: 5,
    }
    .agent();
    let mut reply = agent
        .get(url)
        .call()
        .map_err(|e| crate::net::unreachable(host, &e))?;
    let status = reply.status().as_u16();
    if status != 200 {
        return Err(format!("{host} answered {status}"));
    }
    reply
        .body_mut()
        .with_config()
        .limit(MAX_LIST)
        .read_to_vec()
        .map_err(|e| format!("{host} didn't finish answering ({e})"))
}

/// Fetch the list of lists and every country's, keeping each that checks
/// out. The countries that couldn't be had, and why; an error if the list
/// of lists itself couldn't be.
fn fetch_all(
    dir: &Path,
    fetch: &(dyn Fn(&str) -> Result<Vec<u8>, String> + Sync),
) -> Result<Vec<String>, String> {
    std::fs::create_dir_all(dir).map_err(|e| format!("Couldn't keep the lists here ({e})."))?;
    let xml = fetch(LOTL_URL).map_err(|e| format!("Couldn't get the EU list: {e}."))?;
    let mut known = known_signers(dir);
    let lotl = match read_list_of_lists(&xml, &known) {
        Ok(l) => l,
        Err(_) => {
            // Signed by certificates mdedit doesn't know yet: follow the
            // pivots from those it does.
            for url in pivots(&xml) {
                if let Ok(pivot) = fetch(&url)
                    && let Ok(p) = read_list_of_lists(&pivot, &known)
                {
                    learn_signers(dir, &p.signers);
                    known.extend(p.signers);
                }
            }
            read_list_of_lists(&xml, &known)
                .map_err(|e| format!("The EU list doesn't check out: {e}"))?
        }
    };
    let kept = std::fs::read(dir.join("lotl.xml"))
        .ok()
        .and_then(|old| read_list_of_lists(&old, &known).ok());
    current(
        lotl.sequence,
        lotl.next_update,
        kept.map(|k| k.sequence),
        now(),
    )
    .map_err(|e| format!("The EU list wasn't updated: {e}."))?;
    learn_signers(dir, &lotl.signers);
    write(&dir.join("lotl.xml"), &xml).map_err(|e| format!("Couldn't keep the EU list ({e})."))?;

    let next = AtomicUsize::new(0);
    let problems = std::sync::Mutex::new(Vec::new());
    std::thread::scope(|s| {
        for _ in 0..AT_ONCE {
            s.spawn(|| {
                while let Some(ptr) = lotl.lists.get(next.fetch_add(1, Ordering::Relaxed)) {
                    let path = list_path(dir, &ptr.territory);
                    let got = fetch(&ptr.url).and_then(|xml| {
                        let list = read_trusted_list(&xml, ptr)?;
                        let kept = std::fs::read(&path)
                            .ok()
                            .and_then(|old| read_trusted_list(&old, ptr).ok());
                        current(
                            list.sequence,
                            list.next_update,
                            kept.map(|k| k.sequence),
                            now(),
                        )?;
                        write(&path, &xml).map_err(|e| format!("couldn't keep it ({e})"))
                    });
                    if let Err(why) = got {
                        let why = why.trim_end_matches('.');
                        problems
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .push(format!("{}: {why}.", country(&ptr.territory)));
                    }
                }
            });
        }
    });
    let _ = write(&dir.join("updated"), now().to_string().as_bytes());
    let mut problems = problems.into_inner().unwrap_or_else(|e| e.into_inner());
    problems.sort();
    Ok(problems)
}

/// Is what's kept due for fetching again?
fn stale(kept: &Kept, at: i64) -> bool {
    kept.updated.is_none_or(|u| at - u > STALE) || kept.lotl.next_update.is_some_and(|due| at > due)
}

/// Read the lists kept, fetching them first if `fetch` or they're stale,
/// then hand them to trust. Nothing happens while it's already going on,
/// or when they're turned off.
pub fn start(fetch: bool, cx: &mut App) {
    let Some(state) = cx.try_global::<AppState>() else {
        return;
    };
    let Some(dir) = state.eu_dir() else {
        return;
    };
    if !state.prefs.eu_lists || state.eu.busy {
        return;
    }
    cx.global_mut::<AppState>().eu.busy = true;
    cx.refresh_windows();
    let work = cx.background_spawn(async move {
        let kept = read_kept(&dir);
        let due = fetch || kept.as_ref().map_or(true, |k| stale(k, now()));
        if !due {
            return (kept, Vec::new());
        }
        if !crate::net::https_works() {
            return (
                kept,
                vec![format!("Couldn't get the lists: {}.", crate::net::NO_HTTPS)],
            );
        }
        let problems = match fetch_all(&dir, &get) {
            Ok(p) => p,
            Err(e) => vec![e],
        };
        (read_kept(&dir), problems)
    });
    cx.spawn(async move |cx| {
        let (kept, problems) = work.await;
        cx.update(|cx| {
            let state = cx.global_mut::<AppState>();
            state.eu.busy = false;
            state.eu.problems = problems;
            match kept {
                Ok(k) => {
                    state.eu.updated = k.updated;
                    state.eu.lists = Some(Arc::new(k.trust));
                }
                Err(e) if state.eu.problems.is_empty() => state.eu.problems = vec![e],
                Err(_) => {}
            }
            AppState::trust_changed(cx);
            cx.refresh_windows();
        });
    })
    .detach();
}

#[cfg(test)]
mod tests {
    use super::{EuStatus, ago, current, fetch_all, get, now, read_kept, stale, summary};
    use crate::state::AppState;
    use gpui_kit::TestAppContext;
    use mdedit_core::pdf::EuTrust;
    use std::path::PathBuf;
    use std::sync::Arc;

    #[test]
    fn the_settings_say_what_lists_are_kept_and_when() {
        assert_eq!(ago(60), "just now");
        assert_eq!(ago(5 * 3600), "today");
        assert_eq!(ago(30 * 3600), "yesterday");
        assert_eq!(ago(9 * 86_400), "9 days ago");
        let mut status = EuStatus::default();
        assert_eq!(summary(&status, 1000), None);
        status.lists = Some(Arc::new(EuTrust::new(Vec::new())));
        status.updated = Some(1000 - 2 * 86_400);
        assert_eq!(
            summary(&status, 1000).unwrap(),
            "Lists from 0 countries, fetched 2 days ago."
        );
        status.busy = true;
        assert_eq!(summary(&status, 1000).unwrap(), "Getting the lists…");
    }

    #[test]
    fn an_older_or_long_overdue_list_replaces_nothing() {
        let day = 24 * 3600;
        assert!(current(5, Some(1000 * day), None, 900 * day).is_ok());
        assert!(current(5, Some(1000 * day), Some(5), 900 * day).is_ok());
        assert!(current(6, None, Some(5), 900 * day).is_ok());
        let older = current(4, Some(1000 * day), Some(5), 900 * day).unwrap_err();
        assert!(older.contains("older than the one kept"), "{older}");
        // A little late is usual; long overdue isn't.
        assert!(current(5, Some(1000 * day), None, 1010 * day).is_ok());
        assert!(current(5, Some(1000 * day), None, 1040 * day).is_err());
    }

    #[gpui_kit::test]
    fn the_lists_count_only_while_turned_on(cx: &mut TestAppContext) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            AppState::init_ephemeral(cx);
            cx.global_mut::<AppState>().eu.lists = Some(Arc::new(EuTrust::new(Vec::new())));
            AppState::trust_changed(cx);
        });
        assert!(cx.update(|cx| AppState::trust(cx).eu().is_none()));
        cx.update(|cx| {
            AppState::update_prefs(cx, |p| p.eu_lists = true);
            AppState::trust_changed(cx);
        });
        assert!(cx.update(|cx| AppState::trust(cx).eu().is_some()));
        // Nothing is fetched where nothing could be kept.
        cx.update(|cx| super::start(true, cx));
        assert!(cx.update(|cx| !cx.global::<AppState>().eu.busy));
        cx.update(|cx| {
            AppState::update_prefs(cx, |p| p.eu_lists = false);
            AppState::trust_changed(cx);
        });
        assert!(cx.update(|cx| AppState::trust(cx).eu().is_none()));
    }

    /// The real lists, fetched (`MDEDIT_EU_OUT`: where to keep them).
    #[test]
    #[ignore]
    fn the_real_lists_are_fetched_and_kept() {
        let dir = PathBuf::from(std::env::var("MDEDIT_EU_OUT").unwrap());
        assert!(crate::net::https_works());
        let started = std::time::Instant::now();
        let problems = fetch_all(&dir, &get).unwrap();
        println!("fetched in {:?}", started.elapsed());
        for p in &problems {
            println!("problem: {p}");
        }
        let kept = read_kept(&dir).unwrap();
        println!(
            "{} countries of {}",
            kept.trust.lists().len(),
            kept.lotl.lists.len()
        );
        assert!(kept.trust.lists().len() >= 25);
        assert!(!stale(&kept, now()));
    }
}
