//! Typed model of a widget's `[General]` config as `sync.js` reads and accepts it, plus the
//! canonical comparison form (`Canon`) and its fingerprint.
//!
//! Widget types with nested config groups (systemmonitor) use flat keys `Group/Sub|key` (root keys
//! `|key`) with plain string values, see `readNested` in `sync.js`. The `|` marks them: the key
//! tables below (launcher lists, known defaults, ignored keys) never apply to such keys.
//!
//! The canonicalisation rules must stay identical to `canonOf`/`fpOf` in `sync.js`; the
//! parity tests compare both implementations on fixtures produced by the script.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// Keys whose elements are launcher URLs; they are normalised for comparison (never for writing).
const LAUNCHER_LISTS: [&str; 2] = ["launchers", "groupingLauncherUrlBlacklist"];

/// Taskmanager scalars whose default equals "key missing" (same table as `DEFAULTS` in `sync.js`):
/// a widget that stores the default explicitly compares equal to one that lacks the key. The
/// live launcher reorder leaves `showOnlyMinimized=false` behind, and `icontasks` forces
/// `separateLaunchers`. The keys only exist on the task managers, so no widget type is needed.
const KNOWN_DEFAULTS: [(&str, &str); 3] = [
    ("showOnlyMinimized", "false"),
    ("separateLaunchers", "true"),
    ("sortingStrategy", "1"),
];

/// Internal flags that are neither compared nor written (same list as `IGNORED_KEYS` in `sync.js`):
/// kickoff's one-time favorites migration marker. Matched by key name only, like [`KNOWN_DEFAULTS`].
const IGNORED_KEYS: [&str; 1] = ["favoritesPortedToKAstats"];

/// True for the flat key of a nested config group (`Group/Sub|key`, root keys `|key`). No `[General]`
/// key contains `|`; same test as `isNestedKey` in `sync.js`.
pub fn is_nested_key(key: &str) -> bool {
    key.contains('|')
}

/// A config value: a scalar string or a list of strings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Value {
    List(Vec<String>),
    Scalar(String),
}

/// One `[General]` key with the type information the script derived.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    /// The value is a list (written as a JS array).
    pub list: bool,
    /// The list is a set: its order is irrelevant.
    pub set: bool,
    pub v: Value,
}

impl Entry {
    /// Canonical value: scalars become zero or one element, set-lists are sorted and launcher
    /// URLs normalised; a known default (see [`KNOWN_DEFAULTS`]) and an ignored key (see [`IGNORED_KEYS`]) become empty. An empty result
    /// means "empty, missing or default".
    fn canon_values(&self, key: &str) -> Vec<String> {
        let nested = is_nested_key(key);
        if !nested && IGNORED_KEYS.contains(&key) {
            return Vec::new();
        }
        let mut values = match &self.v {
            Value::List(items) => items.clone(),
            Value::Scalar(s) if s.is_empty() => Vec::new(),
            Value::Scalar(s) => vec![s.clone()],
        };
        if !nested && LAUNCHER_LISTS.contains(&key) {
            for v in &mut values {
                *v = normalize_launcher(v);
            }
        }
        if self.list && self.set {
            values.sort();
        }
        if !nested
            && let [only] = values.as_slice()
            && KNOWN_DEFAULTS.contains(&(key, only.as_str()))
        {
            values.clear();
        }
        values
    }
}

/// The typed `[General]` map of one widget; also the shape of one `DESIRED` entry.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Config {
    pub keys: Vec<String>,
    pub vals: BTreeMap<String, Entry>,
}

/// What every participant should look like, by logical widget key `type#n` (widget plugin id plus
/// instance ordinal, see `WidgetResult::logical_key`; `sync.js` also accepts a bare plugin id as a
/// fallback for every instance, which the app never produces).
pub type Desired = BTreeMap<String, Config>;

impl Config {
    /// Canonical comparison form, see [`Canon`].
    pub fn canon(&self) -> Canon {
        let map = self
            .vals
            .iter()
            .filter_map(|(key, entry)| {
                let values = entry.canon_values(key);
                (!values.is_empty()).then(|| (key.clone(), values))
            })
            .collect();
        Canon(map)
    }
}

