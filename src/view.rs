//! Pure conversion from app events to what the window and the tray show.
//!
//! Nothing here touches Slint, D-Bus or the clock (the caller passes `now`), so it is
//! unit-tested with the JSON fixtures.

use std::time::{Duration, SystemTime};

use crate::app::{AppEvent, FLIP_FLOP_PREFIX};
use crate::plasma::{Report, Status, WidgetResult};
use crate::state::SourceMode;
use crate::ui::{CellState, RowView, UpdateView, ViewState};
use crate::update::InstallMethod;
use crate::updater::UpdateStatus;

/// Shown while plasmashell is not reachable (or nothing was read yet).
pub const WAITING: &str = "Warte auf plasmashell…";

/// Display text of `PlasmaError::NotRunning`; used to tell "not up yet" from real errors.
const NOT_RUNNING: &str = "plasmashell is not running";

/// Maps one widget result to a table cell. A panel without such a widget is `Missing`.
pub fn cell_state(result: Option<&WidgetResult>) -> CellState {
    match result.map(|w| w.status) {
        None | Some(Status::Missing | Status::NoBaseline) => CellState::Missing,
        Some(Status::Master) => CellState::Master,
        Some(Status::InSync) => CellState::InSync,
        Some(Status::Differs) => CellState::Differs,
        Some(Status::Error) => CellState::Error,
    }
}

/// One table row per panel.
pub fn rows(report: &Report) -> Vec<RowView> {
    report
        .panel_rows()
        .into_iter()
        .map(|row| RowView {
            panel: row.panel.to_string(),
            screen: row.screen.to_string(),
            taskbar: cell_state(row.taskbar),
            tray: cell_state(row.tray),
            launcher: cell_state(row.launcher),
        })
        .collect()
}

/// Number of widgets that differ from the master or failed to read.
pub fn differing_widgets(report: &Report) -> usize {
    report
        .results
        .iter()
        .filter(|w| matches!(w.status, Status::Differs | Status::Error))
        .count()
}

/// "vor 5 s", "vor 3 min", ... The window has no wall-clock time because the standard
/// library cannot convert to local time (no tz crate), so it shows the age instead.
pub fn relative_time(ago: Duration) -> String {
    let secs = ago.as_secs();
    match secs {
        0..=4 => "gerade eben".to_string(),
        5..=59 => format!("vor {secs} s"),
        60..=3599 => format!("vor {} min", secs / 60),
        3600..=86399 => format!("vor {} h", secs / 3600),
        _ => format!("vor {} d", secs / 86400),
    }
}

/// True for the errors that mean "the sync did not work" (as opposed to a lost connection):
/// they stay visible while differences remain.
fn is_sync_failure(text: &str) -> bool {
    text.starts_with("sync: ")
        || text.starts_with("automatic sync")
        || text.starts_with(FLIP_FLOP_PREFIX)
}

fn describe_error(text: &str) -> String {
    if text.contains(NOT_RUNNING) {
        WAITING.to_string()
    } else {
        format!("Fehler: {text}")
    }
}

/// Hint under the update banner, depending on how the app was installed.
pub fn install_hint(method: InstallMethod) -> &'static str {
    match method {
        InstallMethod::Pacman => {
            "Installation über pacman: Paket aus dem Release mit `pacman -U` installieren"
        }
        InstallMethod::UserLocal | InstallMethod::Unknown => {
            "Neu bauen und installieren, siehe README"
        }
    }
}

/// The newer, not ignored release (its tag), if any. This is what the tray entry offers.
pub fn available_tag(status: &UpdateStatus) -> Option<&str> {
    match status {
        UpdateStatus::Available { release, .. } => Some(release.tag.as_str()),
        _ => None,
    }
}

