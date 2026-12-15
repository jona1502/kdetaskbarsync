//! Snapshot of the last agreed ("canonical") widget configuration per logical
//! widget key `type#n` (plugin id plus instance ordinal), used to detect which
//! panel the user changed.
//!
//! Stored as JSON at `$XDG_STATE_HOME/kdetaskbarsync/snapshot.json`
//! (fallback `$HOME/.local/state/kdetaskbarsync/snapshot.json`). The canonical
//! payload is kept as an opaque `serde_json::Value` so this module does not
//! depend on the typed config model.
//!
//! Version 1 was keyed by the bare widget type; loading it renames every key
//! `type` to `type#0` in memory (see [`LoadStatus::Migrated`]). The file itself
//! is only rewritten by the next real change, never by the load.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::Value;

const VERSION: u32 = 2;

/// Why `Snapshot::load` returned what it did (for logging).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoadStatus {
    /// File read and parsed successfully.
    Loaded,
    /// A version 1 file (keyed by bare type) was read and converted in memory; the file is untouched.
    Migrated,
    /// No file (or no state directory); started empty.
    Missing,
    /// File unreadable or not valid snapshot JSON; started empty.
    Corrupt,
    /// File has a different `version`; started empty.
    VersionMismatch,
}

/// Canonical config of one logical widget key plus the widgets that follow it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct KeyEntry {
    pub canonical: Value,
    pub members: Vec<u32>,
    /// Unix seconds of the last change to `canonical` or `members`.
    pub updated: u64,
    /// Widget ids that the sync itself created for this key (always also in `members`). Only
    /// these may be removed again later. Absent in files written before widgets were created.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub created: Vec<u32>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Snapshot {
    version: u32,
    pending: bool,
    keys: BTreeMap<String, KeyEntry>,
}

/// The version 1 file: keyed by the bare widget type.
#[derive(Deserialize)]
struct SnapshotV1 {
    pending: bool,
    types: BTreeMap<String, KeyEntry>,
}

impl From<SnapshotV1> for Snapshot {
    /// A type becomes its first instance: `type` to `type#0`.
    fn from(v1: SnapshotV1) -> Self {
        Snapshot {
            version: VERSION,
            pending: v1.pending,
            keys: v1
                .types
                .into_iter()
                .map(|(t, e)| (format!("{t}#0"), e))
                .collect(),
        }
    }
}

