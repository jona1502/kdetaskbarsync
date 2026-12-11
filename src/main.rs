//! Entry point: command line front end for the sync core.
//!
//! * `--status`: print a table of all panels and exit (0 in sync, 1 differs, 2 error).
//! * `--sync`: sync once, print the table and exit (same exit codes).
//! * no arguments: headless daemon (file watcher + app worker) that logs to stderr.

// Stubs are not wired up yet; remove once main uses them (Phase 1/3).
// `state` gets wired in once the tray menu toggles auto-sync.
#[allow(dead_code)]
mod app;
#[allow(dead_code)]
mod autostart;
#[allow(dead_code)]
mod plasma;
#[allow(dead_code)]
mod state;
#[allow(dead_code)]
mod watcher;
// UI layer: not wired up yet, see examples/ui_demo.rs for a standalone demo.
#[allow(dead_code)]
mod tray;
#[allow(dead_code)]
mod ui;

use std::process::ExitCode;

use plasma::{Plasma, PlasmaApi, Report, Status, WidgetResult};

const EXIT_IN_SYNC: u8 = 0;
const EXIT_DIFFERS: u8 = 1;
const EXIT_ERROR: u8 = 2;

const HELP: &str = "\
kdetaskbarsync - keeps the taskbar and system tray of all Plasma panels in sync with the panel on screen 0

USAGE:
    kdetaskbarsync             run as headless daemon (stop it with SIGTERM/kill)
    kdetaskbarsync --status    print the sync status of all panels and exit
    kdetaskbarsync --sync      sync once, print the status and exit
    kdetaskbarsync --help      show this help
    kdetaskbarsync --version   show the version

EXIT CODES (--status, --sync):
    0  everything in sync
    1  at least one panel differs
    2  error (e.g. plasmashell not reachable)
";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Command {
    Daemon,
    Status,
    Sync,
    Help,
    Version,
}

/// Parses the arguments (without the program name).
fn parse_args<I: IntoIterator<Item = String>>(args: I) -> Result<Command, String> {
    let mut args = args.into_iter();
    let command = match args.next().as_deref() {
        None => Command::Daemon,
        Some("--status") => Command::Status,
        Some("--sync") => Command::Sync,
        Some("--help" | "-h") => Command::Help,
        Some("--version" | "-V") => Command::Version,
        Some(other) => return Err(format!("unknown argument: {other}")),
    };
    match args.next() {
        None => Ok(command),
        Some(extra) => Err(format!("unexpected argument: {extra}")),
    }
}

/// Text of one table cell (German, like the UI).
fn cell(result: Option<&WidgetResult>) -> &'static str {
    match result.map(|w| w.status) {
        None => "–",
        Some(Status::Master) => "Master",
        Some(Status::InSync) => "✓ synchron",
        Some(Status::Differs) => "⚠ weicht ab",
        Some(Status::Missing) => "– fehlt",
        Some(Status::Error) => "✗ Fehler",
    }
}

/// Human-readable status table, one line per panel.
fn render_table(report: &Report) -> String {
    let rows = report.panel_rows();
    let mut table = vec![[
        "Panel".to_string(),
        "Screen".to_string(),
        "Taskleiste".to_string(),
        "Tray".to_string(),
    ]];
    for row in &rows {
        table.push([
            row.panel.to_string(),
            row.screen.to_string(),
            cell(row.taskbar).to_string(),
            cell(row.tray).to_string(),
        ]);
    }
    let mut widths = [0usize; 4];
    for line in &table {
        for (w, text) in widths.iter_mut().zip(line) {
            *w = (*w).max(text.chars().count());
        }
    }

    let mut out = format!(
        "Master: Panel {} auf Screen {} (Plasma {})\n\n",
        report.master.panel, report.master.screen, report.plasma
    );
    for line in &table {
        let padded: Vec<String> = line
            .iter()
            .zip(widths)
            .map(|(text, width)| format!("{text:<width$}"))
            .collect();
        out.push_str(padded.join("  ").trim_end());
        out.push('\n');
    }
    for skipped in &report.skipped {
        out.push_str(&format!(
            "\nübersprungen: Panel {} (Screen {}): {}",
            skipped.panel, skipped.screen, skipped.reason
        ));
    }
    for error in &report.errors {
        out.push_str(&format!("\nFehler: {error}"));
    }
    if !report.skipped.is_empty() || !report.errors.is_empty() {
        out.push('\n');
    }
    out
}

