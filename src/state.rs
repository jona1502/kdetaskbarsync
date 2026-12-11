//! Persistent user state (auto-sync on/off) stored in a tiny key=value file.

use std::io;
use std::path::PathBuf;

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
    /// Default location of the state file.
    pub fn default_path() -> Option<PathBuf> {
        None
    }
}
