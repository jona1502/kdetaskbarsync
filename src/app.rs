//! Headless app core: a worker thread that owns the Plasma client and the persistent
//! state, reacts to [`Msg`]s and reports what happened as [`AppEvent`]s.
//!
//! The UI and the tray never call Plasma themselves. They send messages into the worker's
//! channel and render the events they get back, so everything here works without a GUI.

use std::time::SystemTime;

use crate::plasma::Report;
use crate::watcher;

/// Input of the worker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Msg {
    /// The Plasma config file changed (sent by the watcher).
    ConfigChanged,
    /// "Sync now": syncs even if auto-sync is off.
    SyncNow,
    /// Turn auto-sync on or off (persisted).
    SetAutoSync(bool),
    /// Stop the worker.
    Shutdown,
}

impl From<watcher::Event> for Msg {
    fn from(event: watcher::Event) -> Self {
        match event {
            watcher::Event::ConfigChanged => Msg::ConfigChanged,
        }
    }
}

/// Output of the worker, for the UI/tray (or a log).
#[derive(Debug, Clone)]
pub enum AppEvent {
    /// Fresh status of all panels.
    Status {
        report: Report,
        /// When we last wrote to Plasma in this run (`None` until the first sync).
        last_sync: Option<SystemTime>,
    },
    /// Something failed (shown in the tooltip/window). Not repeated while it stays the same.
    Error(String),
    /// Auto-sync is now on/off (also sent once at start with the stored value).
    AutoSync(bool),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn watcher_event_becomes_config_changed() {
        assert_eq!(Msg::from(watcher::Event::ConfigChanged), Msg::ConfigChanged);
    }
}
