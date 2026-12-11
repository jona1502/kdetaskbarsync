//! Plasma D-Bus access: runs scripts via `evaluateScript` and parses the JSON result.

use std::error::Error as StdError;
use std::fmt;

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
