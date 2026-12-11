//! Snapshot of the last agreed ("canonical") widget configuration per widget
//! type, used to detect which panel the user changed.
//!
//! Stored as JSON at `$XDG_STATE_HOME/kdetaskbarsync/snapshot.json`
//! (fallback `$HOME/.local/state/kdetaskbarsync/snapshot.json`). The canonical
//! payload is kept as an opaque `serde_json::Value` so this module does not
//! depend on the typed config model.

// Not wired into the app yet; remove once the sync logic uses it.
#![allow(dead_code)]

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::Value;

const VERSION: u32 = 1;

/// Why `Snapshot::load` returned what it did (for logging).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoadStatus {
    /// File read and parsed successfully.
    Loaded,
    /// No file (or no state directory); started empty.
    Missing,
    /// File unreadable or not valid snapshot JSON; started empty.
    Corrupt,
    /// File has a different `version`; started empty.
    VersionMismatch,
}

/// Canonical config of one widget type plus the widgets that follow it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TypeEntry {
    pub canonical: Value,
    pub members: Vec<u32>,
    /// Unix seconds of the last change to `canonical` or `members`.
    pub updated: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Snapshot {
    version: u32,
    pending: bool,
    types: BTreeMap<String, TypeEntry>,
}

impl Default for Snapshot {
    fn default() -> Self {
        Snapshot {
            version: VERSION,
            pending: false,
            types: BTreeMap::new(),
        }
    }
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

impl Snapshot {
    /// Default location, see module docs.
    pub fn default_path() -> Option<PathBuf> {
        Self::path_from(std::env::var_os("XDG_STATE_HOME"), std::env::var_os("HOME"))
    }

    /// Path resolution with the environment passed in (testable).
    fn path_from(xdg_state: Option<OsString>, home: Option<OsString>) -> Option<PathBuf> {
        let base = match xdg_state.filter(|v| !v.is_empty()) {
            Some(v) => PathBuf::from(v),
            None => {
                let home = home.filter(|v| !v.is_empty())?;
                PathBuf::from(home).join(".local").join("state")
            }
        };
        Some(base.join("kdetaskbarsync").join("snapshot.json"))
    }

    /// Load from the default path; never fails.
    pub fn load() -> (Snapshot, LoadStatus) {
        match Self::default_path() {
            Some(p) => Self::load_from(&p),
            None => (Snapshot::default(), LoadStatus::Missing),
        }
    }

    /// Load from `path`; missing, corrupt or version-mismatched files yield an
    /// empty snapshot together with the reason.
    pub fn load_from(path: &Path) -> (Snapshot, LoadStatus) {
        let bytes = match fs::read(path) {
            Ok(b) => b,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                return (Snapshot::default(), LoadStatus::Missing);
            }
            Err(_) => return (Snapshot::default(), LoadStatus::Corrupt),
        };
        // Check the version first so a future format is reported as such.
        #[derive(Deserialize)]
        struct Probe {
            version: u32,
        }
        match serde_json::from_slice::<Probe>(&bytes) {
            Ok(p) if p.version != VERSION => {
                return (Snapshot::default(), LoadStatus::VersionMismatch);
            }
            Ok(_) => {}
            Err(_) => return (Snapshot::default(), LoadStatus::Corrupt),
        }
        match serde_json::from_slice::<Snapshot>(&bytes) {
            Ok(s) => (s, LoadStatus::Loaded),
            Err(_) => (Snapshot::default(), LoadStatus::Corrupt),
        }
    }

    /// Save to the default path (see `save_to`).
    pub fn save(&self) -> io::Result<()> {
        let path = Self::default_path().ok_or_else(|| {
            io::Error::new(io::ErrorKind::NotFound, "no state directory (HOME unset)")
        })?;
        self.save_to(&path)
    }

    /// Save to `path` atomically. Returns `Ok(())` without touching the file
    /// when its current bytes already equal the serialized snapshot, so
    /// repeated saves of unchanged data do not rewrite (or bump the mtime of)
    /// the file.
    pub fn save_to(&self, path: &Path) -> io::Result<()> {
        let mut bytes = serde_json::to_vec_pretty(self)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        bytes.push(b'\n');
        if fs::read(path).is_ok_and(|old| old == bytes) {
            return Ok(());
        }
        crate::fsutil::write_atomic(path, &bytes)
    }

    pub fn pending(&self) -> bool {
        self.pending
    }

    pub fn set_pending(&mut self, pending: bool) {
        self.pending = pending;
    }

    pub fn type_entry(&self, widget_type: &str) -> Option<&TypeEntry> {
        self.types.get(widget_type)
    }

    pub fn types(&self) -> impl Iterator<Item = (&str, &TypeEntry)> {
        self.types.iter().map(|(k, v)| (k.as_str(), v))
    }