/// Canonical comparison form of a config: key to list of strings, keys sorted, empty values
/// omitted, scalar and one-element list equal, set-lists sorted, launchers normalised.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Canon(pub BTreeMap<String, Vec<String>>);

impl Canon {
    /// Deterministic fingerprint: compact JSON with sorted keys (same bytes as `fpOf` in `sync.js`).
    pub fn fp(&self) -> String {
        // Serialising a string-keyed map of string lists cannot fail.
        serde_json::to_string(&self.0).unwrap_or_default()
    }
}

/// Canonical form of one launcher entry, used only for comparison:
///
/// 1. an optional activity prefix `[uuid,uuid]\n` stays, with the uuids sorted;
/// 2. an `iconData` query parameter is dropped (other parameters stay);
/// 3. `file:///.../applications/.../X.desktop` becomes `applications:X.desktop`;
/// 4. everything else (`preferred://...`, `applications:...`) is kept verbatim.
pub fn normalize_launcher(s: &str) -> String {
    let (prefix, body) = split_activity_prefix(s);
    let body = strip_icon_data(body);
    let body = desktop_file_url_to_applications(&body).unwrap_or(body);
    prefix + &body
}

/// Splits `[a,b]\nrest` into the prefix with sorted ids (`[a,b]\n`) and `rest`.
fn split_activity_prefix(s: &str) -> (String, &str) {
    if let Some(close) = s.find(']')
        && s.starts_with('[')
        && let Some(body) = s[close + 1..].strip_prefix('\n')
    {
        let inner = &s[1..close];
        let mut ids: Vec<&str> = if inner.is_empty() {
            Vec::new()
        } else {
            inner.split(',').map(str::trim).collect()
        };
        ids.sort_unstable();
        return (format!("[{}]\n", ids.join(",")), body);
    }
    (String::new(), s)
}

/// Removes the `iconData` parameter from the query; drops the `?` if nothing else is left.
fn strip_icon_data(body: &str) -> String {
    let Some((path, query)) = body.split_once('?') else {
        return body.to_string();
    };
    let kept: Vec<&str> = query
        .split('&')
        .filter(|p| *p != "iconData" && !p.starts_with("iconData="))
        .collect();
    if kept.is_empty() {
        path.to_string()
    } else {
        format!("{path}?{}", kept.join("&"))
    }
}