/// Maps the checker status to the banner and the status line of the window.
/// `installed` is the running version without `v`, e.g. `0.2.0`.
pub fn update_view(status: &UpdateStatus, installed: &str, method: InstallMethod) -> UpdateView {
    match status {
        UpdateStatus::Unknown => UpdateView::default(),
        UpdateStatus::UpToDate {
            ignored: Some(release),
            ..
        } => UpdateView {
            status: format!("{} ist verfügbar (ignoriert)", release.tag),
            ..UpdateView::default()
        },
        UpdateStatus::UpToDate { ignored: None, .. } => UpdateView {
            status: format!("Aktuell (v{installed})"),
            ..UpdateView::default()
        },
        UpdateStatus::Available { release, .. } => UpdateView {
            banner_title: format!(
                "Update verfügbar: {} (installiert: {installed})",
                release.tag
            ),
            banner_hint: install_hint(method).to_string(),
            status: String::new(),
        },
        UpdateStatus::Failed(error) => UpdateView {
            status: format!("Prüfung fehlgeschlagen: {error}"),
            ..UpdateView::default()
        },
    }
}

/// Everything the window and the tray derive their content from.
#[derive(Debug, Clone, Default)]
pub struct ViewModel {
    report: Option<Report>,
    last_sync: Option<SystemTime>,
    /// Last error of the app worker, cleared by the next fitting status.
    error: Option<String>,
    /// Failure of the autostart switch, cleared by the next switch attempt.
    autostart_error: Option<String>,
    auto_sync: bool,
    autostart: bool,
    source_mode: SourceMode,
    /// (panel, screen) of the monitor the last change came from (any mode).
    last_source: Option<(String, String)>,
    /// Hint for the user (e.g. a conflict), shown in the message line.
    notice: Option<String>,
    update_check: bool,
    /// Banner and status line derived from the checker status.
    update: UpdateView,
    /// Tag of the newer, not ignored release (offered by the tray entry).
    update_tag: Option<String>,
    /// Failure of an update action (opening the release page), shown in the status line.
    update_error: Option<String>,
}

impl ViewModel {
    pub fn new(auto_sync: bool, autostart: bool) -> Self {
        Self {
            auto_sync,
            autostart,
            ..Self::default()
        }
    }

    /// Folds an event of the app worker into the model.
    pub fn apply(&mut self, event: AppEvent) {
        match event {
            AppEvent::Status { report, last_sync } => {
                // Errors of a failed sync stay while there is still something to fix;
                // everything else (e.g. plasmashell was not ready) is over with a status.
                let keep = self
                    .error
                    .as_deref()
                    .is_some_and(|e| is_sync_failure(e) && report.needs_sync());
                if !keep {
                    self.error = None;
                }
                self.last_sync = last_sync.or(self.last_sync);
                self.report = Some(report);
            }
            AppEvent::Error(text) => self.error = Some(text),
            AppEvent::AutoSync(on) => self.auto_sync = on,
            AppEvent::SourceMode(mode) => self.source_mode = mode,
            AppEvent::Notice(notice) => self.set_notice(notice),
            AppEvent::LastSource(source) => self.set_last_source(
                source.map(|(panel, screen)| (panel.to_string(), screen.to_string())),
            ),
        }
    }

    /// Records the state of the "Auf Updates prüfen" switch.
    #[allow(dead_code)] // wired up by the update UI
    pub fn set_update_check(&mut self, on: bool) {
        self.update_check = on;
    }

    /// Takes over what the update checker currently knows.
    #[allow(dead_code)] // wired up by the update UI
    pub fn set_update(&mut self, status: &UpdateStatus, installed: &str, method: InstallMethod) {
        self.update = update_view(status, installed, method);
        self.update_tag = available_tag(status).map(str::to_owned);
    }

    /// Sets or clears the failure of an update action; it replaces the status line.
    #[allow(dead_code)] // wired up by the update UI
    pub fn set_update_error(&mut self, error: Option<String>) {
        self.update_error = error;
    }

    /// Tag of the newer, not ignored release, if any.
    #[allow(dead_code)] // wired up by the update UI
    pub fn update_tag(&self) -> Option<&str> {
        self.update_tag.as_deref()
    }

    pub fn auto_sync(&self) -> bool {
        self.auto_sync
    }

    pub fn source_mode(&self) -> SourceMode {
        self.source_mode
    }

    /// Sets the monitor the last change came from.
    pub fn set_last_source(&mut self, source: Option<(String, String)>) {
        self.last_source = source;
    }

    /// Sets or clears the hint line.
    pub fn set_notice(&mut self, notice: Option<String>) {
        self.notice = notice;
    }