    /// Set canonical config and members for a type. The `updated` timestamp
    /// only moves when something actually changed.
    pub fn set_type(&mut self, widget_type: &str, canonical: Value, members: Vec<u32>) {
        if let Some(e) = self.types.get(widget_type)
            && e.canonical == canonical
            && e.members == members
        {
            return;
        }
        self.types.insert(
            widget_type.to_string(),
            TypeEntry {
                canonical,
                members,
                updated: now_secs(),
            },
        );
    }

    pub fn remove_type(&mut self, widget_type: &str) -> Option<TypeEntry> {
        self.types.remove(widget_type)
    }

    pub fn is_member(&self, widget_type: &str, widget_id: u32) -> bool {
        self.type_entry(widget_type)
            .is_some_and(|e| e.members.contains(&widget_id))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::time::Duration;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "kdetaskbarsync-snap-{}-{}",
            name,
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    fn sample() -> Snapshot {
        let mut s = Snapshot::default();
        s.set_type(
            "org.kde.plasma.icontasks",
            json!({"keys": ["a"], "vals": {"a": {"list": true, "set": false, "v": ["x"]}}}),
            vec![3, 7],
        );
        s
    }

    #[test]
    fn roundtrip() {
        let dir = temp_dir("roundtrip");
        let path = dir.join("sub").join("snapshot.json");
        let s = sample();
        s.save_to(&path).unwrap();
        let (loaded, status) = Snapshot::load_from(&path);
        assert_eq!(status, LoadStatus::Loaded);
        assert_eq!(loaded, s);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_file_is_empty() {
        let dir = temp_dir("missing");
        let (s, status) = Snapshot::load_from(&dir.join("nope.json"));
        assert_eq!(status, LoadStatus::Missing);
        assert_eq!(s, Snapshot::default());
    }

    #[test]
    fn corrupt_file_is_empty() {
        let dir = temp_dir("corrupt");
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("snapshot.json");
        for junk in ["", "{not json", "[]", "{\"version\":1}"] {
            fs::write(&path, junk).unwrap();
            let (s, status) = Snapshot::load_from(&path);
            assert_eq!(status, LoadStatus::Corrupt, "input: {junk:?}");
            assert_eq!(s, Snapshot::default());
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn version_mismatch_is_empty() {
        let dir = temp_dir("version");
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("snapshot.json");
        fs::write(&path, r#"{"version":2,"pending":true,"types":{}}"#).unwrap();
        let (s, status) = Snapshot::load_from(&path);
        assert_eq!(status, LoadStatus::VersionMismatch);
        assert_eq!(s, Snapshot::default());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn default_path_env_fallback() {
        let os = |s: &str| Some(OsString::from(s));
        let xdg = PathBuf::from("/xdg/state/kdetaskbarsync/snapshot.json");
        let home = PathBuf::from("/home/u/.local/state/kdetaskbarsync/snapshot.json");
        assert_eq!(
            Snapshot::path_from(os("/xdg/state"), os("/home/u")),
            Some(xdg)
        );
        assert_eq!(
            Snapshot::path_from(os(""), os("/home/u")),
            Some(home.clone())
        );
        assert_eq!(Snapshot::path_from(None, os("/home/u")), Some(home));
        assert_eq!(Snapshot::path_from(None, os("")), None);
        assert_eq!(Snapshot::path_from(None, None), None);
    }

    #[test]
    fn identical_save_does_not_rewrite() {
        let dir = temp_dir("onchange");
        let path = dir.join("snapshot.json");
        let mut s = sample();
        s.save_to(&path).unwrap();
        let m1 = fs::metadata(&path).unwrap().modified().unwrap();
        std::thread::sleep(Duration::from_millis(50));
        s.save_to(&path).unwrap();
        // Re-setting identical data keeps `updated`, so still no rewrite.
        s.set_type(
            "org.kde.plasma.icontasks",
            s.types["org.kde.plasma.icontasks"].canonical.clone(),
            vec![3, 7],
        );
        s.save_to(&path).unwrap();
        assert_eq!(fs::metadata(&path).unwrap().modified().unwrap(), m1);
        s.set_pending(true);
        std::thread::sleep(Duration::from_millis(50));
        s.save_to(&path).unwrap();
        assert!(fs::metadata(&path).unwrap().modified().unwrap() > m1);
        let names: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names.len(), 1);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn pending_roundtrip() {
        let dir = temp_dir("pending");
        let path = dir.join("snapshot.json");
        let mut s = Snapshot::default();
        assert!(!s.pending());
        s.set_pending(true);
        s.save_to(&path).unwrap();
        assert!(Snapshot::load_from(&path).0.pending());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn members_and_types() {
        let mut s = sample();
        let t = "org.kde.plasma.icontasks";
        assert!(s.is_member(t, 3));
        assert!(!s.is_member(t, 4));
        assert!(!s.is_member("other", 3));
        s.set_type(t, json!(1), vec![4]);
        assert!(!s.is_member(t, 3));
        assert!(s.is_member(t, 4));
        assert_eq!(s.types().count(), 1);
        assert!(s.remove_type(t).is_some());
        assert!(s.type_entry(t).is_none());
        assert!(s.remove_type(t).is_none());
    }
}
