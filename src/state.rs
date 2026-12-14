//! Persistent user state (auto-sync on/off) stored in a tiny key=value file.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// Which monitor's taskbar counts as the source of a change.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SourceMode {
    /// A change on any monitor is propagated to the others.
    #[default]
    Any,
    /// Only the primary monitor is the master.
    Primary,
}

impl SourceMode {
    fn as_str(self) -> &'static str {
        match self {
            SourceMode::Any => "any",
            SourceMode::Primary => "primary",
        }
    }

    fn parse(value: &str) -> Option<Self> {
        match value {
            "any" => Some(SourceMode::Any),
            "primary" => Some(SourceMode::Primary),
            _ => None,
        }
    }
}

/// Default poll interval in milliseconds.
pub const DEFAULT_POLL_MS: u32 = 750;
const MIN_POLL_MS: u32 = 200;
const MAX_POLL_MS: u32 = 10_000;

/// Clamps a poll interval to `0` (off) or `200..=10000` ms.
pub fn clamp_poll_ms(ms: u32) -> u32 {
    if ms == 0 {
        0
    } else {
        ms.clamp(MIN_POLL_MS, MAX_POLL_MS)
    }
}

/// State that survives restarts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct State {
    pub auto_sync: bool,
    pub source_mode: SourceMode,
    /// Poll interval in ms, 0 = off.
    pub poll_ms: u32,
    /// Whether the update check is enabled.
    pub update_check: bool,
    /// Release tag the user chose to ignore, e.g. `v0.3.0`.
    pub ignored_version: Option<String>,
    /// Release tag a desktop notification was already shown for.
    pub notified_version: Option<String>,
    /// Unix seconds of the last successful update check, 0 = never.
    pub last_check: u64,
}

impl Default for State {
    fn default() -> Self {
        State {
            auto_sync: true,
            source_mode: SourceMode::Any,
            poll_ms: DEFAULT_POLL_MS,
            update_check: true,
            ignored_version: None,
            notified_version: None,
            last_check: 0,
        }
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
        let mut text = format!(
            "auto_sync={}\nsource_mode={}\npoll_ms={}\nupdate_check={}\nlast_check={}\n",
            self.auto_sync,
            self.source_mode.as_str(),
            self.poll_ms,
            self.update_check,
            self.last_check
        );
        if let Some(tag) = &self.ignored_version {
            text.push_str(&format!("ignored_version={tag}\n"));
        }
        if let Some(tag) = &self.notified_version {
            text.push_str(&format!("notified_version={tag}\n"));
        }
        crate::fsutil::write_atomic(path, text.as_bytes())
    }

    fn parse(text: &str) -> State {
        let mut state = State::default();
        for line in text.lines() {
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            let value = value.trim();
            match key.trim() {
                "auto_sync" => match value {
                    "true" => state.auto_sync = true,
                    "false" => state.auto_sync = false,
                    _ => {}
                },
                "source_mode" => {
                    if let Some(mode) = SourceMode::parse(value) {
                        state.source_mode = mode;
                    }
                }
                "poll_ms" => {
                    if let Ok(ms) = value.parse::<u32>() {
                        state.poll_ms = clamp_poll_ms(ms);
                    }
                }
                "update_check" => match value {
                    "true" => state.update_check = true,
                    "false" => state.update_check = false,
                    _ => {}
                },
                "ignored_version" => {
                    // Empty or whitespace-containing tags are malformed.
                    if value.is_empty() {
                        state.ignored_version = None;
                    } else if !value.chars().any(char::is_whitespace) {
                        state.ignored_version = Some(value.to_string());
                    }
                }
                "notified_version" => {
                    if value.is_empty() {
                        state.notified_version = None;
                    } else if !value.chars().any(char::is_whitespace) {
                        state.notified_version = Some(value.to_string());
                    }
                }
                "last_check" => {
                    if let Ok(ts) = value.parse::<u64>() {
                        state.last_check = ts;
                    }
                }
                _ => {}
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
        let off = State {
            auto_sync: false,
            ..State::default()
        };
        off.save_to(&path).unwrap();
        assert_eq!(State::load_from(&path), off);
        State::default().save_to(&path).unwrap();
        assert_eq!(State::load_from(&path), State::default());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn roundtrip_new_keys() {
        let dir = temp_dir("newkeys");
        let path = dir.join("state");
        let st = State {
            auto_sync: true,
            source_mode: SourceMode::Primary,
            poll_ms: 0,
            ..State::default()
        };
        st.save_to(&path).unwrap();
        assert_eq!(State::load_from(&path), st);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn old_file_format_gets_defaults_for_new_keys() {
        let dir = temp_dir("oldfmt");
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("state");
        fs::write(&path, "auto_sync=false\n").unwrap();
        let st = State::load_from(&path);
        assert!(!st.auto_sync);
        assert_eq!(st.source_mode, SourceMode::Any);
        assert_eq!(st.poll_ms, DEFAULT_POLL_MS);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn source_mode_and_poll_parse_tolerantly() {
        assert_eq!(
            State::parse("source_mode= primary \n").source_mode,
            SourceMode::Primary
        );
        assert_eq!(
            State::parse("source_mode=bogus\n").source_mode,
            SourceMode::Any
        );
        assert_eq!(State::parse("poll_ms=abc\n").poll_ms, DEFAULT_POLL_MS);
        assert_eq!(State::parse("poll_ms=-5\n").poll_ms, DEFAULT_POLL_MS);
        assert_eq!(State::parse("poll_ms=0\n").poll_ms, 0);
        assert_eq!(State::parse("poll_ms=50\n").poll_ms, 200);
        assert_eq!(State::parse("poll_ms=999999\n").poll_ms, 10_000);
        assert_eq!(State::parse("poll_ms=1500\n").poll_ms, 1500);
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
        State {
            auto_sync: false,
            ..State::default()
        }
        .save_to(&path)
        .unwrap();
        let names: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, vec![std::ffi::OsString::from("state")]);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn old_file_without_update_keys_gets_update_defaults() {
        let st = State::parse("auto_sync=false\nsource_mode=primary\npoll_ms=1000\n");
        assert!(st.update_check);
        assert_eq!(st.ignored_version, None);
        assert_eq!(st.notified_version, None);
        assert_eq!(st.last_check, 0);
    }

    #[test]
    fn roundtrip_update_keys() {
        let dir = temp_dir("updatekeys");
        let path = dir.join("state");
        for ignored in [None, Some("v0.3.0".to_string())] {
            let st = State {
                update_check: false,
                ignored_version: ignored.clone(),
                notified_version: ignored.map(|t| t + "-n"),
                last_check: 1_765_000_000,
                ..State::default()
            };
            st.save_to(&path).unwrap();
            assert_eq!(State::load_from(&path), st);
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn malformed_update_keys_fall_back_to_defaults() {
        let st = State::parse(
            "update_check=maybe\nlast_check=-1\nignored_version=v1 beta\nauto_sync=false\n",
        );
        assert!(st.update_check);
        assert_eq!(st.last_check, 0);
        assert_eq!(st.ignored_version, None);
        assert!(!st.auto_sync);
        assert_eq!(State::parse("last_check=abc\n").last_check, 0);
        assert_eq!(State::parse("ignored_version=\n").ignored_version, None);
        assert_eq!(
            State::parse("notified_version=v1 beta\n").notified_version,
            None
        );
    }
}
