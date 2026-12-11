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
