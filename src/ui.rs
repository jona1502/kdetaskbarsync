//! Main window: view model, commands and the Slint controller.
//!
//! The module is self-contained on purpose. It defines its own small
//! view-model types so that the rest of the app only has to convert its
//! state (e.g. the Plasma report) into a [`ViewState`] and listen for
//! [`UiCommand`]s.

/// Slint-generated types live in their own module to avoid clashing with the
/// view-model types below (e.g. `CellState`).
mod generated {
    slint::include_modules!();
}

/// State of one table cell (taskbar or tray of a panel).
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
}

/// User actions, from the window as well as from the tray.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UiCommand {
    /// Sync immediately, even if auto-sync is off.
    SyncNow,
    SetAutoSync(bool),
    SetAutostart(bool),
    Quit,
    /// Show (and raise) the main window.
    ShowWindow,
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
        };
        let data = generated::RowData::from(row);
        assert_eq!(data.panel.as_str(), "104");
        assert_eq!(data.screen.as_str(), "1");
        assert_eq!(data.taskbar, generated::CellState::InSync);
        assert_eq!(data.tray, generated::CellState::Differs);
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
