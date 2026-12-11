//! Manages the app's own XDG autostart entry ("Mit Plasma starten").

use std::io;
use std::path::PathBuf;

const FILE_NAME: &str = "kdetaskbarsync.desktop";
