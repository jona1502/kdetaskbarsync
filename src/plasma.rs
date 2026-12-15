//! Plasma D-Bus access: runs scripts via `evaluateScript` and parses the JSON result.

use std::collections::BTreeMap;
use std::error::Error as StdError;
use std::fmt;

use serde::{Deserialize, Serialize};
use zbus::blocking::Connection;

use crate::config::{Canon, Config, Desired};

const SERVICE: &str = "org.kde.plasmashell";
const PATH: &str = "/PlasmaShell";
const INTERFACE: &str = "org.kde.PlasmaShell";

/// The script, embedded at build time. It expects a `var MODE = "...";` line in front.
const SYNC_JS: &str = include_str!("sync.js");

/// Everything that can go wrong when talking to plasmashell.
#[derive(Debug)]
pub enum PlasmaError {
    /// Could not connect to the session bus (or another transport-level failure).
    Connection(zbus::Error),
    /// The session bus is reachable but `org.kde.plasmashell` is not running (yet).
    NotRunning,
    /// plasmashell rejected or failed the script (D-Bus error `Failed`); carries its message.
    Script(String),
    /// The script ran but its output was not the expected JSON.
    Parse(serde_json::Error),
}

impl PlasmaError {
    /// True if retrying later may help (plasmashell not up yet or bus hiccup).
    pub fn is_retryable(&self) -> bool {
        matches!(self, Self::NotRunning | Self::Connection(_))
    }

    /// Classifies a D-Bus error returned by the `evaluateScript` call.
    fn from_call(err: zbus::Error) -> Self {
        use zbus::fdo::Error as Fdo;
        const FDO_PREFIX: &str = "org.freedesktop.DBus.Error.";
        match &err {
            zbus::Error::FDO(fdo) => match fdo.as_ref() {
                Fdo::ServiceUnknown(_) | Fdo::NameHasNoOwner(_) => Self::NotRunning,
                Fdo::Failed(msg) => Self::Script(msg.clone()),
                _ => Self::Connection(err),
            },
            zbus::Error::MethodError(name, detail, _) => {
                let msg = detail.clone().unwrap_or_default();
                match name.as_str().strip_prefix(FDO_PREFIX) {
                    Some("ServiceUnknown" | "NameHasNoOwner") => Self::NotRunning,
                    Some("Failed") => Self::Script(msg),
                    _ => Self::Connection(err),
                }
            }
            _ => Self::Connection(err),
        }
    }
}

impl fmt::Display for PlasmaError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Connection(e) => write!(f, "D-Bus connection failed: {e}"),
            Self::NotRunning => write!(f, "plasmashell is not running"),
            Self::Script(msg) => write!(f, "plasma script failed: {msg}"),
            Self::Parse(e) => write!(f, "could not parse script output: {e}"),
        }
    }
}

impl StdError for PlasmaError {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        match self {
            Self::Connection(e) => Some(e),
            Self::Parse(e) => Some(e),
            Self::NotRunning | Self::Script(_) => None,
        }
    }
}

impl From<serde_json::Error> for PlasmaError {
    fn from(e: serde_json::Error) -> Self {
        Self::Parse(e)
    }
}

/// Script mode; selects what `sync.js` does and is what the caller prepends as `var MODE`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    /// Read only: report which widgets differ from the master.
    Status,
    /// Write differing values to the other panels.
    Sync,
    /// Read only and lean: just the fingerprint of every participant widget (for polling).
    Fp,
}

/// Outcome for one widget type on one panel.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    /// This is the master widget the others are compared against.
    Master,
    /// Identical to the master.
    InSync,
    /// Differs from the master.
    Differs,
    /// The panel has no widget of this type (nothing is added).
    Missing,
    /// Reading or writing this widget threw in the script.
    Error,
    /// Script ran with a desired state that has no entry for this widget type.
    NoBaseline,
}

impl Mode {
    fn as_str(self) -> &'static str {
        match self {
            Self::Status => "status",
            Self::Sync => "sync",
            Self::Fp => "fp",
        }
    }
}

/// Optional input lines of the script besides `MODE` (see the header of `sync.js`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScriptInput {
    /// `var DESIRED`: the config every participant of a widget type must get. Without it the
    /// script uses the legacy master (the primary panel) as baseline.
    pub desired: Option<Desired>,
    /// `var EXPECT`: widget id to fingerprint; a widget that no longer has this fp is not written
    /// and comes back with `stale: true`.
    pub expect: Option<BTreeMap<u32, String>>,
    /// `var TARGETS`: panel ids the script may write to; `Some(vec![])` forbids all writes.
    pub targets: Option<Vec<u32>>,
    /// `var ADD`: widgets to create before the normal writes (sync mode only). Their config
    /// comes from `desired[key]`, so `desired` must carry every `AddRequest::key`.
    pub add: Option<Vec<AddRequest>>,
    /// `var REMOVE`: widgets to remove before everything else (sync mode only). The script
    /// refuses the primary panel and anything that does not match its key.
    pub remove: Option<Vec<RemoveRequest>>,
}

/// One widget the script is asked to create (an entry of `var ADD`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AddRequest {
    /// The panel that gets the widget.
    pub panel: u32,
    /// Plasma applet plugin id; the script only creates the types of its `ADD_TYPES`.
    #[serde(rename = "type")]
    pub widget_type: String,
    /// Instance ordinal the new widget must get: the number of widgets of the type the panel
    /// has, so the requests of a panel are listed in ascending order.
    pub instance: u32,
    /// Logical key `type#instance`: the `desired` entry the widget is configured from.
    pub key: String,
    /// The panel whose layout is the model: the new widget goes behind the same neighbour.
    pub from: u32,
}

/// One widget the script is asked to remove (an entry of `var REMOVE`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RemoveRequest {
    /// The panel the widget is on (never the primary panel).
    pub panel: u32,
    pub widget: u32,
    /// Logical key `type#instance` the widget has on its panel; the script checks type and
    /// instance ordinal against the widget before it removes anything.
    pub key: String,
}

/// Serialises `value` as a JS literal that is safe to embed in a script: valid JSON, with the
/// characters that JS treats differently from JSON escaped (U+2028/U+2029 are line terminators
/// before ES2019) and `</` broken up defensively.
fn js_literal<T: serde::Serialize>(value: &T) -> Result<String, serde_json::Error> {
    let json = serde_json::to_string(value)?;
    Ok(json
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029")
        .replace("</", "<\\/"))
}

/// Last prelude line: also watch the nested widget types (systemmonitor). Safe because the
/// planner and `DESIRED` are keyed by logical key `type#n`, so instances are never equalised.
const WATCH_NESTED_LINE: &str = "var WATCH_NESTED = true;\n";

