//! System tray icon (StatusNotifierItem) built on ksni.
//!
//! ksni runs on its own thread. Clicks are reported as [`UiCommand`]s; the
//! returned [`TrayHandle`] updates icon and tooltip from any thread.

use std::sync::mpsc::Sender;

use ksni::blocking::{Handle, TrayMethods};
use ksni::menu::{CheckmarkItem, StandardItem};
use ksni::{MenuItem, Status, ToolTip, Tray};

use crate::icons::{self, ICON_ACTIVE, ICON_PAUSED};
use crate::state::SourceMode;
use crate::ui::UiCommand;

const TITLE: &str = "KDE Taskbar Sync";

/// Theme root with the bundled icons; empty (theme icons only) if it cannot be written.
fn theme_path() -> String {
    match icons::install() {
        Ok(root) => root.to_string_lossy().into_owned(),
        Err(e) => {
            eprintln!("kdetaskbarsync: cannot install the tray icons: {e}");
            String::new()
        }
    }
}

type Notify = Box<dyn Fn(UiCommand) + Send>;

struct SyncTray {
    auto_sync: bool,
    source_any: bool,
    status: String,
    /// Tag of a newer, not ignored release, e.g. `v0.3.0`.
    update_tag: Option<String>,
    notify: Notify,
    /// Extra icon theme root with the bundled icons (see [`crate::icons`]).
    icon_theme_path: String,
}

impl SyncTray {
    fn send(&self, command: UiCommand) {
        (self.notify)(command);
    }
}

impl Tray for SyncTray {
    fn id(&self) -> String {
        "kdetaskbarsync".into()
    }

    fn title(&self) -> String {
        TITLE.into()
    }

    fn status(&self) -> Status {
        Status::Active
    }

    fn icon_name(&self) -> String {
        if self.auto_sync {
            ICON_ACTIVE
        } else {
            ICON_PAUSED
        }
        .into()
    }

    fn icon_theme_path(&self) -> String {
        self.icon_theme_path.clone()
    }

    fn tool_tip(&self) -> ToolTip {
        let description = match &self.update_tag {
            Some(tag) => format!("{}\nUpdate {tag} verfügbar", self.status),
            None => self.status.clone(),
        };
        ToolTip {
            title: TITLE.into(),
            description,
            icon_name: String::new(),
            icon_pixmap: Vec::new(),
        }
    }

    /// Left click.
    fn activate(&mut self, _x: i32, _y: i32) {
        self.send(UiCommand::ShowWindow);
    }

    fn menu(&self) -> Vec<MenuItem<Self>> {
        let mut items: Vec<MenuItem<Self>> = vec![
            StandardItem {
                label: "Öffnen".into(),
                icon_name: "window".into(),
                activate: Box::new(|tray: &mut Self| tray.send(UiCommand::ShowWindow)),
                ..Default::default()
            }
            .into(),
            StandardItem {
                label: "Jetzt syncen".into(),
                icon_name: "view-refresh".into(),
                activate: Box::new(|tray: &mut Self| tray.send(UiCommand::SyncNow)),
                ..Default::default()
            }
            .into(),
        ];
        if let Some(tag) = &self.update_tag {
            // The window shows the banner with the release actions.
            items.push(
                StandardItem {
                    label: format!("Update auf {tag} verfügbar…"),
                    icon_name: "update-none".into(),
                    activate: Box::new(|tray: &mut Self| tray.send(UiCommand::ShowWindow)),
                    ..Default::default()
                }
                .into(),
            );
        }
        items.extend([
            CheckmarkItem {
                label: "Automatisch syncen".into(),
                checked: self.auto_sync,
                activate: Box::new(|tray: &mut Self| {
                    // Flip locally right away; the app confirms via set_auto_sync.
                    tray.auto_sync = !tray.auto_sync;
                    tray.send(UiCommand::SetAutoSync(tray.auto_sync));
                }),
                ..Default::default()
            }
            .into(),
            CheckmarkItem {
                label: "Jeder Monitor als Quelle".into(),
                checked: self.source_any,
                activate: Box::new(|tray: &mut Self| {
                    // Flip locally right away; the app confirms via set_source_any.
                    tray.source_any = !tray.source_any;
                    let mode = if tray.source_any {
                        SourceMode::Any
                    } else {
                        SourceMode::Primary
                    };
                    tray.send(UiCommand::SetSourceMode(mode));
                }),
                ..Default::default()
            }
            .into(),
            MenuItem::Separator,
            StandardItem {
                label: "Beenden".into(),
                icon_name: "application-exit".into(),
                activate: Box::new(|tray: &mut Self| tray.send(UiCommand::Quit)),
                ..Default::default()
            }
            .into(),
        ]);
        items
    }
}

/// Cloneable handle to the running tray icon, usable from any thread.
#[derive(Clone)]
pub struct TrayHandle {
    handle: Handle<SyncTray>,
}

impl TrayHandle {
    /// Starts the tray on its own thread. Clicks are sent to `commands`,
    /// converted via `T::from(UiCommand)`.
    pub fn spawn<T>(
        auto_sync: bool,
        source_any: bool,
        commands: Sender<T>,
    ) -> Result<Self, ksni::Error>
    where
        T: From<UiCommand> + Send + 'static,
    {
        let tray = SyncTray {
            auto_sync,
            source_any,
            status: String::new(),
            update_tag: None,
            // A send only fails if the receiver is gone, i.e. the app is shutting down.
            notify: Box::new(move |command| {
                let _ = commands.send(command.into());
            }),
            icon_theme_path: theme_path(),
        };
        let handle = tray.spawn()?;
        Ok(Self { handle })
    }

