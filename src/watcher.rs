//! inotify-based watcher for the Plasma config file, with debouncing.
//!
//! plasmashell replaces the config file atomically (new inode), so a watch on
//! the file itself would go stale. We watch the parent directory instead and
//! filter events by file name.

use std::env;
use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Sender};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use inotify::{EventMask, Inotify, WatchDescriptor, WatchMask, Watches};

/// Event emitted by the watcher after the config file settled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Event {
    ConfigChanged,
}

/// File name of the Plasma panel configuration.
pub const CONFIG_FILE_NAME: &str = "plasma-org.kde.plasma.desktop-appletsrc";

/// Resolves the default config path: `$XDG_CONFIG_HOME` (if set, non-empty and
/// absolute) or `$HOME/.config`, followed by the Plasma config file name.
pub fn default_config_path() -> io::Result<PathBuf> {
    let base = match env::var_os("XDG_CONFIG_HOME") {
        Some(dir) if !dir.is_empty() && Path::new(&dir).is_absolute() => PathBuf::from(dir),
        _ => match env::var_os("HOME") {
            Some(home) if !home.is_empty() => PathBuf::from(home).join(".config"),
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    "neither XDG_CONFIG_HOME nor HOME is set",
                ));
            }
        },
    };
    Ok(base.join(CONFIG_FILE_NAME))
}

/// Watches one config file (by directory + file name).
#[derive(Debug, Clone)]
pub struct ConfigWatcher {
    dir: PathBuf,
    file_name: OsString,
}

impl ConfigWatcher {
    /// Creates a watcher for the file at `path`. The file does not have to
    /// exist yet, but its parent directory does when the watcher is started.
    pub fn new(path: impl AsRef<Path>) -> io::Result<Self> {
        let path = path.as_ref();
        let file_name = path
            .file_name()
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "path has no file name"))?
            .to_owned();
        let dir = match path.parent() {
            Some(p) if !p.as_os_str().is_empty() => p.to_owned(),
            _ => PathBuf::from("."),
        };
        Ok(Self { dir, file_name })
    }
}

/// Handle to a running watcher. Dropping it stops the watcher.
#[derive(Debug)]
pub struct WatcherHandle {
    watches: Watches,
    wd: WatchDescriptor,
    threads: Vec<JoinHandle<()>>,
}

impl WatcherHandle {
    /// Stops the watcher and joins its threads.
    pub fn stop(mut self) {
        self.shutdown();
    }

    fn shutdown(&mut self) {
        // Removing the watch makes the kernel queue IN_IGNORED, which wakes
        // the blocking reader thread so it can exit. An error means the watch
        // is already gone (e.g. directory deleted), which is fine.
        let _ = self.watches.remove(self.wd.clone());
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
    }
}

impl Drop for WatcherHandle {
    fn drop(&mut self) {
        self.shutdown();
    }
}

