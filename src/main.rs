//! Entry point: wires the Plasma D-Bus client and the file watcher together.

// Stubs are not wired up yet; remove once main uses them (Phase 1).
#[allow(dead_code)]
mod plasma;
#[allow(dead_code)]
mod watcher;

fn main() {
    println!("kdetaskbarsync {}", env!("CARGO_PKG_VERSION"));
}