/// `file:///.../applications/.../X.desktop` to `applications:X.desktop`.
fn desktop_file_url_to_applications(body: &str) -> Option<String> {
    let path = body.strip_prefix("file:///")?;
    let (dir, name) = path.rsplit_once('/').unwrap_or(("", path));
    // `applications` must be a whole directory component
    let in_applications = dir.split('/').any(|part| part == "applications");
    if in_applications && name.len() > ".desktop".len() && name.ends_with(".desktop") {
        Some(format!("applications:{name}"))
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn list(set: bool, items: &[&str]) -> Entry {
        Entry {
            list: true,
            set,
            v: Value::List(items.iter().map(|s| s.to_string()).collect()),
        }
    }

    fn scalar(s: &str) -> Entry {
        Entry {
            list: false,
            set: false,
            v: Value::Scalar(s.to_string()),
        }
    }

    fn config(entries: Vec<(&str, Entry)>) -> Config {
        Config {
            keys: entries.iter().map(|(k, _)| k.to_string()).collect(),
            vals: entries
                .into_iter()
                .map(|(k, e)| (k.to_string(), e))
                .collect(),
        }
    }

    #[test]
    fn empty_values_are_omitted() {
        let c = config(vec![
            ("a", scalar("")),
            ("b", list(true, &[])),
            ("c", scalar("x")),
        ]);
        let canon = c.canon();
        assert_eq!(canon.0.len(), 1);
        assert_eq!(canon.0["c"], ["x"]);
        assert_eq!(canon.fp(), r#"{"c":["x"]}"#);
        assert_eq!(Config::default().canon().fp(), "{}");
    }

    #[test]
    fn scalar_equals_one_element_list() {
        let a = config(vec![("k", scalar("v"))]).canon();
        let b = config(vec![("k", list(false, &["v"]))]).canon();
        assert_eq!(a, b);
        assert_eq!(a.fp(), b.fp());
    }

    #[test]
    fn sets_are_sorted_ordered_lists_keep_order() {
        let set = config(vec![("extraItems", list(true, &["b", "a"]))]).canon();
        assert_eq!(set.0["extraItems"], ["a", "b"]);
        let ordered = config(vec![("other", list(false, &["b", "a"]))]).canon();
        assert_eq!(ordered.0["other"], ["b", "a"]);
    }

    #[test]
    fn known_defaults_equal_a_missing_key() {
        let explicit = config(vec![
            ("showOnlyMinimized", scalar("false")),
            ("separateLaunchers", list(false, &["true"])),
            ("sortingStrategy", scalar("1")),
            ("other", scalar("1")),
        ])
        .canon();
        let missing = config(vec![("other", scalar("1"))]).canon();
        assert_eq!(explicit, missing);
        assert_eq!(explicit.fp(), r#"{"other":["1"]}"#);
        // only the default value counts, and only for the listed keys
        let c = config(vec![
            ("showOnlyMinimized", scalar("true")),
            ("separateLaunchers", scalar("false")),
            ("sortingStrategy", scalar("0")),
            ("maxStripes", scalar("false")),
        ])
        .canon();
        assert_eq!(c.0.len(), 4);
        assert_ne!(c, Config::default().canon());
    }

    #[test]
    fn ignored_keys_do_not_count() {
        let with = config(vec![
            ("favoritesPortedToKAstats", scalar("true")),
            ("icon", scalar("steam")),
        ])
        .canon();
        let without = config(vec![("icon", scalar("steam"))]).canon();
        assert_eq!(with, without);
        assert_eq!(with.fp(), r#"{"icon":["steam"]}"#);
        assert_eq!(
            config(vec![("favoritesPortedToKAstats", scalar("true"))]).canon(),
            Config::default().canon()
        );
    }

    #[test]
    fn system_favorites_keep_their_order() {
        // the script marks the key as an ordered list (set: false), so the canon keeps the order
        let a = config(vec![(
            "systemFavorites",
            list(false, &["suspend", "reboot"]),
        )])
        .canon();
        let b = config(vec![(
            "systemFavorites",
            list(false, &["reboot", "suspend"]),
        )])
        .canon();
        assert_ne!(a, b);
        assert_eq!(a.0["systemFavorites"], ["suspend", "reboot"]);
    }

    #[test]
    fn fp_is_sorted_compact_json() {
        let c = config(vec![("z", scalar("1")), ("a", list(false, &["x", "y"]))]);
        assert_eq!(c.canon().fp(), r#"{"a":["x","y"],"z":["1"]}"#);
    }

    #[test]
    fn launcher_normalisation_rules() {
        let n = normalize_launcher;
        assert_eq!(n("applications:a.desktop"), "applications:a.desktop");
        assert_eq!(n("preferred://browser"), "preferred://browser");
        assert_eq!(
            n("file:///usr/share/applications/org.kde.konsole.desktop"),
            "applications:org.kde.konsole.desktop"
        );
        assert_eq!(
            n("file:///home/u/.local/share/applications/sub/x.desktop"),
            "applications:x.desktop"
        );
        assert_eq!(
            n("file:///home/u/other/x.desktop"),
            "file:///home/u/other/x.desktop"
        );
        assert_eq!(
            n("applications:a.desktop?iconData=ZZZ"),
            "applications:a.desktop"
        );
        assert_eq!(
            n("applications:a.desktop?x=1&iconData=ZZZ&y=2"),
            "applications:a.desktop?x=1&y=2"
        );
        assert_eq!(
            n("[b,a]\napplications:a.desktop"),
            "[a,b]\napplications:a.desktop"
        );
        assert_eq!(
            n("[b, a]\nfile:///usr/share/applications/k.desktop?iconData=Q"),
            "[a,b]\napplications:k.desktop"
        );
        assert_eq!(n("[]\nx"), "[]\nx");
        // a bracket without the newline is not an activity prefix
        assert_eq!(n("[b,a] x"), "[b,a] x");
    }

    #[test]
    fn launcher_normalisation_only_applies_to_launcher_keys() {
        let c = config(vec![
            (
                "launchers",
                list(false, &["applications:a.desktop?iconData=1"]),
            ),
            ("other", list(false, &["applications:a.desktop?iconData=1"])),
        ]);
        let canon = c.canon();
        assert_eq!(canon.0["launchers"], ["applications:a.desktop"]);
        assert_eq!(canon.0["other"], ["applications:a.desktop?iconData=1"]);
    }

    #[test]
    fn nested_keys_are_plain_scalars() {
        let c = config(vec![
            ("Appearance|chartFace", scalar("org.kde.ksysguard.textonly")),
            ("Appearance|title", scalar("")),
            (
                "Sensors|highPrioritySensorIds",
                scalar(r#"["cpu/all/usage","cpu/all/averageTemperature"]"#),
            ),
            ("SensorColors|cpu/all/usage", scalar("61,174,233")),
            (
                "org.kde.ksysguard.textonly/General|groupByTotal",
                scalar("true"),
            ),
            ("|someRootKey", scalar("1")),
        ]);
        let canon = c.canon();
        // empty string == missing, a comma is no list, the JSON string stays untouched
        assert_eq!(canon.0.len(), 5);
        assert!(!canon.0.contains_key("Appearance|title"));
        assert_eq!(
            canon.0["Sensors|highPrioritySensorIds"],
            [r#"["cpu/all/usage","cpu/all/averageTemperature"]"#]
        );
        assert_eq!(canon.0["SensorColors|cpu/all/usage"], ["61,174,233"]);
        assert_eq!(
            canon.fp(),
            r#"{"Appearance|chartFace":["org.kde.ksysguard.textonly"],"SensorColors|cpu/all/usage":["61,174,233"],"Sensors|highPrioritySensorIds":["[\"cpu/all/usage\",\"cpu/all/averageTemperature\"]"],"org.kde.ksysguard.textonly/General|groupByTotal":["true"],"|someRootKey":["1"]}"#
        );
    }

    #[test]
    fn key_tables_never_apply_to_nested_keys() {
        // the same names as the table keys, but inside a group: plain scalars
        let c = config(vec![
            (
                "Appearance|launchers",
                scalar("applications:a.desktop?iconData=1"),
            ),
            ("Appearance|showOnlyMinimized", scalar("false")),
            ("Appearance|sortingStrategy", scalar("1")),
            ("Appearance|favoritesPortedToKAstats", scalar("true")),
            ("Appearance|extraItems", list(true, &["b", "a"])),
            ("|launchers", scalar("[b,a]\nx")),
        ]);
        let canon = c.canon();
        assert_eq!(canon.0.len(), 6);
        assert_eq!(
            canon.0["Appearance|launchers"],
            ["applications:a.desktop?iconData=1"]
        );
        assert_eq!(canon.0["Appearance|showOnlyMinimized"], ["false"]);
        assert_eq!(canon.0["Appearance|sortingStrategy"], ["1"]);
        assert_eq!(canon.0["Appearance|favoritesPortedToKAstats"], ["true"]);
        assert_eq!(canon.0["|launchers"], ["[b,a]\nx"]);
        // the table keys without a group still behave as before
        let plain = config(vec![("showOnlyMinimized", scalar("false"))]).canon();
        assert!(plain.0.is_empty());
    }

    #[test]
    fn nested_key_detection() {
        assert!(is_nested_key("Appearance|chartFace"));
        assert!(is_nested_key("|popupWidth"));
        assert!(is_nested_key("FaceGrid/Appearance|chartFace"));
        assert!(!is_nested_key("launchers"));
        assert!(!is_nested_key("SensorColors"));
    }

    #[test]
    fn desired_shape_matches_the_script_input() {
        let mut desired = Desired::new();
        desired.insert(
            "org.kde.plasma.systemtray".into(),
            config(vec![("extraItems", list(true, &["a"])), ("s", scalar("1"))]),
        );
        let json = serde_json::to_string(&desired).expect("serialises");
        assert_eq!(
            json,
            r#"{"org.kde.plasma.systemtray":{"keys":["extraItems","s"],"vals":{"extraItems":{"list":true,"set":true,"v":["a"]},"s":{"list":false,"set":false,"v":"1"}}}}"#
        );
        let back: Desired = serde_json::from_str(&json).expect("round trip");
        assert_eq!(back, desired);
    }
}
