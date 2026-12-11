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

use crate::plasma::{Plasma, PlasmaApi, PlasmaError, Report, ScriptInput};
use crate::state::{SourceMode, State};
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
    /// Choose whether any monitor or only the primary one is the source (persisted).
    SetSourceMode(SourceMode),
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
    /// The source mode (also sent once at start with the stored value).
    SourceMode(SourceMode),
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

/// The script input that makes all panels equal to the master of `before`.
fn input_for(before: &Report) -> ScriptInput {
    ScriptInput {
        desired: Some(before.desired_from_master()),
        ..ScriptInput::default()
    }
}

/// One-shot sync for the command line: same two-step reorder workaround as the worker,
/// but blocking. `on_pause` runs right before the pause so the caller can tell the user.
/// Returns the status after syncing.
pub fn sync_once<P: PlasmaApi>(
    api: &P,
    reorder_wait: Duration,
    on_pause: impl FnOnce(),
) -> Result<Report, PlasmaError> {
    let input = input_for(&api.status()?);
    if api.prepare_reorder_with(&input)?.has_reorder_only() {
        on_pause();
        thread::sleep(reorder_wait);
    }
    api.sync_with(&input)?;
    api.status()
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
        (self.emit)(AppEvent::SourceMode(self.state.source_mode));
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
                let before = self.call(|p| p.status())?;
                let report = self.sync_cycle(&before)?;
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
            Msg::SetSourceMode(mode) => {
                if self.state.source_mode != mode {
                    self.state.source_mode = mode;
                    if let Err(e) = (self.save)(&self.state) {
                        let text = format!("could not save state: {e}");
                        eprintln!("kdetaskbarsync: {text}");
                        (self.emit)(AppEvent::Error(text));
                    }
                }
                (self.emit)(AppEvent::SourceMode(mode));
                Ok(())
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
        let after = self.sync_cycle(&report)?;
        if after.needs_sync() {
            self.stuck_syncs += 1;
        } else {
            self.stuck_syncs = 0;
        }
        self.emit_status(after);
        Ok(())
    }

    /// Writes the master's values to the other panels and returns the status afterwards.
    /// `before` is the status the decision is based on: its master config is the desired state.
    ///
    /// The taskmanager ignores a pure reorder of `launchers` (Phase 0), so first
    /// `prepare_reorder` writes the lists without the moved entries; after a pause the normal
    /// sync adds them back, which is applied live. We prepare *before* syncing because only
    /// then the old order is still known. `Shutdown` interrupts the pause; other messages
    /// are queued and handled afterwards (our own writes just yield "in sync" then).
    fn sync_cycle(&mut self, before: &Report) -> Res<Report> {
        let input = input_for(before);
        let prepared = self.call(|p| p.prepare_reorder_with(&input))?;
        if prepared.has_reorder_only() {
            let pause = self.timing.reorder_wait;
            self.wait(pause)?;
        }
        let done = self.call(|p| p.sync_with(&input))?;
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
    use crate::plasma::{Mode, Status};
    use std::cell::RefCell;
    use std::rc::Rc;

    const LIVE: &str = include_str!("../tests/fixtures/status_live.json");
    const MIXED: &str = include_str!("../tests/fixtures/sync_mixed.json");
    const LIVE_V2: &str = include_str!("../tests/fixtures/status_v2_live.json");

    fn parse(json: &str) -> Report {
        Report::parse(json).expect("fixture parses")
    }

    /// A report where panel 104's taskbar differs in `launchers`.
    fn differs_report() -> Report {
        let mut r = parse(LIVE);
        let w = &mut r.results[2];
        assert_eq!(w.panel, 104);
        w.status = Status::Differs;
        w.diff_keys = Some(vec!["launchers".into()]);
        r
    }

    /// What `prepare_reorder` returns when it wrote something (taken from the sync fixture).
    fn touched_report() -> Report {
        let r = parse(MIXED);
        assert!(r.has_reorder_only());
        r
    }

    /// Fake plasmashell: `dirty` means panel 104 differs; `sync` cleans it.
    #[derive(Default)]
    struct Sim {
        log: Vec<&'static str>,
        /// Script mode and input of every call, in order.
        inputs: Vec<(Mode, ScriptInput)>,
        dirty: bool,
        /// The difference is a pure reorder: `prepare_reorder` touches something.
        reorder: bool,
        /// A sync that never fixes anything.
        stuck: bool,
        /// Status reports come from the v2 live fixture, i.e. they carry configs.
        v2: bool,
        /// Errors returned by the next calls, in order.
        fail_next: VecDeque<PlasmaError>,
        /// Errors returned by the next connection attempts, in order.
        connect_fail: VecDeque<PlasmaError>,
        connects: u32,
        /// Plasma becomes dirty (someone edited the master) at this status call, 1-based.
        dirty_at_status_call: Option<usize>,
    }

    impl Sim {
        fn count(&self, what: &str) -> usize {
            self.log.iter().filter(|l| **l == what).count()
        }
    }

    #[derive(Clone, Default)]
    struct Fake(Rc<RefCell<Sim>>);

    impl Fake {
        fn enter(&self, what: &'static str) -> Result<(), PlasmaError> {
            let mut sim = self.0.borrow_mut();
            sim.log.push(what);
            sim.fail_next.pop_front().map_or(Ok(()), Err)
        }
    }

    impl PlasmaApi for Fake {
        fn run(&self, mode: Mode, input: &ScriptInput) -> Result<Report, PlasmaError> {
            self.0.borrow_mut().inputs.push((mode, input.clone()));
            match mode {
                Mode::Status => self.status_impl(),
                Mode::Sync => self.sync_impl(),
                Mode::PrepareReorder => self.prepare_impl(),
            }
        }
    }

    impl Fake {
        fn status_impl(&self) -> Result<Report, PlasmaError> {
            self.enter("status")?;
            let mut sim = self.0.borrow_mut();
            if Some(sim.count("status")) == sim.dirty_at_status_call {
                sim.dirty = true;
            }
            let mut report = if sim.dirty {
                differs_report()
            } else {
                parse(LIVE)
            };
            if sim.v2 {
                let v2 = parse(LIVE_V2);
                for (w, v2w) in report.results.iter_mut().zip(&v2.results) {
                    w.config = v2w.config.clone();
                }
            }
            Ok(report)
        }

        fn sync_impl(&self) -> Result<Report, PlasmaError> {
            self.enter("sync")?;
            let mut sim = self.0.borrow_mut();
            if !sim.stuck {
                sim.dirty = false;
            }
            Ok(parse(LIVE))
        }

        fn prepare_impl(&self) -> Result<Report, PlasmaError> {
            self.enter("prepare")?;
            let sim = self.0.borrow();
            Ok(if sim.dirty && sim.reorder {
                touched_report()
            } else {
                parse(LIVE)
            })
        }
    }

    struct Outcome {
        events: Vec<AppEvent>,
        saved: Vec<bool>,
    }

    impl Outcome {
        fn statuses(&self) -> Vec<(&Report, Option<SystemTime>)> {
            self.events
                .iter()
                .filter_map(|e| match e {
                    AppEvent::Status { report, last_sync } => Some((report, *last_sync)),
                    _ => None,
                })
                .collect()
        }

        fn errors(&self) -> Vec<&str> {
            self.events
                .iter()
                .filter_map(|e| match e {
                    AppEvent::Error(t) => Some(t.as_str()),
                    _ => None,
                })
                .collect()
        }

        fn auto_sync_events(&self) -> Vec<bool> {
            self.events
                .iter()
                .filter_map(|e| match e {
                    AppEvent::AutoSync(b) => Some(*b),
                    _ => None,
                })
                .collect()
        }
    }

    fn fast() -> Timing {
        Timing {
            backoff: vec![Duration::from_millis(1), Duration::from_millis(2)],
            reorder_wait: Duration::from_millis(5),
        }
    }

    /// Queues `msgs` followed by `Shutdown`, runs the worker to completion on this thread.
    fn run_with(sim: &Fake, auto_sync: bool, msgs: &[Msg], timing: Timing) -> Outcome {
        run_full(sim, auto_sync, msgs, timing, None, |_| Ok(()))
    }

    /// Like `run`, but `Shutdown` is sent only once `statuses` status events were emitted.
    /// Needed when the worker waits (backoff, reorder pause): a queued `Shutdown` would
    /// end that wait right away.
    fn run_until(sim: &Fake, auto_sync: bool, msgs: &[Msg], statuses: usize) -> Outcome {
        run_full(sim, auto_sync, msgs, fast(), Some(statuses), |_| Ok(()))
    }

    fn run_full(
        sim: &Fake,
        auto_sync: bool,
        msgs: &[Msg],
        timing: Timing,
        stop_after_statuses: Option<usize>,
        save_result: impl Fn(&State) -> io::Result<()> + 'static,
    ) -> Outcome {
        let (tx, rx) = mpsc::channel();
        for m in msgs {
            tx.send(*m).expect("receiver alive");
        }
        if stop_after_statuses.is_none() {
            tx.send(Msg::Shutdown).expect("receiver alive");
        }
        let stop_tx = tx.clone();
        let events = Rc::new(RefCell::new(Vec::new()));
        let saved = Rc::new(RefCell::new(Vec::new()));
        let connect_sim = sim.clone();
        let (ev, sv) = (events.clone(), saved.clone());
        Worker::new(
            rx,
            move || {
                let mut inner = connect_sim.0.borrow_mut();
                inner.connects += 1;
                match inner.connect_fail.pop_front() {
                    Some(e) => Err(e),
                    None => Ok(connect_sim.clone()),
                }
            },
            State {
                auto_sync,
                ..State::default()
            },
            move |s| {
                sv.borrow_mut().push(s.auto_sync);
                save_result(s)
            },
            move |e| {
                let mut events = ev.borrow_mut();
                events.push(e);
                let seen = events
                    .iter()
                    .filter(|e| matches!(e, AppEvent::Status { .. }))
                    .count();
                if Some(seen) == stop_after_statuses {
                    stop_tx.send(Msg::Shutdown).expect("receiver alive");
                }
            },
            timing,
        )
        .run();
        drop(tx);
        let events = events.borrow().clone();
        let saved = saved.borrow().clone();
        Outcome { events, saved }
    }

    fn run(sim: &Fake, auto_sync: bool, msgs: &[Msg]) -> Outcome {
        run_with(sim, auto_sync, msgs, fast())
    }

    fn dirty_sim() -> Fake {
        let f = Fake::default();
        f.0.borrow_mut().dirty = true;
        f
    }

    #[test]
    fn auto_sync_on_and_differs_syncs_at_start() {
        let sim = dirty_sim();
        let out = run(&sim, true, &[]);
        assert_eq!(sim.0.borrow().log, ["status", "prepare", "sync", "status"]);
        assert_eq!(out.auto_sync_events(), [true]);
        let statuses = out.statuses();
        assert_eq!(statuses.len(), 1);
        assert!(statuses[0].0.is_all_in_sync());
        assert!(statuses[0].1.is_some(), "last_sync is set after a sync");
    }

    #[test]
    fn auto_sync_off_only_reports_status() {
        let sim = dirty_sim();
        let out = run(&sim, false, &[Msg::ConfigChanged]);
        assert_eq!(sim.0.borrow().count("sync"), 0);
        assert_eq!(sim.0.borrow().count("prepare"), 0);
        let statuses = out.statuses();
        assert_eq!(
            statuses.len(),
            2,
            "initial status and one per config change"
        );
        assert!(statuses.iter().all(|(r, t)| r.needs_sync() && t.is_none()));
        assert_eq!(out.auto_sync_events(), [false]);
    }

    #[test]
    fn config_change_with_auto_sync_syncs() {
        let sim = Fake::default();
        sim.0.borrow_mut().dirty_at_status_call = Some(2);
        let out = run(&sim, true, &[Msg::ConfigChanged]);
        assert_eq!(
            sim.0.borrow().log,
            ["status", "status", "prepare", "sync", "status"]
        );
        let statuses = out.statuses();
        assert_eq!(statuses.len(), 2);
        assert!(statuses.iter().all(|(r, _)| r.is_all_in_sync()));
    }

    #[test]
    fn sync_now_syncs_even_with_auto_sync_off() {
        let sim = Fake::default();
        let out = run(&sim, false, &[Msg::SyncNow]);
        assert_eq!(sim.0.borrow().count("sync"), 1);
        let statuses = out.statuses();
        assert!(statuses.last().is_some_and(|(_, t)| t.is_some()));
    }

    #[test]
    fn own_write_does_not_trigger_a_second_sync() {
        let sim = dirty_sim();
        // the watcher reports our own write (twice, e.g. prepare + sync) after the sync
        let out = run(&sim, true, &[Msg::ConfigChanged, Msg::ConfigChanged]);
        assert_eq!(sim.0.borrow().count("sync"), 1);
        assert!(out.statuses().iter().all(|(r, _)| r.is_all_in_sync()));
        assert_eq!(out.statuses().len(), 3);
    }

    #[test]
    fn retries_while_plasmashell_is_not_running() {
        let sim = Fake::default();
        sim.0.borrow_mut().fail_next = [PlasmaError::NotRunning, PlasmaError::NotRunning].into();
        let out = run_until(&sim, true, &[], 1);
        assert_eq!(sim.0.borrow().count("status"), 3);
        assert_eq!(out.errors().len(), 1, "same error is reported once");
        assert!(out.errors()[0].contains("not running"));
        assert_eq!(out.statuses().len(), 1);
    }

    #[test]
    fn retries_when_connecting_fails() {
        let sim = Fake::default();
        sim.0.borrow_mut().connect_fail = [PlasmaError::NotRunning, PlasmaError::NotRunning].into();
        let out = run_until(&sim, true, &[], 1);
        assert_eq!(sim.0.borrow().connects, 3);
        assert_eq!(out.statuses().len(), 1);
    }

    #[test]
    fn reconnects_after_a_connection_error() {
        let sim = Fake::default();
        sim.0.borrow_mut().fail_next = [PlasmaError::Connection(zbus::Error::InvalidReply)].into();
        let out = run_until(&sim, true, &[], 1);
        assert_eq!(sim.0.borrow().connects, 2);
        assert_eq!(out.statuses().len(), 1);
    }

    #[test]
    fn script_error_at_start_is_retried_but_not_later() {
        // plasmashell may answer before its panels exist: retried during start-up
        let sim = Fake::default();
        sim.0.borrow_mut().fail_next =
            [PlasmaError::Script("no panel on screen 0 (primary)".into())].into();
        let out = run_until(&sim, true, &[], 1);
        assert_eq!(sim.0.borrow().count("status"), 2);
        assert_eq!(out.statuses().len(), 1);

        // an error that cannot heal by waiting is reported once, not retried
        let sim = Fake::default();
        let parse_err = Report::parse("x").expect_err("invalid json");
        sim.0.borrow_mut().fail_next = [parse_err].into();
        let out = run_until(&sim, true, &[Msg::ConfigChanged], 1);
        assert_eq!(
            sim.0.borrow().count("status"),
            2,
            "no retry of a parse error"
        );
        assert_eq!(out.errors().len(), 1);
        assert_eq!(out.statuses().len(), 1, "later messages still work");
    }

    #[test]
    fn shutdown_interrupts_the_backoff() {
        let sim = Fake::default();
        sim.0.borrow_mut().connect_fail = std::iter::repeat_with(|| PlasmaError::NotRunning)
            .take(100)
            .collect();
        let timing = Timing {
            backoff: vec![Duration::from_secs(30)],
            reorder_wait: Duration::from_secs(30),
        };
        let started = Instant::now();
        let out = run_with(&sim, true, &[], timing);
        assert!(started.elapsed() < Duration::from_secs(5));
        assert_eq!(sim.0.borrow().connects, 1);
        assert_eq!(out.errors().len(), 1);
    }

    #[test]
    fn set_auto_sync_persists_and_syncs_when_enabled() {
        let sim = dirty_sim();
        let out = run(&sim, false, &[Msg::SetAutoSync(true)]);
        assert_eq!(out.saved, [true]);
        assert_eq!(out.auto_sync_events(), [false, true]);
        assert_eq!(sim.0.borrow().count("sync"), 1);
        assert!(
            out.statuses()
                .last()
                .is_some_and(|(r, _)| r.is_all_in_sync())
        );
    }

    #[test]
    fn set_source_mode_persists_and_echoes() {
        let sim = Fake::default();
        let out = run(
            &sim,
            true,
            &[
                Msg::SetSourceMode(SourceMode::Primary),
                Msg::SetSourceMode(SourceMode::Primary),
            ],
        );
        let modes: Vec<_> = out
            .events
            .iter()
            .filter_map(|e| match e {
                AppEvent::SourceMode(m) => Some(*m),
                _ => None,
            })
            .collect();
        assert_eq!(
            modes,
            [SourceMode::Any, SourceMode::Primary, SourceMode::Primary]
        );
        assert_eq!(out.saved.len(), 1, "unchanged value is not saved again");
    }

    #[test]
    fn disabling_auto_sync_persists_and_does_not_sync() {
        let sim = dirty_sim();
        let out = run(&sim, true, &[Msg::SetAutoSync(false), Msg::ConfigChanged]);
        assert_eq!(out.saved, [false]);
        assert_eq!(out.auto_sync_events(), [true, false]);
        assert_eq!(sim.0.borrow().count("sync"), 1, "only the start-up sync");
        // setting the same value again does not write the state file again
        let out = run(&sim, false, &[Msg::SetAutoSync(false)]);
        assert!(out.saved.is_empty());
    }

    #[test]
    fn state_save_failure_is_reported() {
        let sim = Fake::default();
        let out = run_full(&sim, true, &[Msg::SetAutoSync(false)], fast(), None, |_| {
            Err(io::Error::other("disk full"))
        });
        assert!(out.errors().iter().any(|e| e.contains("disk full")));
        assert_eq!(out.auto_sync_events(), [true, false], "state still applies");
    }

    #[test]
    fn pure_reorder_is_prepared_then_synced_after_a_pause() {
        let sim = dirty_sim();
        sim.0.borrow_mut().reorder = true;
        let started = Instant::now();
        // a config event caused by the prepare write arrives during the pause
        let out = run_full(
            &sim,
            true,
            &[Msg::ConfigChanged],
            Timing {
                reorder_wait: Duration::from_millis(150),
                ..fast()
            },
            Some(2),
            |_| Ok(()),
        );
        assert!(started.elapsed() >= Duration::from_millis(150));
        assert_eq!(
            sim.0.borrow().log,
            ["status", "prepare", "sync", "status", "status"],
            "queued event is handled after the sync and finds nothing to do"
        );
        assert!(out.statuses().iter().all(|(r, _)| r.is_all_in_sync()));
    }

    #[test]
    fn no_pause_without_reorder() {
        let sim = dirty_sim();
        let timing = Timing {
            reorder_wait: Duration::from_secs(30),
            ..fast()
        };
        let started = Instant::now();
        run_with(&sim, true, &[], timing);
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn shutdown_interrupts_the_reorder_pause() {
        let sim = dirty_sim();
        sim.0.borrow_mut().reorder = true;
        let timing = Timing {
            reorder_wait: Duration::from_secs(30),
            ..fast()
        };
        let started = Instant::now();
        let out = run_with(&sim, true, &[], timing);
        assert!(started.elapsed() < Duration::from_secs(5));
        assert_eq!(sim.0.borrow().count("sync"), 0, "full list not written");
        assert!(out.statuses().is_empty());
    }

    #[test]
    fn gives_up_on_a_sync_that_never_converges() {
        let sim = dirty_sim();
        sim.0.borrow_mut().stuck = true;
        let events = vec![Msg::ConfigChanged; 6];
        let out = run(&sim, true, &events);
        assert_eq!(sim.0.borrow().count("sync"), MAX_STUCK_SYNCS as usize);
        assert!(out.errors().iter().any(|e| e.contains("does not converge")));

        // an explicit "sync now" still tries again
        let sim = dirty_sim();
        sim.0.borrow_mut().stuck = true;
        let mut events = vec![Msg::ConfigChanged; 4];
        events.push(Msg::SyncNow);
        run(&sim, true, &events);
        assert_eq!(sim.0.borrow().count("sync"), MAX_STUCK_SYNCS as usize + 1);
    }

    /// Every write call gets the master's config of the status call before it as DESIRED,
    /// and nothing else (no EXPECT/TARGETS yet).
    #[test]
    fn writes_get_the_master_config_as_desired_state() {
        let sim = dirty_sim();
        sim.0.borrow_mut().reorder = true;
        sim.0.borrow_mut().v2 = true;
        let expected = parse(LIVE_V2).desired_from_master();
        assert_eq!(expected.len(), 2);
        run_until(&sim, true, &[], 1);
        let sim = sim.0.borrow();
        let writes: Vec<_> = sim
            .inputs
            .iter()
            .filter(|(mode, _)| *mode != Mode::Status)
            .collect();
        assert_eq!(writes.len(), 2, "prepare and sync");
        assert_eq!(writes[0].0, Mode::PrepareReorder);
        assert_eq!(writes[1].0, Mode::Sync);
        for (_, input) in writes {
            assert_eq!(input.desired.as_ref(), Some(&expected));
            assert!(input.expect.is_none() && input.targets.is_none());
        }
        assert!(
            sim.inputs
                .iter()
                .filter(|(mode, _)| *mode == Mode::Status)
                .all(|(_, input)| *input == ScriptInput::default()),
            "status calls stay legacy"
        );
    }

    #[test]
    fn sync_now_reads_the_status_first() {
        let sim = Fake::default();
        run(&sim, false, &[Msg::SyncNow]);
        assert_eq!(
            sim.0.borrow().log,
            ["status", "status", "prepare", "sync", "status"]
        );
    }

    #[test]
    fn watcher_event_becomes_config_changed() {
        assert_eq!(Msg::from(watcher::Event::ConfigChanged), Msg::ConfigChanged);
    }

    #[test]
    fn default_timing_matches_the_documented_backoff() {
        let t = Timing::default();
        let secs: Vec<u64> = t.backoff.iter().map(Duration::as_secs).collect();
        assert_eq!(secs, [1, 2, 5, 10]);
        assert_eq!(t.reorder_wait, Duration::from_secs(10));
    }

    #[test]
    fn sync_once_prepares_then_syncs_then_reports() {
        let sim = dirty_sim();
        sim.0.borrow_mut().reorder = true;
        let mut paused = false;
        let report = sync_once(&sim, Duration::from_millis(1), || paused = true).expect("syncs");
        assert!(paused);
        assert!(report.is_all_in_sync());
        assert_eq!(
            sim.0.borrow().log,
            ["status", "prepare", "sync", "status"],
            "the desired state comes from a status call first"
        );

        let sim = dirty_sim();
        let mut paused = false;
        sync_once(&sim, Duration::from_secs(30), || paused = true).expect("syncs");
        assert!(!paused, "no pause when nothing was reordered");
    }
}
