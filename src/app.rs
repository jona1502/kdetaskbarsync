//! Headless app core: a worker thread that owns the Plasma client and the persistent
//! state, reacts to [`Msg`]s and reports what happened as [`AppEvent`]s.
//!
//! The UI and the tray never call Plasma themselves. They send messages into the worker's
//! channel and render the events they get back, so everything here works without a GUI.

use std::collections::VecDeque;
use std::io;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime};

use crate::plasma::{Plasma, PlasmaApi, PlasmaError, Report};
use crate::state::State;
use crate::watcher;

/// Input of the worker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Msg {
    /// The Plasma config file changed (sent by the watcher).
    ConfigChanged,
    /// "Sync now": syncs even if auto-sync is off.
    SyncNow,
    /// Turn auto-sync on or off (persisted).
    SetAutoSync(bool),
    /// Stop the worker.
    Shutdown,
}

impl From<watcher::Event> for Msg {
    fn from(event: watcher::Event) -> Self {
        match event {
            watcher::Event::ConfigChanged => Msg::ConfigChanged,
        }
    }
}

/// Output of the worker, for the UI/tray (or a log).
#[derive(Debug, Clone)]
pub enum AppEvent {
    /// Fresh status of all panels.
    Status {
        report: Report,
        /// When we last wrote to Plasma in this run (`None` until the first sync).
        last_sync: Option<SystemTime>,
    },
    /// Something failed (shown in the tooltip/window). Not repeated while it stays the same.
    Error(String),
    /// Auto-sync is now on/off (also sent once at start with the stored value).
    AutoSync(bool),
}

/// Waiting times of the worker. Tests shrink them to milliseconds.
#[derive(Debug, Clone)]
pub struct Timing {
    /// Delays between connection/call retries; the last one repeats.
    pub backoff: Vec<Duration>,
    /// Pause between the two writes of the reorder workaround (2 s proved unreliable).
    pub reorder_wait: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Timing {
            backoff: [1, 2, 5, 10].map(Duration::from_secs).to_vec(),
            reorder_wait: REORDER_WAIT,
        }
    }
}

/// Default pause of the reorder workaround, see [`Timing::reorder_wait`].
pub const REORDER_WAIT: Duration = Duration::from_secs(10);

/// Automatic syncs in a row that did not make the status clean before we stop trying.
/// Protects against a write that never converges (every write triggers a new config event).
const MAX_STUCK_SYNCS: u32 = 3;

/// Handle to the running worker thread.
pub struct AppHandle {
    tx: Sender<Msg>,
    join: JoinHandle<()>,
}

impl AppHandle {
    /// A sender for UI, tray and watcher (the watcher takes `Sender<T: From<Event>>`).
    pub fn sender(&self) -> Sender<Msg> {
        self.tx.clone()
    }

    /// Asks the worker to stop and waits for it.
    pub fn shutdown(self) {
        // An error means the worker already ended, which is what we want anyway.
        let _ = self.tx.send(Msg::Shutdown);
        let _ = self.join.join();
    }
}

/// Starts the worker on its own thread. It connects to plasmashell (retrying with backoff
/// while that is not possible), reports to `observer` and persists `state` changes.
///
/// `observer` runs on the worker thread: keep it short (forward into a channel or
/// `slint::invoke_from_event_loop`).
pub fn spawn(state: State, observer: impl Fn(AppEvent) + Send + 'static) -> io::Result<AppHandle> {
    let (tx, rx) = mpsc::channel();
    let join = thread::Builder::new().name("app".into()).spawn(move || {
        Worker::new(
            rx,
            Plasma::connect,
            state,
            |s| s.save(),
            observer,
            Timing::default(),
        )
        .run();
    })?;
    Ok(AppHandle { tx, join })
}

/// Why an operation ended early.
enum Stop {
    /// Shutdown requested (or all senders are gone): leave the worker loop.
    Shutdown,
    /// The operation failed for good; the error was already reported as an event.
    Failed,
}

