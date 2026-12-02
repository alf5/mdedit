//! Noticing that the folders shown in the file tree gained, lost or renamed
//! an entry.
//!
//! Only the directories the tree is actually showing are watched — the root
//! and each expanded folder — and each one non-recursively. A recursive watch
//! on a project root would arm a watch per directory in every `node_modules`
//! and `target` below it, which is exactly what the lazily expanded tree is
//! there to avoid.
//!
//! Contents changing is not news to the tree, and neither is anything being
//! read: listing a directory is itself an access to it, so reacting to those
//! would have every refresh trigger the next.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use notify::event::ModifyKind;
use notify::{EventKind, RecommendedWatcher, RecursiveMode, Watcher};

#[derive(Default)]
struct Inner {
    dirs: HashSet<PathBuf>,
    /// Dropping this stops delivery, so it has to be kept alive here.
    watcher: Option<RecommendedWatcher>,
}

/// Watches a set of directories and calls back, on the watcher's thread,
/// whenever an entry appears in one, disappears or is renamed. One change can
/// arrive as several events, so the callback should coalesce.
pub struct TreeWatch {
    inner: Mutex<Inner>,
    on_change: Arc<dyn Fn() + Send + Sync>,
}

/// Could this event change what a directory lists?
pub fn changes_listing(kind: &EventKind) -> bool {
    match kind {
        EventKind::Create(_) | EventKind::Remove(_) => true,
        EventKind::Modify(ModifyKind::Name(_)) => true,
        // A rescan request or an event the backend couldn't classify: it may
        // have been anything, so look.
        EventKind::Any | EventKind::Other => true,
        EventKind::Modify(_) | EventKind::Access(_) => false,
    }
}

impl TreeWatch {
    pub fn new(on_change: impl Fn() + Send + Sync + 'static) -> Self {
        TreeWatch {
            inner: Mutex::new(Inner::default()),
            on_change: Arc::new(on_change),
        }
    }

    /// Watch exactly these directories, arming and disarming only the
    /// difference from last time.
    pub fn set_dirs(&self, dirs: impl IntoIterator<Item = PathBuf>) {
        let wanted: HashSet<PathBuf> = dirs.into_iter().collect();
        let mut inner = self.inner.lock().unwrap();
        if inner.watcher.is_none() {
            let on_change = self.on_change.clone();
            inner.watcher =
                notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
                    if let Ok(event) = res
                        && changes_listing(&event.kind)
                    {
                        on_change();
                    }
                })
                .ok();
        }
        let old = std::mem::take(&mut inner.dirs);
        if let Some(watcher) = inner.watcher.as_mut() {
            for dir in old.difference(&wanted) {
                let _ = watcher.unwatch(dir);
            }
            for dir in wanted.difference(&old) {
                // A directory that can't be watched just goes without live
                // updates; refocusing the window still refreshes it.
                let _ = watcher.watch(dir, RecursiveMode::NonRecursive);
            }
        }
        inner.dirs = wanted;
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;
    use std::time::Duration;

    use super::*;
    use notify::event::{AccessKind, CreateKind, DataChange, RemoveKind, RenameMode};

    #[test]
    fn only_listing_changes_count() {
        assert!(changes_listing(&EventKind::Create(CreateKind::File)));
        assert!(changes_listing(&EventKind::Remove(RemoveKind::Folder)));
        assert!(changes_listing(&EventKind::Modify(ModifyKind::Name(
            RenameMode::Both
        ))));
        assert!(!changes_listing(&EventKind::Modify(ModifyKind::Data(
            DataChange::Content
        ))));
        assert!(!changes_listing(&EventKind::Access(AccessKind::Read)));
    }

    #[test]
    fn reports_a_new_file_in_a_watched_dir() {
        let dir = std::env::temp_dir().join(format!("mdedit-tree-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (tx, rx) = mpsc::channel();
        let tx = Mutex::new(tx);
        let w = TreeWatch::new(move || {
            let _ = tx.lock().unwrap().send(());
        });
        w.set_dirs([dir.clone()]);
        std::fs::write(dir.join("new.md"), "x").unwrap();
        assert!(rx.recv_timeout(Duration::from_secs(5)).is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