    /// Records the real autostart state (read from disk) after the switch was used.
    pub fn set_autostart(&mut self, enabled: bool, error: Option<String>) {
        self.autostart = enabled;
        self.autostart_error = error.map(|e| format!("Autostart: {e}"));
    }

    /// Re-reads the real autostart state without touching a pending error.
    pub fn refresh_autostart(&mut self, enabled: bool) {
        self.autostart = enabled;
    }

    /// Error line for the tray tooltip and the window (without autostart errors).
    fn status_error(&self) -> Option<String> {
        if let Some(e) = &self.error {
            return Some(describe_error(e));
        }
        match &self.report {
            None => Some(WAITING.to_string()),
            Some(report) => report.errors.first().map(|e| describe_error(e)),
        }
    }

    /// State for the window.
    pub fn view(&self, now: SystemTime) -> ViewState {
        let rows = self.report.as_ref().map(rows).unwrap_or_default();
        let master_label = match self.source_mode {
            SourceMode::Any => match &self.last_source {
                Some((panel, screen)) => {
                    format!("Letzte Änderung von: Panel {panel} · Screen {screen}")
                }
                None => "Quelle: jeder Monitor".to_string(),
            },
            SourceMode::Primary => match self.report.as_ref().and_then(|r| r.master.as_ref()) {
                Some(m) => format!("Master: Panel {} · Screen {}", m.panel, m.screen),
                None => "Master: –".to_string(),
            },
        };
        ViewState {
            master_label,
            rows,
            last_sync: self
                .last_sync
                .map(|t| relative_time(now.duration_since(t).unwrap_or_default())),
            message: self
                .autostart_error
                .clone()
                .or_else(|| self.notice.clone())
                .or_else(|| self.status_error()),
            auto_sync: self.auto_sync,
            autostart: self.autostart,
            source_any: self.source_mode == SourceMode::Any,
            update_check: self.update_check,
            update: UpdateView {
                status: self
                    .update_error
                    .clone()
                    .unwrap_or_else(|| self.update.status.clone()),
                ..self.update.clone()
            },
        }
    }

