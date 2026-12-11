//! Plasma D-Bus access: runs scripts via `evaluateScript` and parses the JSON result.

use std::error::Error as StdError;
use std::fmt;

use serde::Deserialize;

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
}

/// The panel all other panels are synced from.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Master {
    pub panel: u32,
    pub screen: i32,
    /// Number of panels found on screen 0 (the first with a watched widget wins).
    pub candidates: u32,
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
    /// Written keys whose lists differ only in order (taskmanager ignores those live).
    #[serde(default)]
    pub reorder_only_keys: Option<Vec<String>>,
    /// Keys that differ but cannot be written (master lacks a scalar the target has).
    #[serde(default)]
    pub unresolved_keys: Option<Vec<String>>,
    /// Script exception text for `error`.
    #[serde(default)]
    pub error: Option<String>,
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
    pub master: Master,
    #[serde(default)]
    pub results: Vec<WidgetResult>,
    #[serde(default)]
    pub skipped: Vec<Skipped>,
    #[serde(default)]
    pub errors: Vec<String>,
}

impl Report {
    /// Parses the JSON printed by `sync.js` (surrounding whitespace is fine).
    pub fn parse(json: &str) -> Result<Self, PlasmaError> {
        Ok(serde_json::from_str(json.trim())?)
    }
}
