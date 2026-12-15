//! Standalone demo of the UI layer: tray icon plus main window with fake data.
//!
//! Run with `cargo run --example ui_demo [-- --show] [-- --exit-after SECS]`.
//! Every `UiCommand` is logged to stderr and answered like the real app would.
//!
//! The app is a binary crate, so examples cannot import its modules. Rather
//! than splitting off a library just for a demo, the two self-contained UI
//! modules are included by path.

#![allow(dead_code)]

#[path = "../src/fsutil.rs"]
mod fsutil;
#[path = "../src/icons.rs"]
mod icons;
#[path = "../src/state.rs"]
mod state;
#[path = "../src/tray.rs"]
mod tray;
#[path = "../src/ui.rs"]
mod ui;

use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use state::SourceMode;
use tray::TrayHandle;
use ui::{CellState, RowView, Ui, UiCommand, UpdateView, ViewState};

fn row(
    panel: &str,
    screen: &str,
    taskbar: CellState,
    tray: CellState,
    launcher: CellState,
    monitor: (CellState, &str),
) -> RowView {
    RowView {
        panel: panel.into(),
        screen: screen.into(),
        taskbar,
        tray,
        launcher,
        monitor: monitor.0,
        monitor_text: monitor.1.into(),
    }
}

fn demo_state(auto_sync: bool, autostart: bool, source_any: bool, syncs: u32) -> ViewState {
    ViewState {
        master_label: "Master: Screen 0 (DP-1)".into(),
        rows: vec![
            row(
                "179",
                "0",
                CellState::Master,
                CellState::Master,
                CellState::Master,
                (CellState::Master, "Quelle (3)"),
            ),
            row(
                "104",
                "1",
                CellState::InSync,
                CellState::Differs,
                CellState::InSync,
                (CellState::Differs, "⚠ 1 von 3 weicht ab"),
            ),
            row(
                "79",
                "2",
                CellState::Missing,
                CellState::Differs,
                CellState::Differs,
                (CellState::InSync, "✓ 3 synchron"),
            ),
            row(
                "88",
                "3",
                CellState::Error,
                CellState::Error,
                CellState::Missing,
                (CellState::Missing, "–"),
            ),
        ],
        last_sync: (syncs > 0).then(|| format!("Demo-Sync Nr. {syncs}")),
        message: Some("Demo: Tray auf Screen 2 weicht ab".into()),
        auto_sync,
        autostart,
        source_any,
        update_check: true,
        update: UpdateView::default(),
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().collect();
    let show = args.iter().any(|a| a == "--show");
    let exit_after = args
        .windows(2)
        .find(|w| w[0] == "--exit-after")
        .and_then(|w| w[1].parse::<u64>().ok());

    let (tx, rx) = mpsc::channel::<UiCommand>();
    let ui = Ui::new(tx.clone())?;
    let handle = ui.handle();
    let tray = match TrayHandle::spawn(true, true, tx) {
        Ok(tray) => Some(tray),
        Err(err) => {
            eprintln!("tray unavailable: {err}");
            None
        }
    };
    if let Some(tray) = &tray {
        tray.set_status("Demo: alles synchron");
    }
    handle.update(demo_state(true, false, true, 0))?;

    // Stands in for the app's main logic: reacts to commands on its own thread.
    let controller = handle.clone();
    thread::spawn(move || {
        let (mut auto_sync, mut autostart, mut source_any, mut syncs) = (true, false, true, 0);
        for command in rx {
            eprintln!("command: {command:?}");
            match command {
                UiCommand::SyncNow => syncs += 1,
                UiCommand::SetAutoSync(on) => auto_sync = on,
                UiCommand::SetSourceMode(mode) => source_any = mode == SourceMode::Any,
                UiCommand::SetAutostart(on) => autostart = on,
                UiCommand::SetUpdateCheck(_)
                | UiCommand::CheckForUpdates
                | UiCommand::OpenRelease
                | UiCommand::IgnoreRelease => {}
                UiCommand::ShowWindow => {
                    let _ = controller.show();
                }
                UiCommand::Quit => {
                    let _ = controller.quit();
                    break;
                }
            }
            if let Some(tray) = &tray {
                tray.set_auto_sync(auto_sync);
                tray.set_source_any(source_any);
                tray.set_status(&format!("Demo: {syncs} Syncs, Auto-Sync {auto_sync}"));
            }
            let _ = controller.update(demo_state(auto_sync, autostart, source_any, syncs));
        }
    });

    if let Some(secs) = exit_after {
        let quitter = handle.clone();
        thread::spawn(move || {
            thread::sleep(Duration::from_secs(secs));
            let _ = quitter.quit();
        });
    }

    if show {
        ui.show()?;
    }
    ui.run()?;
    Ok(())
}
