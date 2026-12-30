#[cfg(not(target_os = "linux"))]
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Mutex;
use tokio::sync::watch;

pub struct FileWatcher {
    inner: Mutex<WatcherInner>,
    #[cfg(target_os = "linux")]
    inotify: nix::sys::inotify::Inotify,
}

struct WatchEntry {
    path: PathBuf,
    sender: watch::Sender<()>,
    #[cfg(target_os = "linux")]
    wd: Option<nix::sys::inotify::WatchDescriptor>,
}

struct WatcherInner {
    watches: Vec<WatchEntry>,
    #[cfg(not(target_os = "linux"))]
    fingerprints: HashMap<PathBuf, Option<u64>>,
}

#[cfg(not(target_os = "linux"))]
fn path_fingerprint(path: &std::path::Path) -> Option<u64> {
    use std::hash::{Hash, Hasher};
    let meta = std::fs::metadata(path).ok()?;
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    meta.is_dir().hash(&mut hasher);
    meta.len().hash(&mut hasher);
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .hash(&mut hasher);
    if meta.is_dir() {
        if let Ok(entries) = std::fs::read_dir(path) {
            let mut children: Vec<_> = entries.filter_map(|e| e.ok()).collect();
            children.sort_by_key(|e| e.file_name());
            for child in children {
                child.file_name().to_string_lossy().hash(&mut hasher);
                if let Ok(meta) = child.metadata() {
                    meta.is_dir().hash(&mut hasher);
                    meta.len().hash(&mut hasher);
                    meta.modified()
                        .ok()
                        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                        .map(|d| d.as_nanos())
                        .hash(&mut hasher);
                }
            }
        }
    }
    Some(hasher.finish())
}

impl Default for FileWatcher {
    fn default() -> Self {
        Self::new()
    }
}

impl FileWatcher {
    pub fn new() -> Self {
        #[cfg(target_os = "linux")]
        let inotify = {
            use nix::sys::inotify::{InitFlags, Inotify};
            Inotify::init(InitFlags::IN_NONBLOCK)
                .expect("failed to init inotify")
        };

        Self {
            inner: Mutex::new(WatcherInner {
                watches: Vec::new(),
                #[cfg(not(target_os = "linux"))]
                fingerprints: HashMap::new(),
            }),
            #[cfg(target_os = "linux")]
            inotify,
        }
    }

    /// Register a path to watch. Can be called at any time.
    /// Returns a Receiver that fires on change.
    ///
    /// For files: watches the **parent directory** via inotify and filters by
    /// filename. This survives editor save-and-rename patterns (vim, sed -i)
    /// that create a new inode. For directories: watches the directory directly.
    pub fn watch(&self, path: PathBuf) -> watch::Receiver<()> {
        let (tx, rx) = watch::channel(());

        let mut inner = self.inner.lock().unwrap();

        #[cfg(target_os = "linux")]
        let wd = {
            use nix::sys::inotify::AddWatchFlags;
            // For files, watch the parent directory and filter by filename.
            // For directories, watch the directory itself.
            let (watch_target, flags) = if path.is_dir() {
                // Directory watches care about the full lifecycle of children:
                // IN_CLOSE_WRITE/IN_MOVED_TO for file additions or rewrites,
                // IN_CREATE for mkdir of a new subdirectory (e.g. a new plugin
                // being dropped in), IN_DELETE/IN_MOVED_FROM for removal.
                (
                    path.clone(),
                    AddWatchFlags::IN_CLOSE_WRITE
                        | AddWatchFlags::IN_MOVED_TO
                        | AddWatchFlags::IN_CREATE
                        | AddWatchFlags::IN_DELETE
                        | AddWatchFlags::IN_MOVED_FROM,
                )
            } else {
                // File watches intentionally omit IN_CREATE: it fires when the
                // file is created but still empty (e.g. vim delete-then-recreate),
                // causing a spurious reload with an empty config.
                (
                    path.parent().unwrap_or(std::path::Path::new("/")).to_path_buf(),
                    AddWatchFlags::IN_CLOSE_WRITE | AddWatchFlags::IN_MOVED_TO,
                )
            };
            match self.inotify.add_watch(&watch_target, flags) {
                Ok(wd) => Some(wd),
                Err(e) => {
                    tracing::warn!("failed to watch {}: {}", watch_target.display(), e);
                    None
                }
            }
        };

        #[cfg(not(target_os = "linux"))]
        inner.fingerprints.insert(path.clone(), path_fingerprint(&path));

        inner.watches.push(WatchEntry {
            path,
            sender: tx,
            #[cfg(target_os = "linux")]
            wd,
        });
        rx
    }

