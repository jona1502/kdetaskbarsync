//! inotify-based watcher for the Plasma config file, with debouncing.
//!
//! plasmashell replaces the config file atomically (new inode), so a watch on
//! the file itself would go stale. We watch the parent directory instead and
//! filter events by file name.

use std::env;
use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};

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