type Res<T> = Result<T, Stop>;
type SaveFn = Box<dyn FnMut(&State) -> io::Result<()>>;

/// The worker's state and logic. Generic over the Plasma client so tests can use a fake.
struct Worker<P, C> {
    rx: Receiver<Msg>,
    /// Messages that arrived while the worker was busy waiting; handled afterwards.
    pending: VecDeque<Msg>,
    connect: C,
    api: Option<P>,
    state: State,
    save: SaveFn,
    emit: Box<dyn Fn(AppEvent)>,
    timing: Timing,
    /// Index into the backoff table; reset by every successful call.
    attempt: usize,
    /// A call succeeded since the last connection loss.
    ever_connected: bool,
    last_error: Option<String>,
    last_sync: Option<SystemTime>,
    /// Automatic syncs in a row that left the status dirty.
    stuck_syncs: u32,
}

impl<P, C> Worker<P, C>
where
    P: PlasmaApi,
    C: FnMut() -> Result<P, PlasmaError>,
{
    fn new(
        rx: Receiver<Msg>,
        connect: C,
        state: State,
        save: impl FnMut(&State) -> io::Result<()> + 'static,
        emit: impl Fn(AppEvent) + 'static,
        timing: Timing,
    ) -> Self {
        Worker {
            rx,
            pending: VecDeque::new(),
            connect,
            api: None,
            state,
            save: Box::new(save),
            emit: Box::new(emit),
            timing,
            attempt: 0,
            ever_connected: false,
            last_error: None,
            last_sync: None,
            stuck_syncs: 0,
        }
    }

    /// Runs until `Shutdown` arrives or every sender is dropped.
    fn run(mut self) {
        (self.emit)(AppEvent::AutoSync(self.state.auto_sync));
        let auto = self.state.auto_sync;
        if let Err(Stop::Shutdown) = self.check(auto) {
            return;
        }
        loop {
            let msg = match self.pending.pop_front() {
                Some(m) => m,
                None => match self.rx.recv() {
                    Ok(m) => m,
                    Err(_) => return,
                },
            };
            if let Err(Stop::Shutdown) = self.handle(msg) {
                return;
            }
        }
    }

    fn handle(&mut self, msg: Msg) -> Res<()> {
        match msg {
            Msg::ConfigChanged => {
                let auto = self.state.auto_sync;
                self.check(auto)
            }
            Msg::SyncNow => {
                self.stuck_syncs = 0;
                let report = self.sync_cycle()?;
                self.emit_status(report);
                Ok(())
            }
            Msg::SetAutoSync(on) => {
                if self.state.auto_sync != on {
                    self.state.auto_sync = on;
                    if let Err(e) = (self.save)(&self.state) {
                        let text = format!("could not save state: {e}");
                        eprintln!("kdetaskbarsync: {text}");
                        (self.emit)(AppEvent::Error(text));
                    }
                }
                (self.emit)(AppEvent::AutoSync(on));
                if on { self.check(true) } else { Ok(()) }
            }
            Msg::Shutdown => Err(Stop::Shutdown),
        }
    }

    /// Reads the status, syncs if allowed and needed, and emits the resulting status.
    fn check(&mut self, allow_sync: bool) -> Res<()> {
        let report = self.call(|p| p.status())?;
        if !report.needs_sync() {
            self.stuck_syncs = 0;
            self.emit_status(report);
            return Ok(());
        }
        if !allow_sync {
            self.emit_status(report);
            return Ok(());
        }
        if self.stuck_syncs >= MAX_STUCK_SYNCS {
            self.report_error("automatic sync does not converge, giving up until \"sync now\"");
            self.emit_status(report);
            return Ok(());
        }
        let after = self.sync_cycle()?;
        if after.needs_sync() {
            self.stuck_syncs += 1;
        } else {
            self.stuck_syncs = 0;
        }
        self.emit_status(after);
        Ok(())
    }

    /// Writes the master's values to the other panels and returns the status afterwards.
    ///
    /// The taskmanager ignores a pure reorder of `launchers` (Phase 0), so first
    /// `prepare_reorder` writes the lists without the moved entries; after a pause the normal
    /// sync adds them back, which is applied live. We prepare *before* syncing because only
    /// then the old order is still known. `Shutdown` interrupts the pause; other messages
    /// are queued and handled afterwards (our own writes just yield "in sync" then).
    fn sync_cycle(&mut self) -> Res<Report> {
        let prepared = self.call(|p| p.prepare_reorder())?;
        if prepared.has_reorder_only() {
            let pause = self.timing.reorder_wait;
            self.wait(pause)?;
        }
        let done = self.call(|p| p.sync())?;
        self.last_sync = Some(SystemTime::now());
        if let Some(first) = done.errors.first() {
            self.report_error(format!("sync: {first}"));
        }
        self.call(|p| p.status())
    }

    fn emit_status(&self, report: Report) {
        (self.emit)(AppEvent::Status {
            report,
            last_sync: self.last_sync,
        });
    }

    /// Emits an error unless it is the same as the last one (no spam while retrying).
    fn report_error(&mut self, text: impl Into<String>) {
        let text = text.into();
        if self.last_error.as_deref() != Some(text.as_str()) {
            self.last_error = Some(text.clone());
            (self.emit)(AppEvent::Error(text));
        }
    }

    /// Runs `f` against Plasma, connecting first if needed. Retryable failures are retried
    /// with backoff (interruptible by `Shutdown`); anything else is reported and returned.
    fn call<T>(&mut self, f: impl Fn(&P) -> Result<T, PlasmaError>) -> Res<T> {
        loop {
            let result = match &self.api {
                Some(api) => f(api),
                None => match (self.connect)() {
                    Ok(api) => {
                        self.api = Some(api);
                        continue;
                    }
                    Err(e) => Err(e),
                },
            };
            let err = match result {
                Ok(value) => {
                    self.attempt = 0;
                    self.ever_connected = true;
                    self.last_error = None;
                    return Ok(value);
                }
                Err(e) => e,
            };
            // Right after plasmashell (re)started it may answer before its panels exist; the
            // script then fails with "no panel on screen 0". Treat that as "not ready yet".
            let not_ready = !self.ever_connected && matches!(err, PlasmaError::Script(_));
            self.report_error(err.to_string());
            if !(err.is_retryable() || not_ready) {
                return Err(Stop::Failed);
            }
            if err.is_retryable() {
                self.ever_connected = false;
            }
            if matches!(err, PlasmaError::Connection(_)) {
                self.api = None; // open a fresh bus connection on the next attempt
            }
            let delay = self.backoff_delay();
            self.wait(delay)?;
        }
    }

    fn backoff_delay(&mut self) -> Duration {
        let table = &self.timing.backoff;
        let delay = table
            .get(self.attempt)
            .or_else(|| table.last())
            .copied()
            .unwrap_or_default();
        self.attempt = self.attempt.saturating_add(1);
        delay
    }

    /// Sleeps for `duration` but wakes up for messages: `Shutdown` aborts, everything else
    /// is queued for later (duplicates of `ConfigChanged`/`SyncNow` are dropped).
    fn wait(&mut self, duration: Duration) -> Res<()> {
        let deadline = Instant::now() + duration;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Ok(());
            }
            match self.rx.recv_timeout(left) {
                Ok(Msg::Shutdown) | Err(RecvTimeoutError::Disconnected) => {
                    return Err(Stop::Shutdown);
                }
                Ok(msg) => {
                    let duplicate = matches!(msg, Msg::ConfigChanged | Msg::SyncNow)
                        && self.pending.contains(&msg);
                    if !duplicate {
                        self.pending.push_back(msg);
                    }
                }
                Err(RecvTimeoutError::Timeout) => return Ok(()),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn watcher_event_becomes_config_changed() {
        assert_eq!(Msg::from(watcher::Event::ConfigChanged), Msg::ConfigChanged);
    }
}