    /// Start the event loop. Takes &self so the watcher remains usable
    /// for dynamic watch registration.
    #[cfg(target_os = "linux")]
    pub async fn run(&self) {
        use std::os::fd::AsFd;
        use tokio::io::unix::AsyncFd;
        use tokio::io::Interest;

        let async_fd = match AsyncFd::with_interest(
            self.inotify.as_fd().try_clone_to_owned().unwrap(),
            Interest::READABLE,
        ) {
            Ok(fd) => fd,
            Err(e) => {
                tracing::warn!("failed to create AsyncFd for inotify: {}", e);
                return;
            }
        };

        tracing::info!("file watcher started (inotify)");

        loop {
            let mut guard = match async_fd.readable().await {
                Ok(g) => g,
                Err(e) => {
                    tracing::warn!("inotify readable error: {}", e);
                    break;
                }
            };

            // Collect (watch descriptor, filename) pairs from inotify events.
            let mut events: Vec<(nix::sys::inotify::WatchDescriptor, Option<String>)> =
                Vec::new();
            loop {
                match self.inotify.read_events() {
                    Ok(batch) => {
                        if batch.is_empty() {
                            break;
                        }
                        for event in &batch {
                            events.push((
                                event.wd,
                                event
                                    .name
                                    .as_ref()
                                    .map(|n| n.to_string_lossy().to_string()),
                            ));
                        }
                    }
                    Err(nix::errno::Errno::EAGAIN) => break,
                    Err(e) => {
                        tracing::warn!("inotify read error: {}", e);
                        break;
                    }
                }
            }

            guard.clear_ready();

            if !events.is_empty() {
                let inner = self.inner.lock().unwrap();
                for entry in &inner.watches {
                    let is_dir = entry.path.is_dir();
                    let file_name = entry
                        .path
                        .file_name()
                        .map(|f| f.to_string_lossy().to_string())
                        .unwrap_or_default();
                    let should_notify = events.iter().any(|(wd, name)| {
                        entry.wd == Some(*wd)
                            && if is_dir {
                                true
                            } else {
                                name.as_deref() == Some(file_name.as_str())
                            }
                    });
                    if should_notify {
                        let _ = entry.sender.send(());
                    }
                }
            }
        }
    }

    #[cfg(not(target_os = "linux"))]
    pub async fn run(&self) {
        tracing::info!("file watcher started (polling, 5s interval)");

        loop {
            tokio::time::sleep(std::time::Duration::from_secs(5)).await;

            // Collect changes first, then apply - avoids borrow conflict.
            let inner = self.inner.lock().unwrap();
            let mut updates: Vec<(PathBuf, Option<u64>)> = Vec::new();
            let mut to_notify: Vec<usize> = Vec::new();

            for (i, entry) in inner.watches.iter().enumerate() {
                let current = path_fingerprint(&entry.path);
                let previous = inner
                    .fingerprints
                    .get(&entry.path)
                    .copied()
                    .unwrap_or(None);
                if current != previous {
                    updates.push((entry.path.clone(), current));
                    to_notify.push(i);
                }
            }
            drop(inner);

            if !updates.is_empty() {
                let mut inner = self.inner.lock().unwrap();
                for (path, fingerprint) in updates {
                    inner.fingerprints.insert(path, fingerprint);
                }
                for i in to_notify {
                    let _ = inner.watches[i].sender.send(());
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_watch_returns_receiver() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("test.toml");
        std::fs::write(&path, "").unwrap();
        let fw = FileWatcher::new();
        let rx = fw.watch(path);
        assert!(!rx.has_changed().unwrap_or(true));
    }

    #[test]
    fn test_multiple_watches() {
        let tmp = tempfile::tempdir().unwrap();
        let fw = FileWatcher::new();
        let _rx1 = fw.watch(tmp.path().join("a.toml"));
        let _rx2 = fw.watch(tmp.path().join("b.toml"));
        let inner = fw.inner.lock().unwrap();
        assert_eq!(inner.watches.len(), 2);
    }
}