/// Builds the full script: the `var MODE` line, the optional `DESIRED`/`EXPECT`/`TARGETS`/`ADD`/`REMOVE`
/// lines (one line each), `var WATCH_NESTED = true;`, then `sync.js`.
fn build_script(mode: Mode, input: &ScriptInput) -> Result<String, serde_json::Error> {
    let mut script = format!("var MODE = \"{}\";\n", mode.as_str());
    if let Some(desired) = &input.desired {
        script.push_str(&format!("var DESIRED = {};\n", js_literal(desired)?));
    }
    if let Some(expect) = &input.expect {
        script.push_str(&format!("var EXPECT = {};\n", js_literal(expect)?));
    }
    if let Some(targets) = &input.targets {
        script.push_str(&format!("var TARGETS = {};\n", js_literal(targets)?));
    }
    if let Some(add) = &input.add {
        script.push_str(&format!("var ADD = {};\n", js_literal(add)?));
    }
    if let Some(remove) = &input.remove {
        script.push_str(&format!("var REMOVE = {};\n", js_literal(remove)?));
    }
    script.push_str(WATCH_NESTED_LINE);
    script.push_str(SYNC_JS);
    Ok(script)
}

/// The panel all other panels are synced from.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Master {
    pub panel: u32,
    pub screen: i32,
    /// Number of panels found on screen 0 (the first with a watched widget wins).
    pub candidates: u32,
}

/// The panel whose config the other panels follow: the first panel on screen 0 that has a
/// watched widget. `None` in [`Report`] if there is no such panel.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Primary {
    pub panel: u32,
    pub screen: i32,
}

/// One entry of `results`: a widget type on a panel.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WidgetResult {
    pub panel: u32,
    pub screen: i32,
    /// Plasma applet plugin id, e.g. `org.kde.plasma.icontasks`.
    #[serde(rename = "type")]
    pub widget_type: String,
    /// Widget id; `None` for `missing`.
    pub widget: Option<u32>,
    /// 0-based position among the widgets of the same type on the panel (by layout position); absent in older outputs.
    #[serde(default)]
    pub instance: Option<u32>,
    pub status: Status,
    /// Keys written by this run (sync mode only).
    #[serde(default)]
    pub changed_keys: Vec<String>,
    /// Keys that differ from the master.
    #[serde(default)]
    pub diff_keys: Option<Vec<String>>,
    /// Re-read after writing: true if the widget now matches the master (sync mode only).
    #[serde(default)]
    pub verified_in_sync: Option<bool>,
    /// Written keys whose lists differed only in order (applied live by the script).
    #[serde(default)]
    pub reorder_only_keys: Option<Vec<String>>,
    /// Keys that differ but cannot be written (master lacks a scalar the target has).
    #[serde(default)]
    pub unresolved_keys: Option<Vec<String>>,
    /// Nested keys that had to be rewritten after the first write (e.g. `Appearance|chartFace`,
    /// which a write to `FaceGrid/Appearance|chartFace` overwrites); only for nested widget types.
    #[serde(default)]
    pub repaired_keys: Option<Vec<String>>,
    /// Script exception text for `error`.
    #[serde(default)]
    pub error: Option<String>,
    /// Typed `[General]` config as read at the end of the run (absent for `missing`/`error`).
    #[serde(default)]
    pub config: Option<Config>,
    /// Canonical comparison form of `config`, computed by the script.
    #[serde(default)]
    pub canon: Option<Canon>,
    /// Fingerprint of `canon`; what a later compare-and-swap write expects.
    #[serde(default)]
    pub fp: Option<String>,
    /// The write was skipped because the widget no longer matched its `EXPECT` fingerprint.
    #[serde(default)]
    pub stale: bool,
    /// The widget differs but its panel is not in `TARGETS`, so it was not written.
    #[serde(default)]
    pub not_targeted: bool,
}

/// Outcome of one `ADD` entry (sync mode): `added` of the [`Report`].
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Added {
    pub panel: u32,
    /// Logical key `type#n` that was requested.
    pub key: String,
    /// Id of the new widget, also when a later step failed (it must not be orphaned); `None`
    /// if nothing was created.
    #[serde(default)]
    pub widget: Option<u32>,
    /// Layout position of the new widget after positioning.
    #[serde(default)]
    pub index: Option<i32>,
    /// How it was placed: `anchor` (behind the model's neighbour), `taskmanager` (fallback) or
    /// `end` (left where plasma put it).
    #[serde(default)]
    pub positioned: Option<String>,
    /// Nested keys that had to be rewritten (see [`WidgetResult::repaired_keys`]).
    #[serde(default)]
    pub repaired_keys: Option<Vec<String>>,
    /// The new widget was re-read and matches the desired config.
    #[serde(default)]
    pub verified_in_sync: Option<bool>,
    /// Why the entry was refused or what failed.
    #[serde(default)]
    pub error: Option<String>,
}

/// Outcome of one `REMOVE` entry (sync mode): `removed` of the [`Report`]. The layout is not
/// verified by the script (right after `remove()` the panel's order is stale): the caller
/// looks at a later status.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Removed {
    pub panel: u32,
    /// Logical key `type#n` that was requested.
    pub key: String,
    /// The widget that was asked for (also when the entry was refused).
    #[serde(default)]
    pub widget: Option<u32>,
    /// Why the entry was refused or what failed; `None` means `remove()` was called.
    #[serde(default)]
    pub error: Option<String>,
}

/// One entry of an [`FpReport`]: a participant widget and its fingerprint.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct FpEntry {
    pub panel: u32,
    pub screen: i32,
    /// Plasma applet plugin id, e.g. `org.kde.plasma.icontasks`.
    #[serde(rename = "type")]
    pub widget_type: String,
    pub widget: u32,
    /// 0-based position among the widgets of the same type on the panel (by layout position); absent in older outputs.
    #[serde(default)]
    pub instance: Option<u32>,
    /// Same value as the `fp` of a status result of this widget.
    pub fp: String,
}

/// Parsed output of `sync.js` in [`Mode::Fp`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct FpReport {
    #[serde(default)]
    pub results: Vec<FpEntry>,
    /// Widgets the script could not read (they are missing from `results`).
    #[serde(default)]
    pub errors: Vec<String>,
}

/// Logical widget key `type#n`: the type plus the instance ordinal (a missing ordinal counts as 0).
fn logical_key_of(widget_type: &str, instance: Option<u32>) -> String {
    format!("{widget_type}#{}", instance.unwrap_or(0))
}

/// Splits a logical key `type#n` into the widget plugin id and the ordinal; a key without a
/// valid `#n` suffix is a bare type (ordinal 0).
pub fn split_logical_key(key: &str) -> (&str, u32) {
    match key.rsplit_once('#') {
        Some((ty, n)) => match n.parse() {
            Ok(n) => (ty, n),
            Err(_) => (key, 0),
        },
        None => (key, 0),
    }
}

impl FpEntry {
    /// Logical key `type#n`, see [`logical_key_of`].
    pub fn logical_key(&self) -> String {
        logical_key_of(&self.widget_type, self.instance)
    }
}

impl FpReport {
    /// Parses the JSON printed by `sync.js` (surrounding whitespace is fine).
    pub fn parse(json: &str) -> Result<Self, PlasmaError> {
        Ok(serde_json::from_str(json.trim())?)
    }
}

