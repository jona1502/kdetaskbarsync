//! Main window: view model, commands and the Slint controller.
//!
//! The module is self-contained on purpose. It defines its own small
//! view-model types so that the rest of the app only has to convert its
//! state (e.g. the Plasma report) into a [`ViewState`] and listen for
//! [`UiCommand`]s.

use std::sync::mpsc::Sender;

use crate::state::SourceMode;
use slint::{ComponentHandle, ModelRc, VecModel, Weak};

/// Slint-generated types live in their own module to avoid clashing with the
/// view-model types below (e.g. `CellState`).
mod generated {
    slint::include_modules!();
}

/// The window never grows taller than this by itself (logical pixels); beyond it scrolls.
const MAX_AUTO_HEIGHT: f32 = 900.0;

/// State of one table cell (taskbar, tray, launcher or monitors of a panel).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CellState {
    /// This panel is the master; it is the reference for all others.
    Master,
    /// Same content as the master.
    InSync,
    /// Differs from the master.
    Differs,
    /// The panel has no such applet.
    Missing,
    /// Reading the state failed.
    Error,
}

/// One table row, i.e. one panel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RowView {
    pub panel: String,
    pub screen: String,
    pub taskbar: CellState,
    pub tray: CellState,
    pub launcher: CellState,
    /// Aggregated state of all system monitor widgets of the panel.
    pub monitor: CellState,
    /// Text of the monitor cell (carries the count, e.g. "✓ 3 synchron").
    pub monitor_text: String,
}

/// Update banner and status line of the window. Empty strings hide the element.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct UpdateView {
    /// Headline of the banner; the banner is hidden when empty.
    pub banner_title: String,
    /// How to install the update.
    pub banner_hint: String,
    /// Result of the last check, e.g. "Aktuell (v0.2.0)".
    pub status: String,
}

/// Everything the window displays. Sent as a whole on every update.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ViewState {
    /// Line above the table, e.g. "Master: Screen 0 (DP-1)".
    pub master_label: String,
    pub rows: Vec<RowView>,
    /// Preformatted time of the last sync, `None` if there was none yet.
    pub last_sync: Option<String>,
    /// Status or error line; hidden when `None`.
    pub message: Option<String>,
    pub auto_sync: bool,
    pub autostart: bool,
    /// True: a change on any monitor counts (source mode "any").
    pub source_any: bool,
    /// State of the "Auf Updates prüfen" switch.
    pub update_check: bool,
    pub update: UpdateView,
}

/// User actions, from the window as well as from the tray.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UiCommand {
    /// Sync immediately, even if auto-sync is off.
    SyncNow,
    SetAutoSync(bool),
    SetSourceMode(SourceMode),
    SetAutostart(bool),
    /// Switch the automatic update check on or off.
    SetUpdateCheck(bool),
    /// Look for a new release now. The result shows up in the window.
    CheckForUpdates,
    /// Open the page of the available release (read from the checker, not carried here).
    OpenRelease,
    /// Ignore the available release.
    IgnoreRelease,
    Quit,
    /// Show (and raise) the main window.
    ShowWindow,
}

/// Owns the Slint window. Must live on the main thread; other threads talk to
/// it through a [`UiHandle`].
pub struct Ui {
    window: generated::MainWindow,
}

impl Ui {
    /// Creates the window (hidden). User actions are sent to `commands`,
    /// converted via `T::from(UiCommand)`.
    pub fn new<T>(commands: Sender<T>) -> Result<Self, slint::PlatformError>
    where
        T: From<UiCommand> + 'static,
    {
        let window = generated::MainWindow::new()?;

        // Wayland app_id: lets the compositor match the window to
        // `kdetaskbarsync.desktop` (icon, grouping). Needs the backend context that
        // creating the window just initialised, and must precede the first `show`.
        slint::set_xdg_app_id("kdetaskbarsync")?;

        // Closing the window only hides it; the app lives on in the tray.
        window
            .window()
            .on_close_requested(|| slint::CloseRequestResponse::HideWindow);

        // A send only fails if the receiver is gone, i.e. the app is shutting down.
        let tx = commands.clone();
        window.on_sync_now(move || {
            let _ = tx.send(UiCommand::SyncNow.into());
        });
        let tx = commands.clone();
        window.on_auto_sync_toggled(move |on| {
            let _ = tx.send(UiCommand::SetAutoSync(on).into());
        });
        let tx = commands.clone();
        window.on_source_any_toggled(move |any| {
            let mode = if any {
                SourceMode::Any
            } else {
                SourceMode::Primary
            };
            let _ = tx.send(UiCommand::SetSourceMode(mode).into());
        });
        let tx = commands.clone();
        window.on_autostart_toggled(move |on| {
            let _ = tx.send(UiCommand::SetAutostart(on).into());
        });
        let tx = commands.clone();
        window.on_update_check_toggled(move |on| {
            let _ = tx.send(UiCommand::SetUpdateCheck(on).into());
        });
        let tx = commands.clone();
        window.on_check_updates(move || {
            let _ = tx.send(UiCommand::CheckForUpdates.into());
        });
        let tx = commands.clone();
        window.on_open_release(move || {
            let _ = tx.send(UiCommand::OpenRelease.into());
        });
        // Content that grows (banner, table rows) must not end up behind the scroll bar: make
        // a window that is too short taller. A user who shrinks the window is left alone,
        // because this only runs when the needed height itself changes.
        let weak = window.as_weak();
        window.on_needed_height_changed(move |needed| {
            let Some(window) = weak.upgrade() else { return };
            let scale = window.window().scale_factor();
            let size = window.window().size();
            let (width, height) = (size.width as f32 / scale, size.height as f32 / scale);
            if height < needed {
                window
                    .window()
                    .set_size(slint::LogicalSize::new(width, needed.min(MAX_AUTO_HEIGHT)));
            }
        });
        window.on_ignore_release(move || {
            let _ = commands.send(UiCommand::IgnoreRelease.into());
        });

        Ok(Self { window })
    }

