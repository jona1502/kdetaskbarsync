//! Tray icons shipped inside the binary.
//!
//! The StatusNotifierItem names a theme icon plus an extra theme root
//! (`IconThemePath`), so the app also works when it was not installed through
//! the package (no `/usr/share/icons` entry). The embedded symbolic SVGs are
//! written to a private theme directory in the runtime dir and that directory
//! is handed to the tray host.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// Icon name of the tray icon while auto-sync is on.
pub const ICON_ACTIVE: &str = "kdetaskbarsync-symbolic";
/// Icon name of the tray icon while auto-sync is off.
pub const ICON_PAUSED: &str = "kdetaskbarsync-paused-symbolic";

const ACTIVE_SVG: &[u8] = include_bytes!("../assets/icons/kdetaskbarsync-symbolic.svg");
const PAUSED_SVG: &[u8] = include_bytes!("../assets/icons/kdetaskbarsync-paused-symbolic.svg");

/// Subdirectory of the theme root that holds the status icons.
const STATUS_DIR: &str = "hicolor/scalable/status";

/// Writes the tray icons below `$XDG_RUNTIME_DIR/kdetaskbarsync/icons` (or the
/// cache dir when there is no runtime dir) and returns that theme root.
pub fn install() -> io::Result<PathBuf> {
    let base = base_dir()
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no runtime or cache directory"))?;
    let root = base.join("kdetaskbarsync").join("icons");
    install_into(&root)?;
    Ok(root)
}

fn base_dir() -> Option<PathBuf> {
    let var = |name: &str| std::env::var_os(name).filter(|v| !v.is_empty());
    if let Some(dir) = var("XDG_RUNTIME_DIR") {
        return Some(PathBuf::from(dir));
    }
    if let Some(dir) = var("XDG_CACHE_HOME") {
        return Some(PathBuf::from(dir));
    }
    var("HOME").map(|home| PathBuf::from(home).join(".cache"))
}

/// Writes both icons below `root` if they are missing or differ.
fn install_into(root: &Path) -> io::Result<()> {
    let dir = root.join(STATUS_DIR);
    fs::create_dir_all(&dir)?;
    write_if_changed(&dir.join(format!("{ICON_ACTIVE}.svg")), ACTIVE_SVG)?;
    write_if_changed(&dir.join(format!("{ICON_PAUSED}.svg")), PAUSED_SVG)
}

/// Atomic write (temp file, then rename); skipped when the content is already right.
fn write_if_changed(path: &Path, content: &[u8]) -> io::Result<()> {
    if fs::read(path).is_ok_and(|existing| existing == content) {
        return Ok(());
    }
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    let result = fs::write(&tmp, content).and_then(|()| fs::rename(&tmp, path));
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("kdetaskbarsync-{}-{}", name, std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn writes_both_icons() {
        let root = temp_dir("icons-write");
        install_into(&root).unwrap();
        let dir = root.join(STATUS_DIR);
        assert_eq!(
            fs::read(dir.join("kdetaskbarsync-symbolic.svg")).unwrap(),
            ACTIVE_SVG
        );
        assert_eq!(
            fs::read(dir.join("kdetaskbarsync-paused-symbolic.svg")).unwrap(),
            PAUSED_SVG
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn is_idempotent_and_repairs_changed_files() {
        let root = temp_dir("icons-idem");
        install_into(&root).unwrap();
        let file = root.join(STATUS_DIR).join("kdetaskbarsync-symbolic.svg");

        // Unchanged content is not rewritten.
        let before = fs::metadata(&file).unwrap().modified().unwrap();
        install_into(&root).unwrap();
        assert_eq!(fs::metadata(&file).unwrap().modified().unwrap(), before);

        // A stale file is replaced, and no temp file stays behind.
        fs::write(&file, b"old").unwrap();
        install_into(&root).unwrap();
        assert_eq!(fs::read(&file).unwrap(), ACTIVE_SVG);
        let leftovers = fs::read_dir(root.join(STATUS_DIR)).unwrap().count();
        assert_eq!(leftovers, 2);
        let _ = fs::remove_dir_all(&root);
    }
}