/// A panel the script did not look at.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Skipped {
    pub panel: u32,
    pub screen: i32,
    pub reason: String,
}

/// Parsed output of `sync.js`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Report {
    pub mode: Mode,
    /// plasmashell version.
    pub plasma: String,
    /// Legacy reference panel; `None` if there is no panel on screen 0.
    pub master: Option<Master>,
    /// First screen-0 panel with a watched widget; `None` if there is none.
    #[serde(default)]
    pub primary: Option<Primary>,
    #[serde(default)]
    pub results: Vec<WidgetResult>,
    #[serde(default)]
    pub skipped: Vec<Skipped>,
    #[serde(default)]
    pub errors: Vec<String>,
    /// Outcome of every `ADD` entry, in request order (sync mode with `ADD` only).
    #[serde(default)]
    pub added: Vec<Added>,
    /// Outcome of every `REMOVE` entry, in request order (sync mode with `REMOVE` only).
    #[serde(default)]
    pub removed: Vec<Removed>,
}

impl Report {
    /// Parses the JSON printed by `sync.js` (surrounding whitespace is fine).
    pub fn parse(json: &str) -> Result<Self, PlasmaError> {
        Ok(serde_json::from_str(json.trim())?)
    }
}

/// Widget plugin ids that make up the "taskbar" column (either task manager flavour).
pub const TASKBAR_TYPES: [&str; 2] = ["org.kde.plasma.icontasks", "org.kde.plasma.taskmanager"];
const TRAY_TYPE: &str = "org.kde.plasma.systemtray";
/// Widget plugin id of the "monitor" column (all instances on a panel are summarised).
pub const MONITOR_TYPE: &str = "org.kde.plasma.systemmonitor";
/// Widget plugin ids that make up the "launcher" column (the start menu button, any flavour).
const LAUNCHER_TYPES: [&str; 3] = [
    "org.kde.plasma.kickoff",
    "org.kde.plasma.kicker",
    "org.kde.plasma.kickerdash",
];

/// One row of the UI table: a panel with the state of its taskbar, tray and launcher widgets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PanelRow<'a> {
    pub panel: u32,
    pub screen: i32,
    pub is_master: bool,
    /// Task manager result, `None` if the master has no such widget type.
    pub taskbar: Option<&'a WidgetResult>,
    /// System tray result, `None` if the master has no such widget type.
    pub tray: Option<&'a WidgetResult>,
    /// Application launcher result, `None` if the master has no such widget type.
    pub launcher: Option<&'a WidgetResult>,
    /// All system monitor results of the panel (every instance, `missing` ones included).
    pub monitors: Vec<&'a WidgetResult>,
}

impl WidgetResult {
    /// Logical key `type#n`, see [`logical_key_of`].
    pub fn logical_key(&self) -> String {
        logical_key_of(&self.widget_type, self.instance)
    }

    /// True if a sync run would write something for this widget.
    pub fn needs_sync(&self) -> bool {
        if self.status != Status::Differs {
            return false;
        }
        let unresolved = self.unresolved_keys.as_deref().unwrap_or_default();
        match &self.diff_keys {
            Some(keys) => keys.iter().any(|k| !unresolved.contains(k)),
            None => true,
        }
    }

    fn is_taskbar(&self) -> bool {
        TASKBAR_TYPES.contains(&self.widget_type.as_str())
    }

    fn is_tray(&self) -> bool {
        self.widget_type == TRAY_TYPE
    }

    fn is_launcher(&self) -> bool {
        LAUNCHER_TYPES.contains(&self.widget_type.as_str())
    }
}

impl Report {
    /// The legacy master's config per widget type (first widget of each type): the desired
    /// state that makes every panel equal to the master. Empty if the report carries no
    /// configs, which makes the script compare and write nothing.
    #[cfg(test)]
    pub fn desired_from_master(&self) -> Desired {
        let mut desired = Desired::new();
        for w in self.results.iter().filter(|w| w.status == Status::Master) {
            if let Some(config) = &w.config {
                desired
                    .entry(w.widget_type.clone())
                    .or_insert_with(|| config.clone());
            }
        }
        desired
    }

    /// True if every compared widget matches the master (`missing` widgets are ignored,
    /// they cannot be fixed by syncing) and the script reported no errors.
    pub fn is_all_in_sync(&self) -> bool {
        self.errors.is_empty()
            && self
                .results
                .iter()
                .all(|w| !matches!(w.status, Status::Differs | Status::Error))
    }

    /// True if a sync run would change at least one widget.
    pub fn needs_sync(&self) -> bool {
        self.results.iter().any(WidgetResult::needs_sync)
    }

    /// Results grouped per panel (in script order: master first, then by screen and id).
    pub fn panel_rows(&self) -> Vec<PanelRow<'_>> {
        let mut rows: Vec<PanelRow<'_>> = Vec::new();
        for w in &self.results {
            let idx = match rows.iter().position(|r| r.panel == w.panel) {
                Some(i) => i,
                None => {
                    rows.push(PanelRow {
                        panel: w.panel,
                        screen: w.screen,
                        is_master: self.master.as_ref().is_some_and(|m| m.panel == w.panel),
                        taskbar: None,
                        tray: None,
                        launcher: None,
                        monitors: Vec::new(),
                    });
                    rows.len() - 1
                }
            };
            let row = &mut rows[idx];
            if w.is_taskbar() {
                row.taskbar = Some(w);
            } else if w.is_tray() {
                row.tray = Some(w);
            } else if w.widget_type == MONITOR_TYPE {
                row.monitors.push(w);
            } else if w.is_launcher() {
                // A panel may be listed as "missing" for a flavour that another panel uses
                // while it carries a different one: a real widget wins over that entry.
                let placeholder = w.status == Status::Missing;
                if !placeholder || row.launcher.is_none() {
                    row.launcher = Some(w);
                }
            }
        }
        rows
    }
}

/// What the app core needs from plasmashell. [`Plasma`] is the real implementation;
/// tests substitute a fake with canned reports.
pub trait PlasmaApi {
    /// Runs the script in `mode` with the optional `input` lines.
    fn run(&self, mode: Mode, input: &ScriptInput) -> Result<Report, PlasmaError>;

    /// Read-only: compares all panels against the master (or `input.desired`).
    fn status_with(&self, input: &ScriptInput) -> Result<Report, PlasmaError> {
        self.run(Mode::Status, input)
    }

    /// Writes differing values to the participants.
    fn sync_with(&self, input: &ScriptInput) -> Result<Report, PlasmaError> {
        self.run(Mode::Sync, input)
    }

    /// [`status_with`](Self::status_with) without input: legacy master baseline.
    #[allow(dead_code)] // convenience for the live tests
    fn status(&self) -> Result<Report, PlasmaError> {
        self.status_with(&ScriptInput::default())
    }