    /// Returns a thread-safe handle to this window.
    pub fn handle(&self) -> UiHandle {
        UiHandle {
            window: self.window.as_weak(),
        }
    }

    /// Shows the window (on the main thread, before or while running).
    pub fn show(&self) -> Result<(), slint::PlatformError> {
        self.window.show()
    }

    /// Runs the event loop until [`UiHandle::quit`] is called. Keeps running
    /// while the window is hidden.
    pub fn run(&self) -> Result<(), slint::PlatformError> {
        slint::run_event_loop_until_quit()
    }
}

/// Cheap, cloneable, `Send` handle to the window for use from any thread.
/// All methods queue work on the UI thread and fail only if the event loop
/// has already terminated.
#[derive(Clone)]
pub struct UiHandle {
    window: Weak<generated::MainWindow>,
}

impl UiHandle {
    /// Replaces everything the window displays.
    pub fn update(&self, state: ViewState) -> Result<(), slint::EventLoopError> {
        self.run_on_window(move |window| {
            let rows: Vec<generated::RowData> = state.rows.into_iter().map(Into::into).collect();
            window.set_master_label(state.master_label.into());
            window.set_rows(ModelRc::new(VecModel::from(rows)));
            window.set_last_sync(state.last_sync.unwrap_or_default().into());
            window.set_message(state.message.unwrap_or_default().into());
            window.set_auto_sync(state.auto_sync);
            window.set_autostart(state.autostart);
            window.set_source_any(state.source_any);
            window.set_update_check(state.update_check);
            window.set_update_banner_title(state.update.banner_title.into());
            window.set_update_banner_hint(state.update.banner_hint.into());
            window.set_update_status(state.update.status.into());
        })
    }

    /// Shows the window if it is hidden.
    pub fn show(&self) -> Result<(), slint::EventLoopError> {
        self.run_on_window(|window| {
            if let Err(err) = window.show() {
                eprintln!("ui: cannot show window: {err}");
            }
        })
    }

    /// Stops the event loop, which makes [`Ui::run`] return.
    pub fn quit(&self) -> Result<(), slint::EventLoopError> {
        slint::invoke_from_event_loop(|| {
            let _ = slint::quit_event_loop();
        })
    }

    fn run_on_window(
        &self,
        f: impl FnOnce(&generated::MainWindow) + Send + 'static,
    ) -> Result<(), slint::EventLoopError> {
        let weak = self.window.clone();
        slint::invoke_from_event_loop(move || {
            if let Some(window) = weak.upgrade() {
                f(&window);
            }
        })
    }
}

impl From<CellState> for generated::CellState {
    fn from(state: CellState) -> Self {
        match state {
            CellState::Master => Self::Master,
            CellState::InSync => Self::InSync,
            CellState::Differs => Self::Differs,
            CellState::Missing => Self::Missing,
            CellState::Error => Self::Error,
        }
    }
}

impl From<RowView> for generated::RowData {
    fn from(row: RowView) -> Self {
        Self {
            panel: row.panel.into(),
            screen: row.screen.into(),
            taskbar: row.taskbar.into(),
            tray: row.tray.into(),
            launcher: row.launcher.into(),
            monitor: row.monitor.into(),
            monitor_text: row.monitor_text.into(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn row_converts_to_slint_row() {
        let row = RowView {
            panel: "104".into(),
            screen: "1".into(),
            taskbar: CellState::InSync,
            tray: CellState::Differs,
            launcher: CellState::Master,
            monitor: CellState::Differs,
            monitor_text: "⚠ 1 von 3 weicht ab".into(),
        };
        let data = generated::RowData::from(row);
        assert_eq!(data.panel.as_str(), "104");
        assert_eq!(data.screen.as_str(), "1");
        assert_eq!(data.taskbar, generated::CellState::InSync);
        assert_eq!(data.tray, generated::CellState::Differs);
        assert_eq!(data.launcher, generated::CellState::Master);
        assert_eq!(data.monitor, generated::CellState::Differs);
        assert_eq!(data.monitor_text.as_str(), "⚠ 1 von 3 weicht ab");
    }

    #[test]
    fn every_cell_state_has_a_slint_counterpart() {
        let all = [
            (CellState::Master, generated::CellState::Master),
            (CellState::InSync, generated::CellState::InSync),
            (CellState::Differs, generated::CellState::Differs),
            (CellState::Missing, generated::CellState::Missing),
            (CellState::Error, generated::CellState::Error),
        ];
        for (ours, theirs) in all {
            assert_eq!(generated::CellState::from(ours), theirs);
        }
    }
}
