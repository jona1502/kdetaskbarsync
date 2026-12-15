//! Entry point: command line front end for the sync core.
//!
//! * no arguments: the tray app (tray icon, window, auto-sync).
//! * `--headless`: the same sync core without any UI, logging to stderr, including the timing
//!   of every check (`trace:` lines).
//! * `--status`: print a table of all panels and exit (0 in sync, 1 differs, 2 error). Read-only:
//!   it never writes to Plasma or to the snapshot.
//! * `--sync`: run one check through the planner, print the table and exit (same exit codes).

mod app;
mod autostart;
mod config;
mod fsutil;
mod icons;
mod instance;
mod notify;
mod planner;
mod plasma;
mod snapshot;
mod state;
mod tray;
mod tray_app;
mod ui;
mod update;
mod updater;
mod view;
mod watcher;

use std::process::ExitCode;
use std::sync::mpsc;
use std::time::Duration;

use app::AppEvent;
use plasma::{Plasma, Report, Status, WidgetResult};
use snapshot::Snapshot;
use state::State;
use watcher::ConfigWatcher;

const EXIT_IN_SYNC: u8 = 0;
const EXIT_DIFFERS: u8 = 1;
const EXIT_ERROR: u8 = 2;

/// plasmashell writes the config in bursts; wait this long after the last change. Short on
/// purpose: the worker's fingerprint gate makes a spurious event cheap, and the delay counts
/// towards the time until a change shows up on the other panels.
const WATCH_DEBOUNCE: Duration = Duration::from_millis(110);

const HELP: &str = "\
kdetaskbarsync - keeps the taskbar and system tray of all Plasma panels in sync (a change on any panel is copied to the others)

USAGE:
    kdetaskbarsync             start the tray app (tray icon, window, auto-sync)
    kdetaskbarsync --headless  run without any UI, logging events and timings to stderr (stop it with SIGTERM/kill)
    kdetaskbarsync --status    print the sync status of all panels and exit (read-only)
    kdetaskbarsync --sync      run one sync check, print the status and exit
    kdetaskbarsync --help      show this help
    kdetaskbarsync --version   show the version

EXIT CODES (--status, --sync):
    0  everything in sync
    1  at least one panel differs
    2  error (e.g. plasmashell not reachable)
";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Command {
    Tray,
    Headless,
    Status,
    Sync,
    Help,
    Version,
}

/// Parses the arguments (without the program name).
fn parse_args<I: IntoIterator<Item = String>>(args: I) -> Result<Command, String> {
    let mut args = args.into_iter();
    let command = match args.next().as_deref() {
        None => Command::Tray,
        Some("--headless") => Command::Headless,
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
        Some(Status::NoBaseline) => "– ohne Vorgabe",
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
        "Starter".to_string(),
        "Monitor".to_string(),
    ]];
    for row in &rows {
        table.push([
            row.panel.to_string(),
            row.screen.to_string(),
            cell(row.taskbar).to_string(),
            cell(row.tray).to_string(),
            cell(row.launcher).to_string(),
            view::monitor_summary(row).text("Master"),
        ]);
    }
    let mut widths = [0usize; 6];
    for line in &table {
        for (w, text) in widths.iter_mut().zip(line) {
            *w = (*w).max(text.chars().count());
        }
    }

    let mut out = match &report.master {
        Some(m) => format!(
            "Master: Panel {} auf Screen {} (Plasma {})\n\n",
            m.panel, m.screen, report.plasma
        ),
        None => format!("Master: – (Plasma {})\n\n", report.plasma),
    };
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
    let (snapshot, _) = Snapshot::load();
    let result = Plasma::connect().and_then(|plasma| app::status_once(&plasma, &snapshot));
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
    let outcome = app::sync_once();
    for error in &outcome.errors {
        eprintln!("kdetaskbarsync: {error}");
    }
    if let Some(notice) = &outcome.notice {
        eprintln!("kdetaskbarsync: {notice}");
    }
    match outcome.report {
        Some(report) => {
            print!("{}", render_table(&report));
            exit_code_for(&report)
        }
        None => EXIT_ERROR,
    }
}