    /// Reflects the auto-sync state in the menu checkmark and the icon.
    pub fn set_auto_sync(&self, on: bool) {
        self.handle.update(|tray| tray.auto_sync = on);
    }

    /// Reflects the source mode in the menu checkmark.
    pub fn set_source_any(&self, on: bool) {
        self.handle.update(|tray| tray.source_any = on);
    }

    /// Shows or hides the update entry (`Some(tag)` of a newer, not ignored release).
    #[allow(dead_code)] // wired up by the update UI
    pub fn set_update(&self, tag: Option<&str>) {
        let tag = tag.map(str::to_owned);
        self.handle.update(move |tray| tray.update_tag = tag);
    }

    /// Sets the tooltip body: a short status or the last error.
    pub fn set_status(&self, text: &str) {
        self.handle.update(|tray| tray.status = text.to_owned());
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;

    use super::*;

    fn tray(auto_sync: bool) -> (SyncTray, mpsc::Receiver<UiCommand>) {
        let (tx, rx) = mpsc::channel();
        let tray = SyncTray {
            auto_sync,
            source_any: true,
            status: String::new(),
            update_tag: None,
            notify: Box::new(move |command| {
                let _ = tx.send(command);
            }),
            icon_theme_path: String::new(),
        };
        (tray, rx)
    }

    /// Runs the activate callback of the menu entry at `index`.
    fn click(tray: &mut SyncTray, index: usize) {
        match tray.menu().remove(index) {
            MenuItem::Standard(item) => (item.activate)(tray),
            MenuItem::Checkmark(item) => (item.activate)(tray),
            _ => panic!("menu entry {index} is not clickable"),
        }
    }

    #[test]
    fn left_click_shows_window() {
        let (mut tray, rx) = tray(true);
        tray.activate(0, 0);
        assert_eq!(rx.try_recv(), Ok(UiCommand::ShowWindow));
    }

    #[test]
    fn menu_entries_send_commands() {
        let (mut tray, rx) = tray(true);
        click(&mut tray, 0);
        click(&mut tray, 1);
        click(&mut tray, 5);
        assert_eq!(rx.try_recv(), Ok(UiCommand::ShowWindow));
        assert_eq!(rx.try_recv(), Ok(UiCommand::SyncNow));
        assert_eq!(rx.try_recv(), Ok(UiCommand::Quit));
    }

    #[test]
    fn update_entry_follows_sync_and_opens_the_window() {
        let (mut tray, rx) = tray(true);
        assert_eq!(tray.menu().len(), 6);
        tray.update_tag = Some("v0.3.0".into());
        let menu = tray.menu();
        assert_eq!(menu.len(), 7);
        assert!(matches!(&menu[1], MenuItem::Standard(i) if i.label == "Jetzt syncen"));
        assert!(
            matches!(&menu[2], MenuItem::Standard(i) if i.label == "Update auf v0.3.0 verfügbar…")
        );
        click(&mut tray, 2);
        assert_eq!(rx.try_recv(), Ok(UiCommand::ShowWindow));
        // Everything after the entry moves down by one, "Beenden" stays last.
        assert!(
            matches!(&tray.menu()[3], MenuItem::Checkmark(c) if c.label == "Automatisch syncen")
        );
        click(&mut tray, 6);
        assert_eq!(rx.try_recv(), Ok(UiCommand::Quit));
        assert!(matches!(tray.menu()[5], MenuItem::Separator));
    }

    #[test]
    fn tooltip_mentions_the_update() {
        let (mut tray, _rx) = tray(true);
        tray.status = "Alles synchron".into();
        tray.update_tag = Some("v0.3.0".into());
        assert_eq!(
            tray.tool_tip().description,
            "Alles synchron\nUpdate v0.3.0 verfügbar"
        );
    }

    #[test]
    fn auto_sync_checkmark_toggles_and_notifies() {
        let (mut tray, rx) = tray(true);
        click(&mut tray, 2);
        assert!(!tray.auto_sync);
        assert_eq!(rx.try_recv(), Ok(UiCommand::SetAutoSync(false)));
        click(&mut tray, 2);
        assert_eq!(rx.try_recv(), Ok(UiCommand::SetAutoSync(true)));
    }

    #[test]
    fn source_mode_checkmark_toggles_and_notifies() {
        let (mut tray, rx) = tray(true);
        assert!(matches!(&tray.menu()[3], MenuItem::Checkmark(c) if c.checked));
        click(&mut tray, 3);
        assert!(!tray.source_any);
        assert_eq!(
            rx.try_recv(),
            Ok(UiCommand::SetSourceMode(SourceMode::Primary))
        );
        click(&mut tray, 3);
        assert_eq!(rx.try_recv(), Ok(UiCommand::SetSourceMode(SourceMode::Any)));
        assert!(matches!(tray.menu()[4], MenuItem::Separator));
    }

    #[test]
    fn icon_and_checkmark_follow_auto_sync() {
        let (on, _rx) = tray(true);
        let (off, _rx2) = tray(false);
        assert_eq!(on.icon_name(), ICON_ACTIVE);
        assert_eq!(off.icon_name(), ICON_PAUSED);
        assert!(matches!(&on.menu()[2], MenuItem::Checkmark(c) if c.checked));
        assert!(matches!(&off.menu()[2], MenuItem::Checkmark(c) if !c.checked));
    }

    #[test]
    fn tooltip_shows_status() {
        let (mut tray, _rx) = tray(true);
        tray.status = "Fehler: plasmashell nicht erreichbar".into();
        assert_eq!(tray.tool_tip().description, tray.status);
    }
}