fn exit_code_for(report: &Report) -> u8 {
    if report.is_all_in_sync() {
        EXIT_IN_SYNC
    } else {
        EXIT_DIFFERS
    }
}

fn run_status() -> u8 {
    let result = Plasma::connect().and_then(|plasma| plasma.status());
    match result {
        Ok(report) => {
            print!("{}", render_table(&report));
            exit_code_for(&report)
        }
        Err(e) => {
            eprintln!("kdetaskbarsync: {e}");
            EXIT_ERROR
        }
    }
}

fn run_sync() -> u8 {
    let result = Plasma::connect().and_then(|plasma| {
        app::sync_once(&plasma, app::REORDER_WAIT, || {
            eprintln!(
                "kdetaskbarsync: Reihenfolge wird in zwei Schritten angewendet, warte {} s ...",
                app::REORDER_WAIT.as_secs()
            );
        })
    });
    match result {
        Ok(report) => {
            print!("{}", render_table(&report));
            exit_code_for(&report)
        }
        Err(e) => {
            eprintln!("kdetaskbarsync: {e}");
            EXIT_ERROR
        }
    }
}

fn main() -> ExitCode {
    let command = match parse_args(std::env::args().skip(1)) {
        Ok(c) => c,
        Err(msg) => {
            eprintln!("kdetaskbarsync: {msg}\n\n{HELP}");
            return ExitCode::from(EXIT_ERROR);
        }
    };
    let code = match command {
        Command::Help => {
            print!("{HELP}");
            EXIT_IN_SYNC
        }
        Command::Version => {
            println!("kdetaskbarsync {}", env!("CARGO_PKG_VERSION"));
            EXIT_IN_SYNC
        }
        Command::Status => run_status(),
        Command::Sync => run_sync(),
        Command::Daemon => {
            eprintln!("kdetaskbarsync: not implemented yet");
            EXIT_ERROR
        }
    };
    ExitCode::from(code)
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIVE: &str = include_str!("../tests/fixtures/status_live.json");
    const MIXED: &str = include_str!("../tests/fixtures/sync_mixed.json");

    fn args(list: &[&str]) -> Result<Command, String> {
        parse_args(list.iter().map(ToString::to_string))
    }

    #[test]
    fn parses_commands() {
        assert_eq!(args(&[]), Ok(Command::Daemon));
        assert_eq!(args(&["--status"]), Ok(Command::Status));
        assert_eq!(args(&["--sync"]), Ok(Command::Sync));
        assert_eq!(args(&["--help"]), Ok(Command::Help));
        assert_eq!(args(&["-h"]), Ok(Command::Help));
        assert_eq!(args(&["--version"]), Ok(Command::Version));
        assert!(args(&["--bogus"]).is_err());
        assert!(args(&["--status", "--sync"]).is_err());
    }

    #[test]
    fn renders_the_live_status_as_a_table() {
        let report = Report::parse(LIVE).expect("fixture parses");
        let table = render_table(&report);
        let expected = "\
Master: Panel 179 auf Screen 0 (Plasma 6.8.4)

Panel  Screen  Taskleiste  Tray
179    0       Master      Master
104    1       ✓ synchron  – fehlt
79     2       ✓ synchron  – fehlt
";
        assert_eq!(table, expected);
        assert_eq!(exit_code_for(&report), EXIT_IN_SYNC);
    }

    #[test]
    fn renders_differences_errors_and_skipped_panels() {
        let report = Report::parse(MIXED).expect("fixture parses");
        let table = render_table(&report);
        assert!(table.contains("⚠ weicht ab"));
        assert!(table.contains("✗ Fehler"));
        assert!(table.contains("übersprungen: Panel"));
        assert!(table.contains("Fehler: "));
        assert_eq!(exit_code_for(&report), EXIT_DIFFERS);
    }
}