    /// [`sync_with`](Self::sync_with) without input: legacy master baseline.
    #[allow(dead_code)] // convenience for callers that always sync against the legacy master
    fn sync(&self) -> Result<Report, PlasmaError> {
        self.sync_with(&ScriptInput::default())
    }

    /// Read-only and cheap: the fingerprint of every participant widget. Used to notice
    /// changes without paying for a full status.
    fn fingerprints(&self) -> Result<FpReport, PlasmaError>;
}

/// Client for plasmashell's scripting interface; holds one session-bus connection.
pub struct Plasma {
    conn: Connection,
}

impl Plasma {
    /// Connects to the session bus. Does not require plasmashell to be running yet.
    pub fn connect() -> Result<Self, PlasmaError> {
        let conn = Connection::session().map_err(PlasmaError::Connection)?;
        Ok(Self { conn })
    }
}

impl Plasma {
    /// Runs the script and returns what it printed.
    fn evaluate(&self, mode: Mode, input: &ScriptInput) -> Result<String, PlasmaError> {
        let script = build_script(mode, input)?;
        let reply = self
            .conn
            .call_method(
                Some(SERVICE),
                PATH,
                Some(INTERFACE),
                "evaluateScript",
                &(script.as_str(),),
            )
            .map_err(PlasmaError::from_call)?;
        reply.body().deserialize().map_err(PlasmaError::Connection)
    }
}

impl PlasmaApi for Plasma {
    fn run(&self, mode: Mode, input: &ScriptInput) -> Result<Report, PlasmaError> {
        let output = self.evaluate(mode, input)?;
        let report = Report::parse(&output)?;
        if report.master.is_none() {
            // Until the planner handles a missing primary itself, this stays the "not ready yet"
            // error the script used to throw.
            return Err(PlasmaError::Script("no panel on screen 0 (primary)".into()));
        }
        Ok(report)
    }

    fn fingerprints(&self) -> Result<FpReport, PlasmaError> {
        FpReport::parse(&self.evaluate(Mode::Fp, &ScriptInput::default())?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIVE: &str = include_str!("../tests/fixtures/status_live.json");
    const MIXED: &str = include_str!("../tests/fixtures/sync_mixed.json");
    const MINIMAL: &str = include_str!("../tests/fixtures/status_minimal.json");
    /// Output of `scripts/status.sh` from a live session (script v2: config, canon, fp, primary).
    const LIVE_V2: &str = include_str!("../tests/fixtures/status_v2_live.json");
    /// Output of `scripts/mock_eval.js` on `mock_scenario.json`: covers launcher normalisation.
    const SYNTHETIC_V2: &str = include_str!("../tests/fixtures/status_v2_synthetic.json");
    /// Output of `scripts/mock_eval.js` with `WATCH_NESTED` on `mock_nested_scenario.json`: systemmonitor widgets with nested keys.
    const NESTED_V2: &str = include_str!("../tests/fixtures/status_v2_nested.json");

    fn find<'a>(r: &'a Report, panel: u32, ty: &str) -> &'a WidgetResult {
        r.results
            .iter()
            .find(|w| w.panel == panel && w.widget_type.ends_with(ty))
            .expect("result present in fixture")
    }

    /// The Rust canonicalisation must reproduce what the script computed for every widget.
    fn assert_canon_parity(json: &str) -> usize {
        let r = Report::parse(json).expect("v2 fixture parses");
        let mut checked = 0;
        for w in &r.results {
            let (Some(config), Some(canon), Some(fp)) = (&w.config, &w.canon, &w.fp) else {
                assert!(w.config.is_none() && w.canon.is_none() && w.fp.is_none());
                continue;
            };
            assert_eq!(
                &config.canon(),
                canon,
                "canon of panel {} {}",
                w.panel,
                w.widget_type
            );
            assert_eq!(
                &config.canon().fp(),
                fp,
                "fp of panel {} {}",
                w.panel,
                w.widget_type
            );
            checked += 1;
        }
        checked
    }

    #[test]
    fn canon_and_fp_match_the_script_on_live_output() {
        assert!(assert_canon_parity(LIVE_V2) >= 3);
        let r = Report::parse(LIVE_V2).expect("parses");
        assert_eq!(
            r.primary.as_ref().map(|p| (p.panel, p.screen)),
            Some((179, 0))
        );
    }