    /// Short status for the tray tooltip.
    pub fn tooltip(&self) -> String {
        if let Some(error) = self.status_error() {
            return error;
        }
        match self.report.as_ref().map(differing_widgets) {
            Some(0) | None => "Alles synchron".to_string(),
            Some(1) => "1 Widget weicht ab".to_string(),
            Some(n) => format!("{n} Widgets weichen ab"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIVE: &str = include_str!("../tests/fixtures/status_live.json");
    const MIXED: &str = include_str!("../tests/fixtures/sync_mixed.json");

    fn report(json: &str) -> Report {
        Report::parse(json).expect("fixture parses")
    }

    fn status(json: &str) -> AppEvent {
        AppEvent::Status {
            report: report(json),
            last_sync: None,
        }
    }

    fn model_with(event: AppEvent) -> ViewModel {
        let mut model = ViewModel::new(true, false);
        model.apply(event);
        model
    }

    fn primary(mut model: ViewModel) -> ViewModel {
        model.apply(AppEvent::SourceMode(SourceMode::Primary));
        model
    }

    fn row(panel: &str, screen: &str, taskbar: CellState, tray: CellState) -> RowView {
        RowView {
            panel: panel.into(),
            screen: screen.into(),
            taskbar,
            tray,
            launcher: CellState::Missing,
        }
    }

    fn release(tag: &str) -> crate::update::Release {
        crate::update::Release {
            tag: tag.into(),
            version: crate::update::parse_version(tag).expect("valid tag"),
            url: format!("https://github.com/jona1502/kdetaskbarsync/releases/tag/{tag}"),
            body: String::new(),
        }
    }

    #[test]
    fn update_view_covers_every_status() {
        let m = InstallMethod::Unknown;
        assert_eq!(
            update_view(&UpdateStatus::Unknown, "0.2.0", m),
            UpdateView::default()
        );
        let up_to_date = UpdateStatus::UpToDate {
            checked_at: 1,
            ignored: None,
        };
        let v = update_view(&up_to_date, "0.2.0", m);
        assert_eq!(v.status, "Aktuell (v0.2.0)");
        assert_eq!(v.banner_title, "");
        let ignored = UpdateStatus::UpToDate {
            checked_at: 1,
            ignored: Some(release("v0.3.0")),
        };
        let v = update_view(&ignored, "0.2.0", m);
        assert_eq!(v.status, "v0.3.0 ist verfügbar (ignoriert)");
        assert_eq!(v.banner_title, "");
        let available = UpdateStatus::Available {
            release: release("v0.3.0"),
            checked_at: 1,
        };
        let v = update_view(&available, "0.2.0", m);
        assert_eq!(
            v.banner_title,
            "Update verfügbar: v0.3.0 (installiert: 0.2.0)"
        );
        assert_eq!(v.banner_hint, "Neu bauen und installieren, siehe README");
        assert_eq!(v.status, "");
        let v = update_view(&UpdateStatus::Failed("offline".into()), "0.2.0", m);
        assert_eq!(v.status, "Prüfung fehlgeschlagen: offline");
        assert_eq!(v.banner_title, "");
    }

    #[test]
    fn model_shows_update_state_and_action_errors() {
        let mut model = ViewModel::new(true, false);
        let now = SystemTime::UNIX_EPOCH;
        assert!(!model.view(now).update_check);
        model.set_update_check(true);
        model.set_update(
            &UpdateStatus::Available {
                release: release("v0.3.0"),
                checked_at: 1,
            },
            "0.2.0",
            InstallMethod::Pacman,
        );
        let view = model.view(now);
        assert!(view.update_check);
        assert!(view.update.banner_title.contains("v0.3.0"));
        assert_eq!(model.update_tag(), Some("v0.3.0"));
        model.set_update_error(Some("xdg-open: nicht gefunden".into()));
        assert_eq!(model.view(now).update.status, "xdg-open: nicht gefunden");
        model.set_update_error(None);
        assert_eq!(model.view(now).update.status, "");
    }

    #[test]
    fn install_hint_depends_on_the_install_method() {
        assert!(install_hint(InstallMethod::Pacman).contains("pacman -U"));
        assert_eq!(
            install_hint(InstallMethod::UserLocal),
            install_hint(InstallMethod::Unknown)
        );
        assert!(install_hint(InstallMethod::UserLocal).contains("README"));
    }

    #[test]
    fn only_a_not_ignored_release_is_offered() {
        let available = UpdateStatus::Available {
            release: release("v0.3.0"),
            checked_at: 1,
        };
        assert_eq!(available_tag(&available), Some("v0.3.0"));
        let ignored = UpdateStatus::UpToDate {
            checked_at: 1,
            ignored: Some(release("v0.3.0")),
        };
        assert_eq!(available_tag(&ignored), None);
        assert_eq!(available_tag(&UpdateStatus::Unknown), None);
    }

    #[test]
    fn live_report_becomes_rows() {
        assert_eq!(
            rows(&report(LIVE)),
            vec![
                row("179", "0", CellState::Master, CellState::Master),
                row("104", "1", CellState::InSync, CellState::Missing),
                row("79", "2", CellState::InSync, CellState::Missing),
            ]
        );
    }

    #[test]
    fn mixed_report_maps_every_state() {
        let rows = rows(&report(MIXED));
        assert_eq!(
            rows[1],
            row("104", "1", CellState::Differs, CellState::Differs)
        );
        assert_eq!(
            rows[3],
            row("90", "3", CellState::Error, CellState::Missing)
        );
    }

    #[test]
    fn widget_type_the_panel_lacks_is_missing() {
        // Panel 90 has a task manager but no tray entry at all in the report.
        assert_eq!(cell_state(None), CellState::Missing);
    }

    #[test]
    fn view_of_live_status() {
        let model = primary(model_with(status(LIVE)));
        let view = model.view(SystemTime::now());
        assert_eq!(view.master_label, "Master: Panel 179 · Screen 0");
        assert_eq!(view.rows.len(), 3);
        assert_eq!(view.last_sync, None);
        assert_eq!(view.message, None);
        assert!(view.auto_sync);
        assert!(!view.autostart);
        assert_eq!(model.tooltip(), "Alles synchron");
    }

    #[test]
    fn before_the_first_status_it_waits() {
        let model = primary(ViewModel::new(false, true));
        let view = model.view(SystemTime::now());
        assert_eq!(view.master_label, "Master: –");
        assert!(view.rows.is_empty());
        assert_eq!(view.message.as_deref(), Some(WAITING));
        assert!(!view.auto_sync);
        assert!(view.autostart);
        assert_eq!(model.tooltip(), WAITING);
    }

    #[test]
    fn differing_widgets_show_in_tooltip() {
        let model = model_with(status(MIXED));
        // 104 taskbar + 104 tray differ, 90 taskbar failed.
        assert_eq!(differing_widgets(&report(MIXED)), 3);
        // The report also carries a script error, which wins in the tooltip.
        assert!(model.tooltip().starts_with("Fehler: panel 90 widget 91"));

        let mut one = report(LIVE);
        one.results[2].status = Status::Differs;
        let model = model_with(AppEvent::Status {
            report: one.clone(),
            last_sync: None,
        });
        assert_eq!(model.tooltip(), "1 Widget weicht ab");
        one.results[4].status = Status::Differs;
        let model = model_with(AppEvent::Status {
            report: one,
            last_sync: None,
        });
        assert_eq!(model.tooltip(), "2 Widgets weichen ab");
    }

    #[test]
    fn error_is_shown_and_cleared_by_next_status() {
        let mut model = model_with(status(LIVE));
        model.apply(AppEvent::Error("D-Bus connection failed: boom".into()));
        assert_eq!(model.tooltip(), "Fehler: D-Bus connection failed: boom");
        assert_eq!(
            model.view(SystemTime::now()).message.as_deref(),
            Some("Fehler: D-Bus connection failed: boom")
        );
        model.apply(status(LIVE));
        assert_eq!(model.view(SystemTime::now()).message, None);
        assert_eq!(model.tooltip(), "Alles synchron");
    }

    #[test]
    fn plasmashell_not_running_reads_as_waiting() {
        let mut model = ViewModel::new(true, false);
        model.apply(AppEvent::Error("plasmashell is not running".into()));
        assert_eq!(model.tooltip(), WAITING);
    }

    #[test]
    fn sync_failure_stays_while_differences_remain() {
        let mut differs = report(LIVE);
        differs.results[2].status = Status::Differs;
        let differs = AppEvent::Status {
            report: differs,
            last_sync: None,
        };
        let mut model = ViewModel::new(true, false);
        model.apply(AppEvent::Error("sync: boom".into()));
        model.apply(differs);
        assert_eq!(model.tooltip(), "Fehler: sync: boom");
        model.apply(status(LIVE));
        assert_eq!(model.tooltip(), "Alles synchron");
    }

    #[test]
    fn last_sync_is_kept_and_shown_relative() {
        let synced = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000);
        let mut model = model_with(AppEvent::Status {
            report: report(LIVE),
            last_sync: Some(synced),
        });
        model.apply(status(LIVE));
        let view = model.view(synced + Duration::from_secs(30));
        assert_eq!(view.last_sync.as_deref(), Some("vor 30 s"));
        let view = model.view(synced + Duration::from_secs(300));
        assert_eq!(view.last_sync.as_deref(), Some("vor 5 min"));
        // A clock that went backwards must not panic.
        let view = model.view(synced - Duration::from_secs(5));
        assert_eq!(view.last_sync.as_deref(), Some("gerade eben"));
    }

    #[test]
    fn relative_time_steps() {
        assert_eq!(relative_time(Duration::from_secs(0)), "gerade eben");
        assert_eq!(relative_time(Duration::from_secs(5)), "vor 5 s");
        assert_eq!(relative_time(Duration::from_secs(59)), "vor 59 s");
        assert_eq!(relative_time(Duration::from_secs(60)), "vor 1 min");
        assert_eq!(relative_time(Duration::from_secs(3599)), "vor 59 min");
        assert_eq!(relative_time(Duration::from_secs(7200)), "vor 2 h");
        assert_eq!(relative_time(Duration::from_secs(3 * 86400)), "vor 3 d");
    }

    #[test]
    fn auto_sync_event_and_autostart_error() {
        let mut model = model_with(status(LIVE));
        model.apply(AppEvent::AutoSync(false));
        assert!(!model.auto_sync());
        model.set_autostart(false, Some("permission denied".into()));
        let view = model.view(SystemTime::now());
        assert_eq!(
            view.message.as_deref(),
            Some("Autostart: permission denied")
        );
        assert!(!view.auto_sync);
        // The tooltip is about syncing, not about autostart.
        assert_eq!(model.tooltip(), "Alles synchron");
        model.set_autostart(true, None);
        let view = model.view(SystemTime::now());
        assert_eq!(view.message, None);
        assert!(view.autostart);
    }

    #[test]
    fn any_mode_labels_the_source() {
        let mut model = model_with(status(LIVE));
        let view = model.view(SystemTime::now());
        assert_eq!(view.master_label, "Quelle: jeder Monitor");
        assert!(view.source_any);
        model.set_last_source(Some(("104".into(), "1".into())));
        assert_eq!(
            model.view(SystemTime::now()).master_label,
            "Letzte Änderung von: Panel 104 · Screen 1"
        );
        // Without any report the any-mode label is the same.
        assert_eq!(
            ViewModel::new(true, false)
                .view(SystemTime::now())
                .master_label,
            "Quelle: jeder Monitor"
        );
    }

    #[test]
    fn primary_mode_keeps_master_label() {
        let mut model = primary(model_with(status(LIVE)));
        model.set_last_source(Some(("104".into(), "1".into())));
        let view = model.view(SystemTime::now());
        assert_eq!(view.master_label, "Master: Panel 179 · Screen 0");
        assert!(!view.source_any);
        assert_eq!(model.source_mode(), SourceMode::Primary);
    }

    #[test]
    fn notice_shows_in_message_line() {
        let mut model = model_with(status(LIVE));
        model.set_notice(Some("Konflikt: zwei Monitore geändert".into()));
        let view = model.view(SystemTime::now());
        assert_eq!(
            view.message.as_deref(),
            Some("Konflikt: zwei Monitore geändert")
        );
        // The tooltip is not affected.
        assert_eq!(model.tooltip(), "Alles synchron");
        // An autostart error wins over the notice.
        model.set_autostart(false, Some("denied".into()));
        assert_eq!(
            model.view(SystemTime::now()).message.as_deref(),
            Some("Autostart: denied")
        );
        model.set_autostart(false, None);
        model.set_notice(None);
        assert_eq!(model.view(SystemTime::now()).message, None);
    }

    #[test]
    fn notice_and_last_source_events_feed_the_view() {
        let mut model = model_with(status(LIVE));
        model.apply(AppEvent::LastSource(Some((104, 1))));
        model.apply(AppEvent::Notice(Some("Konflikt bei Taskleiste".into())));
        let view = model.view(SystemTime::now());
        assert_eq!(
            view.master_label,
            "Letzte Änderung von: Panel 104 · Screen 1"
        );
        assert_eq!(view.message.as_deref(), Some("Konflikt bei Taskleiste"));
        model.apply(AppEvent::LastSource(None));
        model.apply(AppEvent::Notice(None));
        let view = model.view(SystemTime::now());
        assert_eq!(view.master_label, "Quelle: jeder Monitor");
        assert_eq!(view.message, None);
    }

    #[test]
    fn flip_flop_error_stays_while_something_differs() {
        let mut model = model_with(status(LIVE));
        model.apply(AppEvent::Error(format!(
            "{FLIP_FLOP_PREFIX} zwischen Panel 1 und 2"
        )));
        model.apply(status(MIXED));
        assert!(model.tooltip().starts_with("Fehler: Sync schwingt"));
        model.apply(status(LIVE));
        assert_eq!(model.tooltip(), "Alles synchron");
    }

    #[test]
    fn source_mode_event_switches_the_view() {
        let mut model = model_with(status(LIVE));
        model.apply(AppEvent::SourceMode(SourceMode::Primary));
        assert!(!model.view(SystemTime::now()).source_any);
        model.apply(AppEvent::SourceMode(SourceMode::Any));
        assert!(model.view(SystemTime::now()).source_any);
    }
}