/// One log line for an event of the app worker.
fn describe(event: &AppEvent) -> String {
    match event {
        AppEvent::Status { report, last_sync } => {
            let differing = report
                .results
                .iter()
                .filter(|w| matches!(w.status, Status::Differs | Status::Error))
                .count();
            let state = if report.is_all_in_sync() {
                "all in sync".to_string()
            } else {
                format!("{differing} widget(s) differ or failed")
            };
            match last_sync.and_then(|t| t.elapsed().ok()) {
                Some(ago) => format!("status: {state} (last sync {} s ago)", ago.as_secs()),
                None => format!("status: {state}"),
            }
        }
        AppEvent::Error(text) => format!("error: {text}"),
        AppEvent::AutoSync(on) => format!("auto-sync: {}", if *on { "on" } else { "off" }),
        AppEvent::SourceMode(mode) => format!("source mode: {mode:?}"),
        AppEvent::Notice(Some(text)) => format!("notice: {text}"),
        AppEvent::Notice(None) => "notice cleared".to_string(),
        AppEvent::LastSource(Some((panel, screen))) => {
            format!("last source: panel {panel} (screen {screen})")
        }
        AppEvent::LastSource(None) => "last source unknown".to_string(),
    }
}

/// Headless mode: file watcher plus app worker, events are logged to stderr.
///
/// There is no signal handling (no crate for it), so the process runs until it is
/// killed (the tray app has "Beenden" instead). The worker only writes the state file
/// atomically, so being killed at any point is safe.
fn run_headless() -> u8 {
    let (event_tx, event_rx) = mpsc::channel();
    let worker = match app::spawn(State::load(), true, move |event| {
        // The receiver only goes away when main exits.
        let _ = event_tx.send(event);
    }) {
        Ok(handle) => handle,
        Err(e) => {
            eprintln!("kdetaskbarsync: could not start the worker thread: {e}");
            return EXIT_ERROR;
        }
    };
    let watcher = watcher::default_config_path()
        .and_then(ConfigWatcher::new)
        .and_then(|w| w.spawn(WATCH_DEBOUNCE, worker.sender()));
    let watcher = match watcher {
        Ok(w) => w,
        Err(e) => {
            eprintln!("kdetaskbarsync: could not watch the Plasma config: {e}");
            worker.shutdown();
            return EXIT_ERROR;
        }
    };
    eprintln!("kdetaskbarsync {} started", env!("CARGO_PKG_VERSION"));
    // Ends when the worker stops (and with it the observer holding the sender).
    for event in event_rx {
        eprintln!("kdetaskbarsync: {}", describe(&event));
    }
    watcher.stop();
    worker.shutdown();
    EXIT_IN_SYNC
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
        Command::Tray => tray_app::run(),
        Command::Headless => run_headless(),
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
        assert_eq!(args(&[]), Ok(Command::Tray));
        assert_eq!(args(&["--headless"]), Ok(Command::Headless));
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

Panel  Screen  Taskleiste  Tray     Starter  Monitor
179    0       Master      Master   –        –
104    1       ✓ synchron  – fehlt  –        –
79     2       ✓ synchron  – fehlt  –        –
";
        assert_eq!(table, expected);
        assert_eq!(exit_code_for(&report), EXIT_IN_SYNC);
    }

    #[test]
    fn renders_the_launcher_column() {
        let report = Report::parse(include_str!("../tests/fixtures/status_v2_synthetic.json"))
            .expect("fixture parses");
        let table = render_table(&report);
        assert!(table.contains("Starter"));
        // panel 10 is the legacy master and carries the kickoff launcher
        let lines: Vec<&str> = table.lines().collect();
        assert!(
            lines
                .iter()
                .any(|l| l.starts_with("10") && l.contains("Master"))
        );
    }

    #[test]
    fn describes_events_for_the_log() {
        let report = Report::parse(MIXED).expect("fixture parses");
        let status = |report: Report| AppEvent::Status {
            report,
            last_sync: None,
        };
        assert_eq!(
            describe(&status(Report::parse(LIVE).expect("parses"))),
            "status: all in sync"
        );
        assert!(describe(&status(report)).contains("differ or failed"));
        assert_eq!(describe(&AppEvent::AutoSync(false)), "auto-sync: off");
        assert_eq!(describe(&AppEvent::Error("x".into())), "error: x");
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