impl ConfigWatcher {
    /// Starts watching on two background threads and returns a handle.
    ///
    /// API choice: the watcher pushes into a `std::sync::mpsc::Sender<T>` for
    /// any `T: From<Event>`. A worker thread that also receives UI messages
    /// can therefore share one channel and one `recv()` loop. No async runtime
    /// is needed.
    ///
    /// Threads: a reader blocks in `read_events_blocking` and forwards raw
    /// matches over an internal channel; a debouncer waits with
    /// `recv_timeout`, so nothing busy-loops. After the first matching event
    /// it waits until `debounce` passed without another one, then sends
    /// exactly one `Event::ConfigChanged`. The watcher also ends on its own
    /// when the receiving side of `tx` is dropped (at the latest on the next
    /// directory event).
    pub fn spawn<T>(self, debounce: Duration, tx: Sender<T>) -> io::Result<WatcherHandle>
    where
        T: From<Event> + Send + 'static,
    {
        let mut inotify = Inotify::init()?;
        let watches = inotify.watches();
        let mask = WatchMask::CLOSE_WRITE | WatchMask::MOVED_TO | WatchMask::CREATE;
        let wd = inotify.watches().add(&self.dir, mask)?;
        let (raw_tx, raw_rx) = mpsc::channel::<()>();
        let file_name = self.file_name;

        let reader = thread::Builder::new()
            .name("config-watch-reader".into())
            .spawn(move || {
                let mut buf = [0u8; 4096];
                loop {
                    let events = match inotify.read_events_blocking(&mut buf) {
                        Ok(events) => events,
                        Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                        Err(_) => return,
                    };
                    for ev in events {
                        // IN_IGNORED: watch removed (stop or dir deleted).
                        if ev.mask.contains(EventMask::IGNORED) {
                            return;
                        }
                        if ev.name == Some(file_name.as_os_str()) && raw_tx.send(()).is_err() {
                            return;
                        }
                    }
                }
            })?;

        let debouncer = thread::Builder::new()
            .name("config-watch-debounce".into())
            .spawn(move || {
                // Wait for the first event, then for a quiet period.
                while raw_rx.recv().is_ok() {
                    while raw_rx.recv_timeout(debounce).is_ok() {}
                    if tx.send(Event::ConfigChanged.into()).is_err() {
                        return;
                    }
                }
            })?;

        Ok(WatcherHandle {
            watches,
            wd,
            threads: vec![reader, debouncer],
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::process;
    use std::sync::mpsc::Receiver;

    const DEBOUNCE: Duration = Duration::from_millis(150);
    const WAIT: Duration = Duration::from_millis(1500);

    struct TestDir(PathBuf);

    impl TestDir {
        fn new(tag: &str) -> Self {
            let dir = env::temp_dir().join(format!("kdetaskbarsync-{tag}-{}", process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).expect("create temp dir");
            Self(dir)
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn start(dir: &TestDir) -> (WatcherHandle, Receiver<Event>, PathBuf) {
        let path = dir.0.join(CONFIG_FILE_NAME);
        let (tx, rx) = mpsc::channel();
        let handle = ConfigWatcher::new(&path)
            .expect("watcher")
            .spawn(DEBOUNCE, tx)
            .expect("spawn");
        (handle, rx, path)
    }

    fn atomic_replace(path: &Path, content: &str) {
        let tmp = path.with_extension("tmp");
        fs::write(&tmp, content).expect("write tmp");
        fs::rename(&tmp, path).expect("rename");
    }

    #[test]
    fn burst_of_atomic_replaces_emits_one_event() {
        let dir = TestDir::new("burst");
        let (handle, rx, path) = start(&dir);
        fs::write(&path, "a").expect("write");
        for i in 0..5 {
            atomic_replace(&path, &format!("v{i}"));
            thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(rx.recv_timeout(WAIT), Ok(Event::ConfigChanged));
        assert!(rx.recv_timeout(DEBOUNCE * 3).is_err(), "expected one event");
        handle.stop();
    }

    #[test]
    fn separate_changes_emit_separate_events() {
        let dir = TestDir::new("separate");
        let (handle, rx, path) = start(&dir);
        atomic_replace(&path, "one");
        assert_eq!(rx.recv_timeout(WAIT), Ok(Event::ConfigChanged));
        atomic_replace(&path, "two");
        assert_eq!(rx.recv_timeout(WAIT), Ok(Event::ConfigChanged));
        handle.stop();
    }

    #[test]
    fn other_file_names_are_ignored() {
        let dir = TestDir::new("other");
        let (handle, rx, _) = start(&dir);
        fs::write(dir.0.join("unrelated"), "x").expect("write");
        atomic_replace(&dir.0.join("other-rc"), "y");
        assert!(rx.recv_timeout(DEBOUNCE * 3).is_err());
        handle.stop();
    }

    #[test]
    fn stop_joins_threads() {
        let dir = TestDir::new("stop");
        let (handle, _rx, _) = start(&dir);
        handle.stop();
    }

    #[test]
    fn default_path_ends_with_config_file_name() {
        if let Ok(p) = default_config_path() {
            assert!(p.ends_with(CONFIG_FILE_NAME));
        }
    }
}
