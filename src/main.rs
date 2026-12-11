//! Entry point: wires the Plasma D-Bus client and the file watcher together.

// Stubs are not wired up yet; remove once main uses them (Phase 1/3).
// `state` gets wired in once the tray menu toggles auto-sync.
#[allow(dead_code)]
mod autostart;
#[allow(dead_code)]
mod plasma;
#[allow(dead_code)]
mod state;
#[allow(dead_code)]
mod watcher;

fn main() {
    println!("kdetaskbarsync {}", env!("CARGO_PKG_VERSION"));
}
