//! Single-instance guard over the session bus.
//!
//! The first instance owns a well-known name and serves a tiny interface with one method,
//! `Show`. A second instance fails to get the name, calls `Show` on the first one and exits.

use std::sync::mpsc::Sender;

use zbus::blocking::Connection;
use zbus::blocking::connection::Builder;
use zbus::fdo::RequestNameFlags;

use crate::ui::UiCommand;

/// Well-known bus name; also the interface name.
pub const BUS_NAME: &str = "io.github.jona1502.KdeTaskbarSync";
const OBJECT_PATH: &str = "/io/github/jona1502/KdeTaskbarSync";

/// The object served by the first instance.
struct Service {
    show: Box<dyn Fn() + Send + Sync>,
}

#[zbus::interface(name = "io.github.jona1502.KdeTaskbarSync")]
impl Service {
    /// Asks the running instance to show its window.
    fn show(&self) {
        (self.show)();
    }
}

/// Result of [`claim`].
pub enum Instance {
    /// We are the first instance. Keep the value alive: dropping it releases the name.
    Primary(Connection),
    /// Another instance owns the name.
    AlreadyRunning,
}

/// Becomes the primary instance or reports that there is one already. The name is
/// requested without queueing, so this never blocks. `show` runs on a zbus thread when a
/// second instance calls `Show`.
pub fn claim(show: impl Fn() + Send + Sync + 'static) -> zbus::Result<Instance> {
    claim_as(BUS_NAME, show)
}

fn claim_as(name: &str, show: impl Fn() + Send + Sync + 'static) -> zbus::Result<Instance> {
    let service = Service {
        show: Box::new(show),
    };
    // The object is served before the name is requested, so a caller that sees the name
    // always finds the interface. `Builder::name` would queue instead of failing when the
    // name is taken, hence the explicit request with `DoNotQueue`.
    let conn = Builder::session()?
        .serve_at(OBJECT_PATH, service)?
        .build()?;
    match conn.request_name_with_flags(name, RequestNameFlags::DoNotQueue.into()) {
        Ok(_) => Ok(Instance::Primary(conn)),
        Err(zbus::Error::NameTaken) => Ok(Instance::AlreadyRunning),
        Err(e) => Err(e),
    }
}

/// Tells the running instance to show its window.
pub fn request_show() -> zbus::Result<()> {
    request_show_of(BUS_NAME)
}

fn request_show_of(name: &str) -> zbus::Result<()> {
    let conn = Connection::session()?;
    conn.call_method(Some(name), OBJECT_PATH, Some(BUS_NAME), "Show", &())?;
    Ok(())
}

/// Convenience for the app: `Show` becomes [`UiCommand::ShowWindow`] on the command channel.
pub fn claim_with_commands(commands: Sender<UiCommand>) -> zbus::Result<Instance> {
    claim(move || {
        // A send only fails if the receiver is gone, i.e. the app is shutting down.
        let _ = commands.send(UiCommand::ShowWindow);
    })
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;

    use super::*;

    #[test]
    fn second_claim_is_refused_and_show_reaches_the_first() {
        // Own name, so a running app (or parallel test runs) cannot interfere.
        let name = format!(
            "io.github.jona1502.KdeTaskbarSyncTest{}",
            std::process::id()
        );
        let (tx, rx) = mpsc::channel();
        let first = match claim_as(&name, move || {
            let _ = tx.send(());
        }) {
            Ok(Instance::Primary(conn)) => conn,
            Ok(Instance::AlreadyRunning) => panic!("fresh name must be free"),
            // No session bus in this environment (e.g. CI): nothing to test.
            Err(_) => return,
        };
        assert!(matches!(
            claim_as(&name, || {}),
            Ok(Instance::AlreadyRunning)
        ));
        // The test name differs from BUS_NAME but the interface name is the same.
        let conn = Connection::session().expect("session bus");
        conn.call_method(
            Some(name.as_str()),
            OBJECT_PATH,
            Some(BUS_NAME),
            "Show",
            &(),
        )
        .expect("Show call");
        assert!(rx.try_recv().is_ok());
        drop(first);
    }
}
