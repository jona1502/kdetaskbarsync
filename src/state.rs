//! Persistent user state (auto-sync on/off) stored in a tiny key=value file.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// State that survives restarts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct State {
    pub auto_sync: bool,
}

impl Default for State {
    fn default() -> Self {
        State { auto_sync: true }
    }
}

impl State {
    /// Default location: `$XDG_CONFIG_HOME/kdetaskbarsync/state`,
    /// falling back to `$HOME/.config/kdetaskbarsync/state`.
    pub fn default_path() -> Option<PathBuf> {
        let base = match std::env::var_os("XDG_CONFIG_HOME") {
            Some(v) if !v.is_empty() => PathBuf::from(v),
            _ => {
                let home = std::env::var_os("HOME").filter(|v| !v.is_empty())?;
                PathBuf::from(home).join(".config")
            }
        };
        Some(base.join("kdetaskbarsync").join("state"))
    }

    /// Load from the default path; never fails, falls back to defaults.
    pub fn load() -> State {
        match Self::default_path() {
            Some(p) => Self::load_from(&p),
            None => State::default(),
        }
    }

    /// Load from `path`; missing or unreadable file yields defaults.
    pub fn load_from(path: &Path) -> State {
        match fs::read_to_string(path) {
            Ok(text) => Self::parse(&text),
            Err(_) => State::default(),
        }
    }

    /// Save to the default path.
    pub fn save(&self) -> io::Result<()> {
        let path = Self::default_path().ok_or_else(|| {
            io::Error::new(io::ErrorKind::NotFound, "no config directory (HOME unset)")
        })?;
        self.save_to(&path)
    }

    /// Save to `path` atomically (temp file in the same dir, then rename).
    pub fn save_to(&self, path: &Path) -> io::Result<()> {
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir)?;
        }
        let mut tmp = path.as_os_str().to_owned();
        tmp.push(".tmp");
        let tmp = PathBuf::from(tmp);
        let result = fs::write(&tmp, format!("auto_sync={}\n", self.auto_sync))
            .and_then(|()| fs::rename(&tmp, path));
        if result.is_err() {
            let _ = fs::remove_file(&tmp);
        }
        result
    }

    fn parse(text: &str) -> State {
        let mut state = State::default();
        for line in text.lines() {
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            if key.trim() == "auto_sync" {
                match value.trim() {
                    "true" => state.auto_sync = true,
                    "false" => state.auto_sync = false,
                    _ => {}
                }
            }
        }
        state
    }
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
    fn roundtrip() {
        let dir = temp_dir("roundtrip");
        let path = dir.join("sub").join("state");
        let off = State { auto_sync: false };
        off.save_to(&path).unwrap();
        assert_eq!(State::load_from(&path), off);
        State::default().save_to(&path).unwrap();
        assert_eq!(State::load_from(&path), State::default());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_file_gives_default() {
        let dir = temp_dir("missing");
        assert_eq!(State::load_from(&dir.join("nope")), State::default());
    }

    #[test]
    fn garbage_gives_default_and_unknown_keys_ignored() {
        let dir = temp_dir("garbage");
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("state");
        fs::write(&path, "\u{0}\u{1}xx=\nauto_sync=maybe\n===").unwrap();
        assert_eq!(State::load_from(&path), State::default());
        fs::write(&path, "future=1\n auto_sync = false \n").unwrap();
        assert!(!State::load_from(&path).auto_sync);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_leaves_no_temp_file() {
        let dir = temp_dir("atomic");
        let path = dir.join("state");
        State { auto_sync: false }.save_to(&path).unwrap();
        let names: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, vec![std::ffi::OsString::from("state")]);
        let _ = fs::remove_dir_all(&dir);
    }
}