impl Default for Snapshot {
    fn default() -> Self {
        Snapshot {
            version: VERSION,
            pending: false,
            keys: BTreeMap::new(),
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
    /// empty snapshot together with the reason. A version 1 file is migrated in
    /// memory only: `path` is never written here.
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
            Ok(Probe { version: 1 }) => {
                return match serde_json::from_slice::<SnapshotV1>(&bytes) {
                    Ok(v1) => (v1.into(), LoadStatus::Migrated),
                    Err(_) => (Snapshot::default(), LoadStatus::Corrupt),
                };
            }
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

    pub fn entry(&self, key: &str) -> Option<&KeyEntry> {
        self.keys.get(key)
    }

    pub fn entries(&self) -> impl Iterator<Item = (&str, &KeyEntry)> {
        self.keys.iter().map(|(k, v)| (k.as_str(), v))
    }

    /// Set canonical config and members for a logical key `type#n`. The `updated`
    /// timestamp only moves when something actually changed.
    pub fn set_entry(&mut self, key: &str, canonical: Value, members: Vec<u32>) {
        let created = match self.keys.get(key) {
            Some(e) if e.canonical == canonical && e.members == members => return,
            Some(e) => e.created.clone(),
            None => Vec::new(),
        };
        self.keys.insert(
            key.to_string(),
            KeyEntry {
                canonical,
                members,
                updated: now_secs(),
                created,
            },
        );
    }

    /// Records widgets the sync created for `key`: they become members and are remembered in
    /// `created`. Returns false (and records nothing) if the key has no entry yet.
    pub fn record_created(&mut self, key: &str, ids: &[u32]) -> bool {
        let Some(entry) = self.keys.get_mut(key) else {
            return false;
        };
        let mut changed = false;
        for id in ids {
            if !entry.created.contains(id) {
                entry.created.push(*id);
                changed = true;
            }
            if !entry.members.contains(id) {
                entry.members.push(*id);
                changed = true;
            }
        }
        if changed {
            entry.created.sort_unstable();
            entry.members.sort_unstable();
            entry.updated = now_secs();
        }
        true
    }

    /// Forgets widgets that were removed from Plasma: their ids leave `members` and `created`
    /// of every key, and a key that has no member left is dropped. Nothing else changes.
    /// Returns true if anything changed.
    #[allow(dead_code)] // TEMP: used by the worker in a later commit
    pub fn forget_widgets(&mut self, ids: &[u32]) -> bool {
        let mut changed = false;
        let mut emptied = Vec::new();
        for (key, entry) in &mut self.keys {
            let (members, created) = (entry.members.len(), entry.created.len());
            entry.members.retain(|m| !ids.contains(m));
            entry.created.retain(|c| !ids.contains(c));
            if (members, created) != (entry.members.len(), entry.created.len()) {
                changed = true;
                entry.updated = now_secs();
                if entry.members.is_empty() {
                    emptied.push(key.clone());
                }
            }
        }
        for key in emptied {
            self.keys.remove(&key);
        }
        changed
    }

    #[cfg(test)]
    pub fn remove_entry(&mut self, key: &str) -> Option<KeyEntry> {
        self.keys.remove(key)
    }

    #[cfg(test)]
    pub fn is_member(&self, key: &str, widget_id: u32) -> bool {
        self.entry(key)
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
        s.set_entry(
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
        fs::write(&path, r#"{"version":3,"pending":true,"keys":{}}"#).unwrap();
        let (s, status) = Snapshot::load_from(&path);
        assert_eq!(status, LoadStatus::VersionMismatch);
        assert_eq!(s, Snapshot::default());
        let _ = fs::remove_dir_all(&dir);
    }

    /// A real version 1 file: keyed by the bare widget type.
    const V1_FIXTURE: &str = include_str!("../tests/fixtures/snapshot_v1.json");

    #[test]
    fn v1_file_is_migrated_in_memory_without_touching_the_file() {
        let dir = temp_dir("migrate");
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("snapshot.json");
        fs::write(&path, V1_FIXTURE).unwrap();
        let before = fs::metadata(&path).unwrap().modified().unwrap();
        let (s, status) = Snapshot::load_from(&path);
        assert_eq!(status, LoadStatus::Migrated);
        assert!(s.pending());
        let keys: Vec<&str> = s.entries().map(|(k, _)| k).collect();
        assert_eq!(
            keys,
            ["org.kde.plasma.icontasks#0", "org.kde.plasma.systemtray#0"]
        );
        let tasks = s.entry("org.kde.plasma.icontasks#0").unwrap();
        assert_eq!(tasks.members, [82, 105, 181]);
        assert_eq!(tasks.updated, 1_765_000_000);
        assert_eq!(tasks.canonical["keys"][0], "launchers");
        assert!(s.entry("org.kde.plasma.icontasks").is_none());
        // loading wrote nothing
        assert_eq!(fs::read_to_string(&path).unwrap(), V1_FIXTURE);
        assert_eq!(fs::metadata(&path).unwrap().modified().unwrap(), before);
        // the next real save writes version 2
        s.save_to(&path).unwrap();
        let (again, status) = Snapshot::load_from(&path);
        assert_eq!(status, LoadStatus::Loaded);
        assert_eq!(again, s);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn broken_v1_file_is_corrupt() {
        let dir = temp_dir("v1corrupt");
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("snapshot.json");
        fs::write(&path, r#"{"version":1,"types":[]}"#).unwrap();
        assert_eq!(Snapshot::load_from(&path).1, LoadStatus::Corrupt);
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
        s.set_entry(
            "org.kde.plasma.icontasks",
            s.keys["org.kde.plasma.icontasks"].canonical.clone(),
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
    fn created_ids_are_recorded_kept_and_optional_in_the_file() {
        let dir = temp_dir("created");
        let path = dir.join("snapshot.json");
        let t = "org.kde.plasma.systemmonitor#0";
        let mut s = Snapshot::default();
        s.set_entry(t, json!({"keys": []}), vec![12]);
        s.save_to(&path).unwrap();
        // nothing created: the file has no "created" key at all (older files load the same)
        assert!(!fs::read_to_string(&path).unwrap().contains("created"));
        assert!(
            Snapshot::load_from(&path)
                .0
                .entry(t)
                .unwrap()
                .created
                .is_empty()
        );

        assert!(s.record_created(t, &[42, 45]));
        assert!(!s.record_created("unknown#0", &[1]));
        assert_eq!(s.entry(t).unwrap().created, [42, 45]);
        assert_eq!(s.entry(t).unwrap().members, [12, 42, 45]);
        // recording twice changes nothing
        let before = s.clone();
        assert!(s.record_created(t, &[45]));
        assert_eq!(s, before);
        // a new planned member list keeps the created ids
        s.set_entry(t, json!({"keys": []}), vec![12, 42, 45, 50]);
        assert_eq!(s.entry(t).unwrap().created, [42, 45]);
        s.save_to(&path).unwrap();
        assert_eq!(Snapshot::load_from(&path).0, s);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn forgotten_widgets_leave_members_and_created_and_empty_keys_go() {
        let (a, b, c) = (
            "org.kde.plasma.systemmonitor#0",
            "org.kde.plasma.systemmonitor#1",
            "org.kde.plasma.systemmonitor#2",
        );
        let mut s = Snapshot::default();
        s.set_entry(a, json!({"keys": []}), vec![12]);
        s.set_entry(b, json!({"keys": []}), vec![13, 60]);
        s.set_entry(c, json!({"keys": []}), vec![14]);
        assert!(s.record_created(a, &[42]));
        assert!(s.record_created(b, &[43, 46]));
        assert!(s.record_created(c, &[44, 47]));
        let (canonical, updated) = (
            s.entry(a).unwrap().canonical.clone(),
            s.entry(a).unwrap().updated,
        );

        assert!(s.forget_widgets(&[44, 47, 14, 99]));
        assert!(s.entry(c).is_none(), "no member left: the key is dropped");
        // the other keys keep everything but the forgotten ids
        let kept = s.entry(b).unwrap();
        assert_eq!(
            (kept.members.clone(), kept.created.clone()),
            (vec![13, 43, 46, 60], vec![43, 46])
        );
        assert_eq!(s.entry(a).unwrap().members, [12, 42]);
        assert_eq!(s.entry(a).unwrap().canonical, canonical);
        assert_eq!(
            s.entry(a).unwrap().updated,
            updated,
            "untouched keys keep their timestamp"
        );
        // forgetting what is not there changes nothing
        let before = s.clone();
        assert!(!s.forget_widgets(&[44, 99]));
        assert_eq!(s, before);
        // an own (not created) widget that is forgotten leaves members only
        assert!(s.forget_widgets(&[60]));
        assert_eq!(s.entry(b).unwrap().members, [13, 43, 46]);
        assert_eq!(s.entry(b).unwrap().created, [43, 46]);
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
        s.set_entry(t, json!(1), vec![4]);
        assert!(!s.is_member(t, 3));
        assert!(s.is_member(t, 4));
        assert_eq!(s.entries().count(), 1);
        assert!(s.remove_entry(t).is_some());
        assert!(s.entry(t).is_none());
        assert!(s.remove_entry(t).is_none());
    }
}