    #[test]
    fn canon_and_fp_match_the_script_on_synthetic_output() {
        assert_eq!(assert_canon_parity(SYNTHETIC_V2), 7);
        let r = Report::parse(SYNTHETIC_V2).expect("parses");
        // Panel 20 spells its launchers differently (file://, prefix order, no iconData) but equals panel 10
        let fp = |panel: u32, ty: &str| find(&r, panel, ty).fp.clone();
        assert_ne!(fp(10, "icontasks"), None);
        assert_eq!(fp(10, "icontasks"), fp(20, "icontasks"));
        assert_ne!(fp(10, "icontasks"), fp(30, "icontasks"));
        assert!(find(&r, 30, "systemtray").fp.is_none());
        // Launchers: the migration flag is not part of the fingerprint, the list keeps its order
        let kick = find(&r, 10, "kickoff");
        let fp = kick.fp.as_deref().expect("fp");
        assert!(!fp.contains("favoritesPortedToKAstats"));
        assert!(fp.contains(r#""systemFavorites":["suspend","hibernate","reboot","shutdown"]"#));
        assert_ne!(find(&r, 20, "kickoff").fp.as_deref(), Some(fp));
        // the status table groups them into the launcher column
        let rows = r.panel_rows();
        assert_eq!(
            rows[0].launcher.map(|w| w.widget_type.as_str()),
            Some("org.kde.plasma.kickoff")
        );
    }

    #[test]
    fn nested_systemmonitor_results_parse_and_keep_canon_parity() {
        // the launcher/default/ignored tables must not hit nested keys named like table keys (widget 14)
        assert_eq!(assert_canon_parity(NESTED_V2), 6);
        let r = Report::parse(NESTED_V2).expect("parses");
        let sm = |id: u32| {
            r.results
                .iter()
                .find(|w| w.widget == Some(id))
                .expect("widget present")
        };
        assert_eq!(sm(12).widget_type, "org.kde.plasma.systemmonitor");
        assert_eq!(sm(12).status, Status::InSync);
        assert_eq!(sm(13).status, Status::Differs);
        assert!(sm(13).needs_sync());
        assert!(sm(13).repaired_keys.is_none());
        let config = sm(12).config.as_ref().expect("config");
        assert!(
            config
                .keys
                .contains(&"SensorColors|cpu/all/usage".to_string())
        );
        assert!(
            config
                .keys
                .contains(&"org.kde.ksysguard.textonly/General|groupByTotal".to_string())
        );
        let ram = sm(14).canon.as_ref().expect("canon");
        assert_eq!(
            ram.0["Appearance|launchers"],
            ["applications:a.desktop?iconData=1"]
        );
        assert_eq!(ram.0["Appearance|extraItems"], ["b,a"]);
        assert!(ram.0.contains_key("Appearance|favoritesPortedToKAstats"));
        assert!(!ram.0.keys().any(|k| k.contains("ConfigDialog")));
        // systemmonitor results fill no table slot of the panel rows
        let rows = r.panel_rows();
        assert!(rows.iter().all(|row| {
            row.taskbar
                .is_none_or(|w| w.widget_type.ends_with("icontasks"))
        }));
        assert!(
            rows.iter()
                .all(|row| row.tray.is_none() && row.launcher.is_none())
        );
    }

    #[test]
    fn parses_repaired_keys() {
        let json = r#"{"mode":"sync","plasma":"6.8.4","baseline":"desired","master":null,"primary":null,"results":[{"panel":20,"screen":1,"type":"org.kde.plasma.systemmonitor","widget":22,"status":"differs","changedKeys":["Appearance|chartFace"],"repairedKeys":["Appearance|chartFace"],"unresolvedKeys":["Stale|x"],"verifiedInSync":true}],"skipped":[],"errors":[]}"#;
        let r = Report::parse(json).expect("parses");
        assert_eq!(
            r.results[0].repaired_keys.as_deref(),
            Some(&["Appearance|chartFace".to_string()][..])
        );
        assert_eq!(
            r.results[0].unresolved_keys.as_deref().map(<[String]>::len),
            Some(1)
        );
    }

    #[test]
    fn instance_ordinal_and_logical_key() {
        // live capture predates the field: missing counts as instance 0
        let old = Report::parse(LIVE_V2).expect("parses");
        assert!(old.results.iter().all(|w| w.instance.is_none()));
        let w = &old.results[0];
        assert_eq!(w.logical_key(), format!("{}#0", w.widget_type));
        // mock output carries it
        let new = Report::parse(SYNTHETIC_V2).expect("parses");
        assert!(
            new.results
                .iter()
                .filter(|w| w.widget.is_some())
                .all(|w| w.instance == Some(0))
        );
        let mut w = new.results[0].clone();
        w.widget_type = "org.kde.plasma.systemmonitor".into();
        w.instance = Some(2);
        assert_eq!(w.logical_key(), "org.kde.plasma.systemmonitor#2");
        let fps = FpReport::parse(FP_SYNTHETIC).expect("parses");
        assert!(fps.results.iter().all(|e| e.instance == Some(0)));
        assert_eq!(
            fps.results[0].logical_key(),
            format!("{}#0", fps.results[0].widget_type)
        );
        let bare = r#"{"results":[{"panel":1,"screen":0,"type":"t","widget":5,"fp":"{}"}]}"#;
        assert_eq!(
            FpReport::parse(bare).expect("parses").results[0].logical_key(),
            "t#0"
        );
    }

    /// Output of `scripts/mock_eval.js` in fp mode on the same scenario as `SYNTHETIC_V2`.
    const FP_SYNTHETIC: &str = include_str!("../tests/fixtures/fp_synthetic.json");

    /// The fp mode must report exactly the fingerprints the status reports (and the Rust
    /// canonicalisation computes), for every widget that has one.
    #[test]
    fn fp_mode_matches_the_status_fingerprints() {
        let fps = FpReport::parse(FP_SYNTHETIC).expect("fp fixture parses");
        let status = Report::parse(SYNTHETIC_V2).expect("parses");
        assert!(fps.errors.is_empty());
        let with_fp: Vec<&WidgetResult> =
            status.results.iter().filter(|w| w.fp.is_some()).collect();
        assert_eq!(fps.results.len(), with_fp.len());
        assert_eq!(fps.results.len(), 7);
        for w in with_fp {
            let entry = fps
                .results
                .iter()
                .find(|e| Some(e.widget) == w.widget)
                .expect("entry for the widget");
            assert_eq!(
                (entry.panel, entry.screen, entry.widget_type.as_str()),
                (w.panel, w.screen, w.widget_type.as_str())
            );
            assert_eq!(Some(&entry.fp), w.fp.as_ref(), "widget {:?}", w.widget);
            let config = w.config.as_ref().expect("config");
            assert_eq!(
                entry.fp,
                config.canon().fp(),
                "Rust fp of widget {:?}",
                w.widget
            );
        }
    }

    #[test]
    fn fp_script_gets_its_mode_line() {
        let script = build(Mode::Fp, &ScriptInput::default());
        assert!(script.starts_with("var MODE = \"fp\";\n"));
        assert!(script.ends_with(SYNC_JS));
    }

    #[test]
    fn no_screen_zero_panel_parses_with_null_master_and_primary() {
        let json =
            r#"{"mode":"status","plasma":"6.8.4","master":null,"primary":null,"results":[]}"#;
        let r = Report::parse(json).expect("parses");
        assert!(r.master.is_none() && r.primary.is_none());
        assert!(r.panel_rows().is_empty());
    }

    #[test]
    fn desired_is_built_from_the_master_widgets() {
        let r = Report::parse(LIVE_V2).expect("parses");
        let desired = r.desired_from_master();
        let types: Vec<&str> = desired.keys().map(String::as_str).collect();
        assert_eq!(
            types,
            ["org.kde.plasma.icontasks", "org.kde.plasma.systemtray"]
        );
        let master_icon = find(&r, 179, "icontasks");
        assert_eq!(
            desired.get("org.kde.plasma.icontasks"),
            master_icon.config.as_ref()
        );
        // a report without configs (v1 output) yields an empty desired state
        assert!(
            Report::parse(LIVE)
                .expect("parses")
                .desired_from_master()
                .is_empty()
        );
    }

    #[test]
    fn parses_live_status_output() {
        let r = Report::parse(LIVE).expect("live fixture parses");
        assert_eq!(r.mode, Mode::Status);
        assert_eq!(r.master.as_ref().map(|m| m.panel), Some(179));
        assert_eq!(r.results.len(), 6);
        assert_eq!(find(&r, 179, "icontasks").status, Status::Master);
        assert_eq!(find(&r, 104, "icontasks").status, Status::InSync);
        let missing = find(&r, 104, "systemtray");
        assert_eq!(missing.status, Status::Missing);
        assert_eq!(missing.widget, None);
    }

    #[test]
    fn parses_every_status_and_optional_field() {
        let r = Report::parse(MIXED).expect("mixed fixture parses");
        assert_eq!(r.mode, Mode::Sync);
        assert_eq!(r.master.as_ref().map(|m| m.candidates), Some(2));

        let reorder = find(&r, 104, "icontasks");
        assert_eq!(reorder.status, Status::Differs);
        assert_eq!(reorder.changed_keys, ["launchers", "maxStripes"]);
        assert_eq!(reorder.diff_keys.as_deref().map(<[_]>::len), Some(2));
        assert_eq!(reorder.verified_in_sync, Some(true));
        assert_eq!(
            reorder.reorder_only_keys.as_deref(),
            Some(&["launchers".to_string()][..])
        );

        let tray = find(&r, 104, "systemtray");
        assert_eq!(tray.verified_in_sync, Some(false));
        assert_eq!(
            tray.unresolved_keys.as_deref(),
            Some(&["iconSpacing".to_string()][..])
        );

        assert_eq!(find(&r, 79, "systemtray").status, Status::Missing);
        let err = find(&r, 90, "icontasks");
        assert_eq!(err.status, Status::Error);
        assert!(
            err.error
                .as_deref()
                .is_some_and(|e| e.contains("TypeError"))
        );

        assert_eq!(r.skipped.len(), 2);
        assert_eq!(r.skipped[0].screen, -1);
        assert_eq!(r.errors.len(), 1);
    }

    #[test]
    fn absent_optional_fields_default() {
        let r = Report::parse(MINIMAL).expect("minimal fixture parses");
        let w = &r.results[0];
        assert!(w.changed_keys.is_empty());
        assert!(w.diff_keys.is_none() && w.verified_in_sync.is_none());
        assert!(w.reorder_only_keys.is_none() && w.unresolved_keys.is_none());
        assert!(w.error.is_none());
        assert!(r.skipped.is_empty() && r.errors.is_empty());
    }

    #[test]
    fn tolerates_trailing_newline() {
        assert!(Report::parse(&format!("{MINIMAL}\n")).is_ok());
    }

    #[test]
    fn rejects_garbage_and_unknown_status() {
        assert!(matches!(
            Report::parse("not json"),
            Err(PlasmaError::Parse(_))
        ));
        assert!(matches!(Report::parse(""), Err(PlasmaError::Parse(_))));
        let bad = MINIMAL.replace("in_sync", "weird");
        assert!(matches!(Report::parse(&bad), Err(PlasmaError::Parse(_))));
    }

    #[test]
    fn sync_state_helpers() {
        let live = Report::parse(LIVE).expect("parses");
        assert!(live.is_all_in_sync());
        assert!(!live.needs_sync());

        let mixed = Report::parse(MIXED).expect("parses");
        assert!(!mixed.is_all_in_sync());
        assert!(mixed.needs_sync());
    }

    #[test]
    fn unresolved_only_difference_needs_no_sync() {
        let mut r = Report::parse(MIXED).expect("parses");
        r.results.retain(|w| w.panel == 104);
        r.results[0].status = Status::InSync;
        let tray = &mut r.results[1];
        tray.diff_keys = Some(vec!["iconSpacing".into()]);
        assert!(!tray.needs_sync());
        assert!(!r.needs_sync());
        assert!(!r.is_all_in_sync());
    }

    #[test]
    fn groups_results_into_panel_rows() {
        let r = Report::parse(MIXED).expect("parses");
        let rows = r.panel_rows();
        let panels: Vec<u32> = rows.iter().map(|r| r.panel).collect();
        assert_eq!(panels, [179, 104, 79, 90]);
        assert!(rows[0].is_master && !rows[1].is_master);
        assert_eq!(rows[1].taskbar.map(|w| w.status), Some(Status::Differs));
        assert_eq!(rows[1].tray.map(|w| w.status), Some(Status::Differs));
        assert_eq!(rows[2].tray.map(|w| w.status), Some(Status::Missing));
        assert!(rows[3].tray.is_none());
    }

    #[test]
    fn panel_rows_collect_every_monitor_instance() {
        let r =
            Report::parse(include_str!("../tests/fixtures/status_v2_nested.json")).expect("parses");
        let rows = r.panel_rows();
        let counts: Vec<(u32, usize)> = rows.iter().map(|r| (r.panel, r.monitors.len())).collect();
        assert_eq!(counts, [(10, 3), (20, 1)]);
        let instances: Vec<Option<u32>> = rows[0].monitors.iter().map(|w| w.instance).collect();
        assert_eq!(instances, [Some(0), Some(1), Some(2)]);
    }

    fn build(mode: Mode, input: &ScriptInput) -> String {
        build_script(mode, input).expect("serialises")
    }

    #[test]
    fn script_starts_with_mode_line() {
        let none = ScriptInput::default();
        let status = build(Mode::Status, &none);
        assert!(status.starts_with("var MODE = \"status\";\n"));
        assert!(status.ends_with(SYNC_JS));
        let sync = build(Mode::Sync, &none);
        assert!(sync.starts_with("var MODE = \"sync\";\n"));
        assert!(
            sync[sync.find('\n').unwrap_or(0) + 1..] == *format!("{WATCH_NESTED_LINE}{SYNC_JS}")
        );
    }

    #[test]
    fn every_mode_watches_the_nested_types() {
        for mode in [Mode::Status, Mode::Sync, Mode::Fp] {
            let script = build(mode, &ScriptInput::default());
            let prelude = &script[..script.len() - SYNC_JS.len()];
            assert!(prelude.ends_with("var WATCH_NESTED = true;\n"), "{mode:?}");
        }
    }

    fn one_desired(value: &str) -> Desired {
        use crate::config::{Entry, Value};
        let mut cfg = Config::default();
        cfg.keys.push("k".into());
        cfg.vals.insert(
            "k".into(),
            Entry {
                list: false,
                set: false,
                v: Value::Scalar(value.into()),
            },
        );
        Desired::from([("org.kde.plasma.icontasks".to_string(), cfg)])
    }

    #[test]
    fn input_lines_follow_mode_in_fixed_order() {
        let input = ScriptInput {
            desired: Some(one_desired("v")),
            expect: Some(BTreeMap::from([(7, "{}".to_string())])),
            targets: Some(vec![104, 79]),
            add: None,
            remove: None,
        };
        let script = build(Mode::Sync, &input);
        let lines: Vec<&str> = script.lines().take(4).collect();
        assert_eq!(lines[0], "var MODE = \"sync\";");
        assert_eq!(
            lines[1],
            r#"var DESIRED = {"org.kde.plasma.icontasks":{"keys":["k"],"vals":{"k":{"list":false,"set":false,"v":"v"}}}};"#
        );
        assert_eq!(lines[2], r#"var EXPECT = {"7":"{}"};"#);
        assert_eq!(lines[3], "var TARGETS = [104,79];");
        assert!(script.ends_with(SYNC_JS));

        let only_targets = ScriptInput {
            targets: Some(Vec::new()),
            ..ScriptInput::default()
        };
        let script = build(Mode::Status, &only_targets);
        assert!(script.starts_with("var MODE = \"status\";\nvar TARGETS = [];\n"));
        let prelude = &script[..script.len() - SYNC_JS.len()];
        assert!(!prelude.contains("DESIRED") && !prelude.contains("EXPECT"));
    }

    #[test]
    fn add_line_follows_targets_and_precedes_the_nested_flag() {
        let input = ScriptInput {
            targets: Some(vec![104]),
            add: Some(vec![AddRequest {
                panel: 104,
                widget_type: "org.kde.plasma.systemmonitor".into(),
                instance: 1,
                key: "org.kde.plasma.systemmonitor#1".into(),
                from: 179,
            }]),
            ..ScriptInput::default()
        };
        let script = build(Mode::Sync, &input);
        let lines: Vec<&str> = script.lines().take(4).collect();
        assert_eq!(lines[1], "var TARGETS = [104];");
        assert_eq!(
            lines[2],
            r#"var ADD = [{"panel":104,"type":"org.kde.plasma.systemmonitor","instance":1,"key":"org.kde.plasma.systemmonitor#1","from":179}];"#
        );
        assert_eq!(lines[3], "var WATCH_NESTED = true;");
        let none = build(Mode::Sync, &ScriptInput::default());
        let prelude = &none[..none.len() - SYNC_JS.len()];
        assert!(!prelude.contains("var ADD"), "no ADD line without requests");
    }

    #[test]
    fn remove_line_follows_add_and_precedes_the_nested_flag() {
        let input = ScriptInput {
            targets: Some(vec![104]),
            remove: Some(vec![RemoveRequest {
                panel: 104,
                widget: 248,
                key: "org.kde.plasma.systemmonitor#2".into(),
            }]),
            ..ScriptInput::default()
        };
        let script = build(Mode::Sync, &input);
        let lines: Vec<&str> = script.lines().take(4).collect();
        assert_eq!(lines[1], "var TARGETS = [104];");
        assert_eq!(
            lines[2],
            r#"var REMOVE = [{"panel":104,"widget":248,"key":"org.kde.plasma.systemmonitor#2"}];"#
        );
        assert_eq!(lines[3], "var WATCH_NESTED = true;");
        let both = ScriptInput {
            add: Some(Vec::new()),
            remove: Some(Vec::new()),
            ..ScriptInput::default()
        };
        let script = build(Mode::Sync, &both);
        let lines: Vec<&str> = script.lines().take(4).collect();
        assert_eq!(lines[1], "var ADD = [];");
        assert_eq!(lines[2], "var REMOVE = [];");
        let none = build(Mode::Sync, &ScriptInput::default());
        let prelude = &none[..none.len() - SYNC_JS.len()];
        assert!(
            !prelude.contains("var REMOVE"),
            "no REMOVE line without requests"
        );
    }

    #[test]
    fn removed_results_parse_and_default_to_none() {
        let json = r#"{"mode":"sync","plasma":"6.8.4","master":null,"results":[],"removed":[
            {"panel":104,"widget":248,"key":"org.kde.plasma.systemmonitor#2"},
            {"panel":10,"widget":12,"key":"org.kde.plasma.systemmonitor#0","error":"panel is on screen 0 (the primary panel is never touched)"}]}"#;
        let r = Report::parse(json).expect("parses");
        assert_eq!(r.removed.len(), 2);
        assert_eq!(r.removed[0].widget, Some(248));
        assert_eq!(r.removed[0].error, None);
        assert_eq!(r.removed[1].panel, 10);
        assert!(
            r.removed[1]
                .error
                .as_deref()
                .is_some_and(|e| e.contains("primary"))
        );
        assert!(Report::parse(MINIMAL).expect("parses").removed.is_empty());
    }

    #[test]
    fn added_results_parse_and_default_to_none() {
        let json = r#"{"mode":"sync","plasma":"6.8.4","master":null,"results":[],"added":[
            {"panel":104,"key":"org.kde.plasma.systemmonitor#0","widget":246,"index":3,"positioned":"anchor","repairedKeys":["Appearance|chartFace"],"verifiedInSync":true},
            {"panel":79,"key":"org.kde.plasma.systemmonitor#0","widget":null,"error":"panel has no task manager"}]}"#;
        let r = Report::parse(json).expect("parses");
        assert_eq!(r.added.len(), 2);
        assert_eq!(r.added[0].widget, Some(246));
        assert_eq!(r.added[0].index, Some(3));
        assert_eq!(r.added[0].positioned.as_deref(), Some("anchor"));
        assert_eq!(r.added[0].verified_in_sync, Some(true));
        assert_eq!(r.added[1].widget, None);
        assert_eq!(
            r.added[1].error.as_deref(),
            Some("panel has no task manager")
        );
        assert!(Report::parse(MINIMAL).expect("parses").added.is_empty());
    }

    #[test]
    fn literals_escape_js_line_terminators_and_script_end() {
        let tricky = "a\u{2028}b\u{2029}c</script>\"\\\n";
        let literal = js_literal(&tricky).expect("serialises");
        assert!(!literal.contains('\u{2028}') && !literal.contains('\u{2029}'));
        assert!(!literal.contains("</"));
        assert_eq!(literal, r#""a\u2028b\u2029c<\/script>\"\\\n""#);
        // still valid JSON that reads back as the same string
        let back: String = serde_json::from_str(&literal).expect("valid json");
        assert_eq!(back, tricky);

        let input = ScriptInput {
            desired: Some(one_desired("x\u{2028}y")),
            ..ScriptInput::default()
        };
        let script = build(Mode::Sync, &input);
        let desired_line = script.lines().nth(1).unwrap_or_default();
        assert!(desired_line.contains("x\\u2028y"));
        assert!(!script.lines().take(2).any(|l| l.contains('\u{2028}')));
    }

    #[test]
    fn classifies_dbus_errors() {
        use zbus::fdo::Error as Fdo;
        let fdo = |e: Fdo| PlasmaError::from_call(zbus::Error::FDO(Box::new(e)));
        assert!(matches!(
            fdo(Fdo::ServiceUnknown("x".into())),
            PlasmaError::NotRunning
        ));
        assert!(matches!(
            fdo(Fdo::NameHasNoOwner("x".into())),
            PlasmaError::NotRunning
        ));
        assert!(matches!(
            fdo(Fdo::Failed("boom".into())),
            PlasmaError::Script(m) if m == "boom"
        ));
        assert!(matches!(
            fdo(Fdo::AccessDenied("no".into())),
            PlasmaError::Connection(_)
        ));
        assert!(matches!(
            PlasmaError::from_call(zbus::Error::InvalidReply),
            PlasmaError::Connection(_)
        ));
    }

    #[test]
    fn error_display_and_retry() {
        assert!(PlasmaError::NotRunning.is_retryable());
        let script = PlasmaError::Script("ReferenceError: x".into());
        assert!(!script.is_retryable());
        assert!(script.to_string().contains("ReferenceError: x"));
        let parse = Report::parse("{").expect_err("invalid json");
        assert!(!parse.is_retryable());
        assert!(StdError::source(&parse).is_some());
    }

    /// Needs a running plasmashell; read-only (status mode only).
    /// Run with `cargo test -- --ignored`.
    #[test]
    #[ignore = "needs a live plasmashell session"]
    fn live_status() {
        let report = Plasma::connect()
            .expect("session bus")
            .status()
            .expect("status against plasmashell");
        assert_eq!(report.mode, Mode::Status);
        assert_eq!(report.master.as_ref().map(|m| m.screen), Some(0));
        assert!(!report.panel_rows().is_empty());
        eprintln!("{report:#?}");
    }

    /// Needs a running plasmashell; read-only. The fp mode must report exactly the fingerprints
    /// of the status, and it must be cheap: its runtime is printed (it runs on plasmashell's
    /// GUI thread). Run with `cargo test live_fp -- --ignored --nocapture`.
    #[test]
    #[ignore = "needs a live plasmashell session; read-only"]
    fn live_fp_matches_status_and_is_cheap() {
        use std::time::Instant;
        let plasma = Plasma::connect().expect("session bus");
        let status = plasma
            .status_with(&ScriptInput {
                desired: Some(plasma.status().expect("status").desired_from_master()),
                ..ScriptInput::default()
            })
            .expect("status");
        let fps = plasma.fingerprints().expect("fp");
        assert!(fps.errors.is_empty(), "{:?}", fps.errors);
        let mut compared = 0;
        for w in status
            .results
            .iter()
            .filter(|w| w.fp.is_some() && w.screen >= 0)
        {
            let entry = fps
                .results
                .iter()
                .find(|e| Some(e.widget) == w.widget)
                .expect("fp entry for every status widget");
            assert_eq!(Some(&entry.fp), w.fp.as_ref(), "widget {:?}", w.widget);
            compared += 1;
        }
        assert!(compared > 0);
        assert_eq!(fps.results.len(), compared);

        let time = |f: &dyn Fn()| {
            let mut times: Vec<f64> = (0..30)
                .map(|_| {
                    let start = Instant::now();
                    f();
                    start.elapsed().as_secs_f64() * 1000.0
                })
                .collect();
            times.sort_by(f64::total_cmp);
            (times[0], times[times.len() / 2], times[times.len() - 1])
        };
        let (fp_min, fp_med, fp_max) = time(&|| {
            plasma.fingerprints().expect("fp");
        });
        let (st_min, st_med, st_max) = time(&|| {
            plasma.status().expect("status");
        });
        // the floor: a script that does nothing
        let (nop_min, nop_med, nop_max) = time(&|| {
            plasma
                .conn
                .call_method(
                    Some(SERVICE),
                    PATH,
                    Some(INTERFACE),
                    "evaluateScript",
                    &("print(\"x\")",),
                )
                .expect("trivial script");
        });
        eprintln!("widgets: {compared}");
        eprintln!("no-op  min/median/max: {nop_min:.1} / {nop_med:.1} / {nop_max:.1} ms");
        eprintln!("fp     min/median/max: {fp_min:.1} / {fp_med:.1} / {fp_max:.1} ms");
        eprintln!("status min/median/max: {st_min:.1} / {st_med:.1} / {st_max:.1} ms");
    }

    /// Needs a running plasmashell. Exercises DESIRED/EXPECT/TARGETS against the live panels
    /// but only ever allows writes to panels that are NOT on screen 0, and only where nothing
    /// is expected to change: the panels are already in sync, the wrong-fingerprint and
    /// empty-targets runs carry a deliberately different desired state that must be refused.
    /// If a guard failed, the bogus launcher would show up on the target panel; run `--sync`.
    /// Run with `cargo test live_desired -- --ignored --nocapture`.
    #[test]
    #[ignore = "needs a live plasmashell session; writes (expected: none) to panels off screen 0"]
    fn live_desired_write_guards() {
        use crate::config::Value;
        const ICON: &str = "org.kde.plasma.icontasks";
        let plasma = Plasma::connect().expect("session bus");
        let status = plasma.status().expect("status");
        let desired = status.desired_from_master();
        assert!(desired.contains_key(ICON));
        let targets: Vec<u32> = status
            .results
            .iter()
            .filter(|w| w.screen > 0)
            .map(|w| w.panel)
            .collect();
        assert!(!targets.is_empty(), "needs a panel on another screen");
        let target = *targets.first().expect("non-empty");
        let target_widget = status
            .results
            .iter()
            .find(|w| w.panel == target && w.widget_type == ICON)
            .expect("icontasks on the target panel");
        let fp_before = target_widget.fp.clone();
        let widget_id = target_widget.widget.expect("widget id");

        // 1. the real desired state, restricted to non-primary panels: already in sync, no writes
        let input = ScriptInput {
            desired: Some(desired.clone()),
            targets: Some(targets.clone()),
            ..ScriptInput::default()
        };
        let report = plasma.sync_with(&input).expect("sync with desired");
        eprintln!("sync with real desired: {report:#?}");
        assert!(report.primary.is_some());
        assert!(
            report
                .results
                .iter()
                .all(|w| w.changed_keys.is_empty() && !w.stale),
            "nothing may be written when the panels are in sync"
        );
        let screen0 = report.results.iter().filter(|w| w.screen == 0);
        assert!(screen0.clone().count() > 0 && screen0.clone().all(|w| w.status == Status::InSync));

        // 2. a different desired state with a wrong EXPECT: the widget must be refused as stale
        let mut bogus = desired.clone();
        if let Some(entry) = bogus
            .get_mut(ICON)
            .and_then(|c| c.vals.get_mut("launchers"))
            && let Value::List(items) = &mut entry.v
        {
            items.push("applications:kdetaskbarsync-live-test.desktop".into());
        } else {
            panic!("launchers is a list");
        }
        let input = ScriptInput {
            desired: Some(bogus.clone()),
            expect: Some(BTreeMap::from([(widget_id, "{}".to_string())])),
            targets: Some(vec![target]),
            add: None,
            remove: None,
        };
        let report = plasma.sync_with(&input).expect("sync with stale expect");
        let result = report
            .results
            .iter()
            .find(|w| w.widget == Some(widget_id))
            .expect("result for the target widget");
        eprintln!("stale run result: {result:#?}");
        assert!(result.stale, "wrong fp must be reported as stale");
        assert!(result.changed_keys.is_empty());
        assert_eq!(result.status, Status::Differs);

        // 3. the same with no targets at all: reported, not written
        let input = ScriptInput {
            desired: Some(bogus),
            targets: Some(Vec::new()),
            ..ScriptInput::default()
        };
        let report = plasma.sync_with(&input).expect("sync with empty targets");
        assert!(report.results.iter().all(|w| w.changed_keys.is_empty()));
        assert!(report.results.iter().any(|w| w.not_targeted));

        // the panel is unchanged
        let after = plasma.status().expect("status");
        let fp_after = after
            .results
            .iter()
            .find(|w| w.widget == Some(widget_id))
            .and_then(|w| w.fp.clone());
        assert_eq!(fp_after, fp_before);
    }

    /// Needs only a session bus: a call to a missing service must classify as `NotRunning`.
    #[test]
    #[ignore = "needs a session bus"]
    fn live_missing_service_is_not_running() {
        let conn = Connection::session().expect("session bus");
        let err = conn
            .call_method(
                Some("org.kde.doesnotexist"),
                PATH,
                Some(INTERFACE),
                "x",
                &(),
            )
            .expect_err("no such service");
        assert!(matches!(
            PlasmaError::from_call(err),
            PlasmaError::NotRunning
        ));
    }
}
