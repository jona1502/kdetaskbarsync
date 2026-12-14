//! Desktop notification for a new release (`org.freedesktop.Notifications` on the session bus).
//!
//! The decision ([`should_notify`]) and the texts ([`texts`]) are pure. The D-Bus part runs on
//! its own short-lived thread per notification, so neither the UI nor the checker waits for
//! the notification server.

use std::collections::HashMap;
use std::io;
use std::thread;

use zbus::blocking::{Connection, MessageIterator};
use zbus::zvariant::Value;
use zbus::{MatchRule, message::Type};

use crate::update::{InstallMethod, Release};
use crate::updater::UpdateStatus;
use crate::view::install_hint;

const SERVICE: &str = "org.freedesktop.Notifications";
const PATH: &str = "/org/freedesktop/Notifications";
const APP_NAME: &str = "KDE Taskbar Sync";
/// Theme icon name and desktop file id (without `.desktop`) of the app.
const APP_ICON: &str = "kdetaskbarsync";
const ACTION_DEFAULT: &str = "default";

/// The tag to notify about, or `None`. A notification is due only when checks are on, a newer
/// release is available, and neither the ignored nor the already notified tag matches.
pub fn should_notify(
    status: &UpdateStatus,
    ignored: Option<&str>,
    notified: Option<&str>,
    update_check: bool,
) -> Option<String> {
    if !update_check {
        return None;
    }
    let UpdateStatus::Available { release, .. } = status else {
        return None;
    };
    let tag = release.tag.as_str();
    (ignored != Some(tag) && notified != Some(tag)).then(|| tag.to_string())
}

/// Summary and body of the notification.
pub fn texts(tag: &str, installed: &str, method: InstallMethod) -> (String, String) {
    (
        format!("Update verfügbar: {tag}"),
        format!("Installiert: {installed}. {}", install_hint(method)),
    )
}

/// Shows the notification on a background thread. Clicking it runs `on_click`. Failures
/// (no notification server) are only logged.
pub fn spawn(
    release: &Release,
    installed: &str,
    method: InstallMethod,
    on_click: impl FnOnce() + Send + 'static,
) -> io::Result<()> {
    let (summary, body) = texts(&release.tag, installed, method);
    thread::Builder::new()
        .name("notify".into())
        .spawn(move || {
            if let Err(e) = show_and_wait(&summary, &body, on_click) {
                eprintln!("kdetaskbarsync: update notification failed: {e}");
            }
        })
        .map(|_| ())
}

/// Sends the notification, then waits for it to be invoked or closed and ends.
fn show_and_wait(summary: &str, body: &str, on_click: impl FnOnce()) -> zbus::Result<()> {
    let conn = Connection::session()?;
    // Subscribe before sending, so a very fast click cannot be missed.
    let rule = MatchRule::builder()
        .msg_type(Type::Signal)
        .interface(SERVICE)?
        .path(PATH)?
        .build();
    let signals = MessageIterator::for_match_rule(rule, &conn, None)?;
    let id = notify(&conn, summary, body)?;
    for message in signals {
        let message = message?;
        let header = message.header();
        let body = message.body();
        match header.member().map(|m| m.as_str()) {
            Some("ActionInvoked") => {
                let (got, action): (u32, String) = body.deserialize()?;
                if got == id && action == ACTION_DEFAULT {
                    on_click();
                    // The server closes the notification next; do not wait for that.
                    return Ok(());
                }
            }
            Some("NotificationClosed") => {
                let (got, _reason): (u32, u32) = body.deserialize()?;
                if got == id {
                    return Ok(());
                }
            }
            _ => {}
        }
    }
    Ok(())
}

fn notify(conn: &Connection, summary: &str, body: &str) -> zbus::Result<u32> {
    let mut hints: HashMap<&str, Value<'_>> = HashMap::new();
    hints.insert("desktop-entry", Value::from(APP_ICON));
    let reply = conn.call_method(
        Some(SERVICE),
        PATH,
        Some(SERVICE),
        "Notify",
        &(
            APP_NAME,
            0u32,
            APP_ICON,
            summary,
            body,
            vec![ACTION_DEFAULT, "Ansehen"],
            hints,
            -1i32,
        ),
    )?;
    reply.body().deserialize()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::update::parse_version;

    fn available(tag: &str) -> UpdateStatus {
        UpdateStatus::Available {
            release: Release {
                tag: tag.into(),
                version: parse_version(tag).unwrap(),
                url: "https://github.com/jona1502/kdetaskbarsync/releases/tag/x".into(),
                body: String::new(),
            },
            checked_at: 1,
        }
    }

    #[test]
    fn notifies_for_a_new_available_release() {
        assert_eq!(
            should_notify(&available("v0.3.0"), None, None, true),
            Some("v0.3.0".to_string())
        );
        assert_eq!(
            should_notify(&available("v0.3.0"), Some("v0.2.5"), Some("v0.2.9"), true),
            Some("v0.3.0".to_string())
        );
    }

    #[test]
    fn stays_quiet_for_ignored_notified_or_disabled() {
        let st = available("v0.3.0");
        assert_eq!(should_notify(&st, Some("v0.3.0"), None, true), None);
        assert_eq!(should_notify(&st, None, Some("v0.3.0"), true), None);
        assert_eq!(should_notify(&st, None, None, false), None);
    }

    #[test]
    fn stays_quiet_without_an_available_release() {
        for st in [
            UpdateStatus::Unknown,
            UpdateStatus::Failed("offline".into()),
            UpdateStatus::UpToDate {
                checked_at: 1,
                ignored: None,
            },
        ] {
            assert_eq!(should_notify(&st, None, None, true), None);
        }
    }

    #[test]
    fn texts_name_the_versions_and_the_install_hint() {
        let (summary, body) = texts("v0.3.0", "0.2.0", InstallMethod::Pacman);
        assert_eq!(summary, "Update verfügbar: v0.3.0");
        assert!(body.starts_with("Installiert: 0.2.0. "));
        assert!(body.contains("pacman -U"));
    }

    /// Shows one real popup and waits for it to be clicked or closed. Run by hand:
    /// `cargo test notify::tests::live -- --ignored --nocapture`
    #[test]
    #[ignore = "shows a real desktop notification"]
    fn live() {
        let (summary, body) = texts("v9.9.9", "0.2.0", InstallMethod::Unknown);
        show_and_wait(&summary, &body, || eprintln!("clicked")).unwrap();
    }
}
