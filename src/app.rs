//! Headless app core: a worker thread that owns the Plasma client and the persistent
//! state, reacts to [`Msg`]s and reports what happened as [`AppEvent`]s.
//!
//! The UI and the tray never call Plasma themselves. They send messages into the worker's
//! channel and render the events they get back, so everything here works without a GUI.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::io;
use std::rc::Rc;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime};

use crate::config::{Config, Desired};
use crate::planner::{
    self, Action, Add, Input, Plan, Reason, Remove, SETTLE, Source, TypePlan, key_name,
};
use crate::plasma::{
    AddRequest, Plasma, PlasmaApi, PlasmaError, RemoveRequest, Report, ScriptInput, Status,
    split_logical_key,
};
use crate::snapshot::{LoadStatus, Snapshot};
use crate::state::{SourceMode, State};
use crate::watcher;

/// Input of the worker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Msg {
    /// The Plasma config file changed (sent by the watcher).
    ConfigChanged,
    /// "Sync now": syncs even if auto-sync is off.
    SyncNow,
    /// Turn auto-sync on or off (persisted).
    SetAutoSync(bool),
    /// Choose whether any monitor or only the primary one is the source (persisted).
    SetSourceMode(SourceMode),
    /// The update checker finished a successful check at this Unix time (persisted). The
    /// worker owns the state file, so the checker thread never writes it itself.
    SetLastCheck(u64),
    /// Switch the automatic update check on or off (persisted).
    SetUpdateCheck(bool),
    /// Set or clear the release tag the user ignores (persisted).
    SetIgnoredVersion(Option<String>),
    /// A notification was shown for this release tag (persisted).
    SetNotifiedVersion(Option<String>),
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
    /// Hint about changes that were overridden by a sync (e.g. a conflict); `None` clears it.
    Notice(Option<String>),
    /// (panel, screen) the last synced change came from; `None` if unknown.
    LastSource(Option<(u32, i32)>),
}

/// Start of the error text emitted when the worker stops syncing a widget type whose source
/// keeps alternating between panels. The view keeps such an error visible while panels differ.
pub const FLIP_FLOP_PREFIX: &str = "Sync schwingt";

/// Waiting times of the worker. Tests shrink them to milliseconds.
#[derive(Debug, Clone)]
pub struct Timing {
    /// Delays between connection/call retries; the last one repeats.
    pub backoff: Vec<Duration>,
    /// Pause between two looks at the status after a removal: plasmashell still lists a removed
    /// widget (and its old layout) for a moment (docs/systemmonitor-findings.md).
    pub remove_settle: Duration,
    /// How often the status is read again while a removed widget is still listed.
    pub remove_checks: u32,
}

impl Default for Timing {
    fn default() -> Self {
        Timing {
            backoff: [1, 2, 5, 10].map(Duration::from_secs).to_vec(),
            remove_settle: Duration::from_millis(250),
            remove_checks: 12,
        }
    }
}

/// Automatic syncs in a row that did not make the status clean before we stop trying.
/// Protects against a write that never converges (every write triggers a new config event).
const MAX_STUCK_SYNCS: u32 = 3;

/// How often a check is repeated from scratch when a write found a widget changed since the
/// status it was planned on (compare-and-swap miss).
const MAX_STALE_RETRIES: u32 = 2;

/// The poll interval is stretched so that the fingerprint calls take about 2 % of the time
/// (`interval >= DUTY_FACTOR * duration of the last call`): the script runs on the GUI thread
/// of plasmashell.
const DUTY_FACTOR: u32 = 50;

/// The duty-cap stretch never goes beyond this, so one slow call cannot stall polling for good.
const MAX_STRETCH: Duration = Duration::from_secs(10);

/// The source panel of a widget type changing this many times within [`FLIP_WINDOW`] means two
/// panels keep undoing each other: auto-sync stops for that type.
const FLIP_LIMIT: usize = 4;
const FLIP_WINDOW: Duration = Duration::from_secs(30);

/// Entries of `recently_written` older than this are dropped.
const RECENT_KEEP: Duration = Duration::from_secs(60);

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
/// With `trace` it logs the timing of every check (trigger, fingerprints, status, plan,
/// sync, verify) to stderr.
///
/// `observer` runs on the worker thread: keep it short (forward into a channel or
/// `slint::invoke_from_event_loop`).
pub fn spawn(
    state: State,
    trace: bool,
    observer: impl Fn(AppEvent) + Send + 'static,
) -> io::Result<AppHandle> {
    let (tx, rx) = mpsc::channel();
    let join = thread::Builder::new().name("app".into()).spawn(move || {
        Worker::new(
            rx,
            Plasma::connect,
            state,
            Persist::on_disk(),
            observer,
            Timing::default(),
        )
        .with_trace(trace)
        .run();
    })?;
    Ok(AppHandle { tx, join })
}

/// The status request for `snapshot`: relative to its canonical configs, or, without any, to
/// the legacy master (the panel on screen 0).
fn status_input_for(snapshot: &Snapshot) -> ScriptInput {
    let desired: Desired = snapshot
        .entries()
        .filter_map(|(ty, entry)| {
            let config = serde_json::from_value::<Config>(entry.canonical.clone()).ok()?;
            Some((ty.to_string(), config))
        })
        .collect();
    ScriptInput {
        desired: (!desired.is_empty()).then_some(desired),
        ..ScriptInput::default()
    }
}

/// Read-only status for the command line, relative to the stored snapshot. Writes nothing,
/// neither to Plasma nor to the snapshot.
pub fn status_once<P: PlasmaApi>(api: &P, snapshot: &Snapshot) -> Result<Report, PlasmaError> {
    api.status_with(&status_input_for(snapshot))
}

/// What a one-shot sync has to tell.
#[derive(Debug, Default)]
pub struct SyncOutcome {
    /// The status after the sync; `None` if there was none (Plasma not reachable).
    pub report: Option<Report>,
    /// Everything that went wrong, in order.
    pub errors: Vec<String>,
    /// Hint about overridden changes (conflict).
    pub notice: Option<String>,
}

/// One-shot sync for the command line (blocking): one check cycle through the planner, with
/// the same snapshot handling as the tray app. Does not wait for plasmashell to appear.
pub fn sync_once() -> SyncOutcome {
    sync_once_with(Plasma::connect, State::load(), Persist::on_disk())
}

fn sync_once_with<P, C>(connect: C, state: State, persist: Persist) -> SyncOutcome
where
    P: PlasmaApi,
    C: FnMut() -> Result<P, PlasmaError>,
{
    // No sender: every wait for plasmashell ends at once with `Shutdown`, so the first
    // failure is final instead of being retried.
    let (_, rx) = mpsc::channel();
    let events = Rc::new(RefCell::new(Vec::new()));
    let sink = Rc::clone(&events);
    let mut worker = Worker::new(
        rx,
        connect,
        state,
        persist,
        move |e| sink.borrow_mut().push(e),
        Timing {
            backoff: vec![Duration::from_millis(1)],
            ..Timing::default()
        },
    );
    // Failures were reported as events.
    let _ = worker.handle(Msg::SyncNow);
    drop(worker);
    let mut outcome = SyncOutcome::default();
    for event in events.take() {
        match event {
            AppEvent::Status { report, .. } => outcome.report = Some(report),
            AppEvent::Error(text) => outcome.errors.push(text),
            AppEvent::Notice(notice) => outcome.notice = notice,
            _ => {}
        }
    }
    outcome
}

/// How long the worker waits for a message before it polls: the configured interval, stretched
/// by the duty cap. `None` if polling is off.
fn effective_poll(poll_ms: u32, last_fp: Duration) -> Option<Duration> {
    if poll_ms == 0 {
        return None;
    }
    let stretched = (last_fp * DUTY_FACTOR).min(MAX_STRETCH);
    Some(Duration::from_millis(u64::from(poll_ms)).max(stretched))
}

/// What the poll gate remembers of a widget: its logical key and fingerprint. The key is part
/// of it so that moving a widget (its ordinal changes, its config does not) is noticed too.
fn seen_value(key: &str, fp: &str) -> String {
    format!("{key}\n{fp}")
}

/// Widget id to key and fingerprint of every widget a report carries one for (what
/// `fingerprints()` returns for the same state).
fn seen_in(report: &Report) -> HashMap<u32, String> {
    report
        .results
        .iter()
        .filter(|w| w.screen >= 0)
        .filter_map(|w| Some((w.widget?, seen_value(&w.logical_key(), w.fp.as_ref()?))))
        .collect()
}

/// What `add_tried` remembers of an add: the fingerprint of the config it creates the widget for.
fn add_stamp(add: &Add) -> String {
    add.desired.canon().fp()
}

/// True if the plan for this type writes to Plasma.
fn writes(tp: &TypePlan) -> bool {
    matches!(tp.action, Action::Sync(_) | Action::Bootstrap(_))
}

/// One script call for all syncing types: merged desired states, CAS fingerprints and panels,
/// plus the widgets to create (their config is the desired state of their key, their panel is
/// a target) and the ones to remove (their panel is a target too).
fn script_input(syncing: &[&TypePlan], adds: &[&Add], removes: &[&Remove]) -> ScriptInput {
    let mut desired = Desired::new();
    let mut expect = BTreeMap::new();
    let mut panels = BTreeSet::new();
    for tp in syncing {
        if let Action::Sync(sync) | Action::Bootstrap(sync) = &tp.action {
            desired.insert(tp.key.clone(), sync.desired.clone());
            expect.extend(sync.expect.iter().map(|(k, v)| (*k, v.clone())));
            panels.extend(sync.target_panels.iter().copied());
        }
    }
    for add in adds {
        desired
            .entry(add.key.clone())
            .or_insert_with(|| add.desired.clone());
        panels.insert(add.panel);
    }
    panels.extend(removes.iter().map(|r| r.panel));
    ScriptInput {
        desired: Some(desired),
        expect: Some(expect),
        targets: Some(panels.into_iter().collect()),
        remove: (!removes.is_empty()).then(|| {
            removes
                .iter()
                .map(|r| RemoveRequest {
                    panel: r.panel,
                    widget: r.widget,
                    key: r.key.clone(),
                })
                .collect()
        }),
        add: (!adds.is_empty()).then(|| {
            adds.iter()
                .map(|a| AddRequest {
                    panel: a.panel,
                    widget_type: a.widget_type.clone(),
                    instance: a.instance,
                    key: a.key.clone(),
                    from: a.reference,
                })
                .collect()
        }),
    }
}

/// The conflict hints of all syncing types in one line.
fn notice_of(syncing: &[&TypePlan]) -> Option<String> {
    let notes: Vec<&str> = syncing
        .iter()
        .filter_map(|tp| tp.notice.as_deref())
        .collect();
    (!notes.is_empty()).then(|| notes.join("; "))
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
type SaveSnapshotFn = Box<dyn FnMut(&Snapshot) -> io::Result<()>>;

/// What the worker keeps on disk: the user's state and the snapshot of the agreed configs.
struct Persist {
    snapshot: Snapshot,
    save_state: SaveFn,
    save_snapshot: SaveSnapshotFn,
}

impl Persist {
    /// The real files. A snapshot that cannot be read starts empty (and is logged).
    fn on_disk() -> Self {
        let (snapshot, status) = Snapshot::load();
        match status {
            LoadStatus::Corrupt => eprintln!("kdetaskbarsync: snapshot unreadable, starting empty"),
            LoadStatus::VersionMismatch => {
                eprintln!("kdetaskbarsync: snapshot has another version, starting empty");
            }
            LoadStatus::Migrated => {
                eprintln!("kdetaskbarsync: snapshot v1 converted in memory (type to type#0)");
            }
            LoadStatus::Loaded | LoadStatus::Missing => {}
        }
        Persist {
            snapshot,
            save_state: Box::new(|s| s.save()),
            save_snapshot: Box::new(|s| s.save()),
        }
    }
}

/// Timing of one pass from trigger to done, for the `--headless` log.
#[derive(Default)]
struct Trace {
    enabled: bool,
    /// When the pass began and what started it.
    started: Option<(Instant, &'static str)>,
    last: Option<Instant>,
    /// Time since the previous mark, per step.
    marks: Vec<(&'static str, Duration)>,
}

impl Trace {
    /// Starts a pass unless one is running (a check inside a gated event keeps the event as trigger).
    fn begin(&mut self, trigger: &'static str) {
        if self.enabled && self.started.is_none() {
            let now = Instant::now();
            self.started = Some((now, trigger));
            self.last = Some(now);
            self.marks.clear();
        }
    }

    /// Ends the current step.
    fn mark(&mut self, step: &'static str) {
        if let (Some(_), Some(last)) = (self.started, self.last) {
            let now = Instant::now();
            self.marks.push((step, now.saturating_duration_since(last)));
            self.last = Some(now);
        }
    }

    fn discard(&mut self) {
        self.started = None;
    }

    /// Ends the pass and returns its log line.
    fn finish(&mut self, note: &str) -> Option<String> {
        let (started, trigger) = self.started.take()?;
        Some(trace_line(trigger, &self.marks, started.elapsed(), note))
    }
}

/// `inotify: fp=3.2ms status=41.0ms plan=0.1ms sync=58.3ms verify=40.2ms done=143.0ms`
fn trace_line(trigger: &str, marks: &[(&str, Duration)], total: Duration, note: &str) -> String {
    let ms = |d: Duration| d.as_secs_f64() * 1000.0;
    let mut line = format!("{trigger}:");
    for (step, took) in marks {
        line.push_str(&format!(" {step}={:.1}ms", ms(*took)));
    }
    line.push_str(&format!(" done={:.1}ms", ms(total)));
    if !note.is_empty() {
        line.push_str(&format!(" ({note})"));
    }
    line
}

/// How one check cycle ended.
enum Cycle {
    Done,
    /// A write found a widget changed since it was planned: nothing was committed, plan again.
    Stale,
    /// The cycle read the legacy status (there was no snapshot yet), which never covers the
    /// nested widget types, and has filled the snapshot since: read again, now against it.
    Again,
}

/// The worker's state and logic. Generic over the Plasma client so tests can use a fake.
struct Worker<P, C> {
    rx: Receiver<Msg>,
    /// Messages that arrived while the worker was busy waiting; handled afterwards.
    pending: VecDeque<Msg>,
    connect: C,
    api: Option<P>,
    state: State,
    save: SaveFn,
    snapshot: Snapshot,
    save_snapshot: SaveSnapshotFn,
    /// Widgets we wrote and when: their new config is an echo, not a user change.
    recently_written: HashMap<u32, Instant>,
    /// Fingerprint of every widget as of the last completed check; what the poll compares to.
    last_seen: HashMap<u32, String>,
    /// How long the last fingerprint call took (for the duty cap).
    last_fp: Duration,
    trace: Trace,
    /// Per widget type: the panels that were the source of the latest syncs (consecutive
    /// duplicates dropped) and when. See `flip_flopping`.
    sources: HashMap<String, VecDeque<(Instant, u32)>>,
    /// Widget types whose auto-sync stopped because the source kept alternating.
    halted: HashSet<String>,
    /// (panel, logical key) of every widget creation tried in this run, with the fingerprint
    /// of the config it was tried for. Such an add is not repeated until that config changes
    /// (or "sync now"), so a creation that fails or never shows up cannot loop.
    add_tried: HashMap<(u32, String), String>,
    /// What the primary panel looked like at the last completed check (`Plan::primary_seen`):
    /// the proof that a widget there was deleted. Memory only, so a deletion made while the app
    /// was not running is never followed.
    primary_seen: BTreeMap<String, u32>,
    /// Widget ids a removal was tried for in this run. Such a widget is not removed again until
    /// "sync now", so a removal that fails or has no effect cannot loop.
    remove_tried: HashSet<u32>,
    /// (panel, logical key) of every widget removed in this run: the add path does not bring it
    /// back from a remaining own widget of the same key until "sync now".
    removed_slots: HashSet<(u32, String)>,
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
        persist: Persist,
        emit: impl Fn(AppEvent) + 'static,
        timing: Timing,
    ) -> Self {
        Worker {
            rx,
            pending: VecDeque::new(),
            connect,
            api: None,
            state,
            save: persist.save_state,
            snapshot: persist.snapshot,
            save_snapshot: persist.save_snapshot,
            recently_written: HashMap::new(),
            last_seen: HashMap::new(),
            last_fp: Duration::ZERO,
            trace: Trace::default(),
            sources: HashMap::new(),
            halted: HashSet::new(),
            add_tried: HashMap::new(),
            primary_seen: BTreeMap::new(),
            remove_tried: HashSet::new(),
            removed_slots: HashSet::new(),
            emit: Box::new(emit),
            timing,
            attempt: 0,
            ever_connected: false,
            last_error: None,
            last_sync: None,
            stuck_syncs: 0,
        }
    }

    /// Logs the timing of every check to stderr.
    fn with_trace(mut self, on: bool) -> Self {
        self.trace.enabled = on;
        self
    }

    /// Prints the log line of the running pass, if tracing is on.
    fn finish_trace(&mut self, note: &str) {
        if let Some(line) = self.trace.finish(note) {
            eprintln!("kdetaskbarsync: trace: {line}");
        }
    }

    /// Reports the stored settings and runs the first check.
    fn start(&mut self) -> Res<()> {
        (self.emit)(AppEvent::AutoSync(self.state.auto_sync));
        (self.emit)(AppEvent::SourceMode(self.state.source_mode));
        self.check(self.state.auto_sync)
    }

    /// Runs until `Shutdown` arrives or every sender is dropped.
    fn run(mut self) {
        if let Err(Stop::Shutdown) = self.start() {
            return;
        }
        loop {
            let msg = match self.pending.pop_front() {
                Some(m) => m,
                None => match self.next_tick() {
                    Some(interval) => match self.rx.recv_timeout(interval) {
                        Ok(m) => m,
                        Err(RecvTimeoutError::Timeout) => {
                            if let Err(Stop::Shutdown) = self.tick() {
                                return;
                            }
                            continue;
                        }
                        Err(RecvTimeoutError::Disconnected) => return,
                    },
                    None => match self.rx.recv() {
                        Ok(m) => m,
                        Err(_) => return,
                    },
                },
            };
            if let Err(Stop::Shutdown) = self.handle(msg) {
                return;
            }
        }
    }

    /// Saves the state; a failure is only logged (the value stays in memory).
    fn save_state_logged(&mut self) {
        if let Err(e) = (self.save)(&self.state) {
            eprintln!("kdetaskbarsync: could not save state: {e}");
        }
    }

    fn handle(&mut self, msg: Msg) -> Res<()> {
        match msg {
            Msg::ConfigChanged => {
                // Plasma also saves for reasons that change nothing we watch (and echoes our
                // own writes): only a changed fingerprint is worth a status call.
                self.trace.begin("inotify");
                match self.fingerprints_changed() {
                    Ok(Some(_)) => {
                        let auto = self.state.auto_sync;
                        self.check(auto)
                    }
                    Ok(None) => {
                        self.finish_trace("unchanged");
                        Ok(())
                    }
                    Err(stop) => {
                        self.trace.discard();
                        Err(stop)
                    }
                }
            }
            Msg::SyncNow => {
                self.stuck_syncs = 0;
                self.halted.clear();
                self.sources.clear();
                self.add_tried.clear();
                self.remove_tried.clear();
                self.removed_slots.clear();
                self.check(true)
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
                let changed = self.state.source_mode != mode;
                if changed {
                    self.state.source_mode = mode;
                    if let Err(e) = (self.save)(&self.state) {
                        let text = format!("could not save state: {e}");
                        eprintln!("kdetaskbarsync: {text}");
                        (self.emit)(AppEvent::Error(text));
                    }
                }
                (self.emit)(AppEvent::SourceMode(mode));
                if changed && self.state.auto_sync {
                    self.check(true)
                } else {
                    Ok(())
                }
            }
            Msg::SetLastCheck(at) => {
                if self.state.last_check != at {
                    self.state.last_check = at;
                    // Only logged: a lost timestamp merely brings the next check forward.
                    self.save_state_logged();
                }
                Ok(())
            }
            Msg::SetUpdateCheck(on) => {
                if self.state.update_check != on {
                    self.state.update_check = on;
                    self.save_state_logged();
                }
                Ok(())
            }
            Msg::SetIgnoredVersion(tag) => {
                if self.state.ignored_version != tag {
                    self.state.ignored_version = tag;
                    self.save_state_logged();
                }
                Ok(())
            }
            Msg::SetNotifiedVersion(tag) => {
                if self.state.notified_version != tag {
                    self.state.notified_version = tag;
                    self.save_state_logged();
                }
                Ok(())
            }
            Msg::Shutdown => Err(Stop::Shutdown),
        }
    }

    /// True if the poll tick is active: auto-sync is on, polling is not disabled and Plasma
    /// is connected (while it is not, the backoff in `call` does the waiting).
    fn pollable(&self) -> bool {
        self.state.auto_sync && self.state.poll_ms > 0 && self.api.is_some() && self.ever_connected
    }

    /// How long to wait for a message before polling; `None` waits for ever.
    fn next_tick(&self) -> Option<Duration> {
        if self.pollable() {
            effective_poll(self.state.poll_ms, self.last_fp)
        } else {
            None
        }
    }

    /// Reads the fingerprints and compares them with `last_seen`: `Some(fingerprints)` if a
    /// widget changed, appeared or vanished.
    fn fingerprints_changed(&mut self) -> Res<Option<HashMap<u32, String>>> {
        let took = Cell::new(Duration::ZERO);
        let report = self.call(|p| {
            let started = Instant::now();
            let result = p.fingerprints();
            took.set(started.elapsed());
            result
        })?;
        self.last_fp = took.get();
        self.trace.mark("fp");
        let seen: HashMap<u32, String> = report
            .results
            .into_iter()
            .map(|e| (e.widget, seen_value(&e.logical_key(), &e.fp)))
            .collect();
        Ok((seen != self.last_seen).then_some(seen))
    }

    /// The poll tick: a cheap fingerprint read, and the full check only if something changed.
    fn tick(&mut self) -> Res<()> {
        if !self.pollable() {
            return Ok(());
        }
        self.trace.begin("poll");
        let seen = match self.fingerprints_changed() {
            Ok(Some(seen)) => seen,
            Ok(None) | Err(Stop::Failed) => {
                self.trace.discard(); // quiet polls are not logged
                return Ok(());
            }
            Err(stop) => {
                self.trace.discard();
                return Err(stop);
            }
        };
        match self.check(true) {
            Err(Stop::Failed) => {
                // Do not retry the same broken state at every tick; wait for the next change.
                self.last_seen = seen;
                Ok(())
            }
            other => other,
        }
    }

    /// Runs one check cycle: read the status, let the planner decide and, if `allow_sync`,
    /// apply the plan. A cycle that finds a widget changed under its feet is repeated.
    fn check(&mut self, allow_sync: bool) -> Res<()> {
        self.trace.begin("check");
        let result = self.check_rounds(allow_sync);
        self.finish_trace("");
        result
    }

    fn check_rounds(&mut self, allow_sync: bool) -> Res<()> {
        let mut retries = 0;
        loop {
            match self.cycle(allow_sync)? {
                Cycle::Done => return Ok(()),
                // terminates: the next status is read against a non-empty snapshot
                Cycle::Again => {}
                Cycle::Stale if retries < MAX_STALE_RETRIES => retries += 1,
                Cycle::Stale => {
                    self.report_error(
                        "sync: widgets kept changing while writing, giving up for now",
                    );
                    let report = self.read_status()?;
                    self.emit_status(report);
                    return Ok(());
                }
            }
        }
    }

    fn read_status(&mut self) -> Res<Report> {
        let input = status_input_for(&self.snapshot);
        self.call(|p| p.status_with(&input))
    }

    fn cycle(&mut self, allow_sync: bool) -> Res<Cycle> {
        let report = self.read_status()?;
        self.trace.mark("status");
        let legacy = report.results.iter().any(|w| w.status == Status::Master);
        let now = Instant::now();
        self.recently_written
            .retain(|_, at| now.saturating_duration_since(*at) < RECENT_KEEP);
        let plan = planner::decide(&Input {
            report: &report,
            snapshot: &self.snapshot,
            mode: self.state.source_mode,
            recently_written: &self.recently_written,
            now,
            settle: SETTLE,
            force_source: None,
            primary_seen: &self.primary_seen,
        });
        self.trace.mark("plan");
        if !allow_sync {
            // Display only: the planner's view of who changed, nothing is written or committed.
            self.emit_source(&plan, &report);
            self.emit_status(report);
            return Ok(Cycle::Done);
        }
        let mut syncing: Vec<&TypePlan> = Vec::new();
        // types the planner wants to write but that are stopped; their plan is not committed
        let mut stopped: HashSet<&str> = HashSet::new();
        for tp in plan.types.iter().filter(|tp| writes(tp)) {
            if self.halted.contains(&tp.key) || self.flip_flopping(tp, now) {
                stopped.insert(tp.key.as_str());
            } else {
                syncing.push(tp);
            }
        }
        let adds = self.allowed_adds(&plan, &stopped);
        let removes = self.allowed_removes(&plan, &stopped);
        self.report_kept(&plan);
        if syncing.is_empty() && adds.is_empty() && removes.is_empty() {
            // a new key of a type that is created on the other panels: look again against
            // the stored key, only then the report lists the panels that lack it
            let new_add_key = plan.types.iter().any(|tp| {
                tp.model.is_some()
                    && tp.new_snapshot.is_some()
                    && self.snapshot.entry(&tp.key).is_none()
                    && !stopped.contains(tp.key.as_str())
            });
            self.commit(&plan, &stopped);
            self.stuck_syncs = 0;
            self.primary_seen = plan.primary_seen.clone();
            if (legacy && self.snapshot.entries().next().is_some()) || new_add_key {
                return Ok(Cycle::Again);
            }
            let report = self.rebaselined(report)?;
            self.emit_status(report);
            return Ok(Cycle::Done);
        }
        if self.stuck_syncs >= MAX_STUCK_SYNCS {
            self.report_error("automatic sync does not converge, giving up until \"sync now\"");
            self.emit_status(report);
            return Ok(Cycle::Done);
        }

        // Write-ahead: the snapshot already says what the panels are about to look like and
        // that this is not verified yet. A crash in between is then a recovery, not a conflict.
        // The keys that get new widgets are part of it.
        let writing: Vec<&TypePlan> = plan
            .types
            .iter()
            .filter(|tp| {
                syncing.iter().any(|s| s.key == tp.key)
                    || adds.iter().any(|a| a.key == tp.key)
                    || removes.iter().any(|r| r.key == tp.key)
            })
            .collect();
        let backup = self.snapshot.clone();
        let mut write_ahead = false;
        for tp in &writing {
            if let Some(new) = &tp.new_snapshot {
                self.store_type(&tp.key, new);
                write_ahead = true;
            }
        }
        if write_ahead {
            self.snapshot.set_pending(true);
            self.persist_snapshot();
        }

        let input = script_input(&syncing, &adds, &removes);
        // Tried before the call: whatever happens to it, it is not repeated on its own.
        for add in &adds {
            self.add_tried
                .insert((add.panel, add.key.clone()), add_stamp(add));
        }
        for remove in &removes {
            self.remove_tried.insert(remove.widget);
            self.removed_slots
                .insert((remove.panel, remove.key.clone()));
        }
        let done = self.call(|p| p.sync_with(&input))?;
        self.trace.mark("sync");
        self.last_sync = Some(SystemTime::now());
        let written = Instant::now();
        for w in done.results.iter().filter(|w| !w.changed_keys.is_empty()) {
            if let Some(id) = w.widget {
                self.recently_written.insert(id, written);
            }
        }
        // Remember what was created at once: the later removal depends on it.
        let created: Vec<(String, u32)> = done
            .added
            .iter()
            .filter_map(|a| Some((a.key.clone(), a.widget?)))
            .collect();
        for (_, id) in &created {
            self.recently_written.insert(*id, written);
        }
        self.record_created(&created);
        if let Some(first) = done.errors.first() {
            self.report_error(format!("sync: {first}"));
        }
        self.report_add_errors(&done);
        if done.results.iter().any(|w| w.stale) {
            // The user touched a widget between status and write: forget the write-ahead, the
            // next round plans from what is there now.
            self.snapshot = backup;
            self.record_created(&created);
            self.persist_snapshot();
            return Ok(Cycle::Stale);
        }

        let mut after = self.read_status()?;
        if !removes.is_empty() {
            // plasmashell lists a removed widget for a moment longer: look again before judging
            after = self.settle_removes(&removes, after)?;
        }
        self.trace.mark("verify");
        self.report_missing_adds(&adds, &done, &after);
        let gone = self.verify_removes(&removes, &done, &after);
        let synced: HashSet<&str> = writing.iter().map(|tp| tp.key.as_str()).collect();
        let converged = !after.results.iter().any(|w| {
            synced.contains(w.logical_key().as_str())
                && (w.needs_sync() || w.status == Status::Error)
        });
        if converged {
            self.commit(&plan, &stopped);
            self.record_created(&created); // the commit stores the planned members
            self.stuck_syncs = 0;
        } else {
            self.stuck_syncs += 1;
        }
        if !gone.is_empty() && self.snapshot.forget_widgets(&gone) {
            self.persist_snapshot();
        }
        // Every planned removal verified: the primary's view is the new proof. Else the proof
        // stays, so that "sync now" can try the rest again.
        self.primary_seen = if !removes.is_empty() && gone.len() == removes.len() {
            planner::primary_widgets(&after)
        } else {
            plan.primary_seen.clone()
        };
        let notice = notice_of(&syncing);
        (self.emit)(AppEvent::Notice(notice));
        self.emit_source(&plan, &report);
        if legacy && converged && self.snapshot.entries().next().is_some() {
            return Ok(Cycle::Again);
        }
        let after = self.rebaselined(after)?;
        self.emit_status(after);
        Ok(Cycle::Done)
    }

    /// The adds of the plan that may run now: not for a stopped or halted key, not one that was
    /// already tried for the same config, not into a slot that was just emptied by a removal. A refused add also cuts off the later instances of
    /// its panel and type (their ordinals would be wrong).
    fn allowed_adds<'p>(&self, plan: &'p Plan, stopped: &HashSet<&str>) -> Vec<&'p Add> {
        let mut cut: HashSet<(u32, &str)> = HashSet::new();
        let mut out = Vec::new();
        for add in &plan.adds {
            let group = (add.panel, add.widget_type.as_str());
            let tried = self.add_tried.get(&(add.panel, add.key.clone()));
            let refused = stopped.contains(add.key.as_str())
                || self.halted.contains(&add.key)
                || self.removed_slots.contains(&(add.panel, add.key.clone()))
                || tried.is_some_and(|stamp| *stamp == add_stamp(add));
            if cut.contains(&group) || refused {
                cut.insert(group);
            } else {
                out.push(add);
            }
        }
        out
    }

    /// The removals of the plan that may run now: not for a halted or stopped type, not a widget
    /// that was already tried in this run.
    fn allowed_removes<'p>(&self, plan: &'p Plan, stopped: &HashSet<&str>) -> Vec<&'p Remove> {
        let stopped_type = |ty: &str| {
            stopped
                .iter()
                .copied()
                .chain(self.halted.iter().map(String::as_str))
                .any(|key| split_logical_key(key).0 == ty)
        };
        plan.removes
            .iter()
            .filter(|r| {
                !self.remove_tried.contains(&r.widget) && !stopped_type(split_logical_key(&r.key).0)
            })
            .collect()
    }

    /// Reads the status again while a widget that was removed is still listed, at most
    /// `Timing::remove_checks` times.
    fn settle_removes(&mut self, removes: &[&Remove], mut after: Report) -> Res<Report> {
        let listed = |report: &Report| {
            removes
                .iter()
                .any(|r| report.results.iter().any(|w| w.widget == Some(r.widget)))
        };
        for _ in 0..self.timing.remove_checks {
            if !listed(&after) {
                break;
            }
            self.wait(self.timing.remove_settle)?;
            after = self.read_status()?;
        }
        Ok(after)
    }

    /// The ids of the widgets that are really gone after their removal. Every other one is
    /// reported (with the script's reason if it gave one) and stays as it is.
    fn verify_removes(&mut self, removes: &[&Remove], done: &Report, after: &Report) -> Vec<u32> {
        let mut gone = Vec::new();
        for r in removes {
            if !after.results.iter().any(|w| w.widget == Some(r.widget)) {
                gone.push(r.widget);
                continue;
            }
            let why = done
                .removed
                .iter()
                .find(|d| d.widget == Some(r.widget))
                .and_then(|d| d.error.clone())
                .unwrap_or_else(|| "das Widget ist nach dem Entfernen noch vorhanden".into());
            self.report_error(format!(
                "Widget entfernen fehlgeschlagen: {} auf Panel {} (Widget {}): {why}",
                key_name(&r.key),
                r.panel,
                r.widget
            ));
        }
        gone
    }

    /// Reports the copies that stay although their counterpart on the primary panel is gone.
    fn report_kept(&mut self, plan: &Plan) {
        for k in &plan.kept {
            self.report_error(format!(
                "Widget nicht entfernt: {} auf Panel {} (Widget {}) wurde nicht vom Sync angelegt",
                key_name(&k.key),
                k.panel,
                k.widget
            ));
        }
    }

    /// Records widgets the sync created in the snapshot (as members and in `created`).
    fn record_created(&mut self, created: &[(String, u32)]) {
        if created.is_empty() {
            return;
        }
        let mut by_key: BTreeMap<&str, Vec<u32>> = BTreeMap::new();
        for (key, id) in created {
            by_key.entry(key.as_str()).or_default().push(*id);
        }
        for (key, ids) in by_key {
            if !self.snapshot.record_created(key, &ids) {
                self.report_error(format!(
                    "created widget(s) {ids:?} for {key} could not be recorded in the snapshot"
                ));
            }
        }
        self.persist_snapshot();
    }

    /// Reports every add the script refused or that failed after the widget was created.
    fn report_add_errors(&mut self, done: &Report) {
        for a in &done.added {
            let name = key_name(&a.key);
            if let Some(e) = &a.error {
                let id = a
                    .widget
                    .map_or(String::new(), |id| format!(" (Widget {id} wurde angelegt)"));
                self.report_error(format!(
                    "Widget anlegen fehlgeschlagen: {name} auf Panel {}{id}: {e}",
                    a.panel
                ));
            } else if a.positioned.as_deref() == Some("end") {
                self.report_error(format!(
                    "{name} auf Panel {} konnte nicht positioniert werden und steht am Ende",
                    a.panel
                ));
            }
        }
    }

    /// An add that was reported as done but whose widget is not in the next status.
    fn report_missing_adds(&mut self, adds: &[&Add], done: &Report, after: &Report) {
        for add in adds {
            let failed = done
                .added
                .iter()
                .any(|a| a.panel == add.panel && a.key == add.key && a.error.is_some());
            let visible = after.results.iter().any(|w| {
                w.panel == add.panel && w.status != Status::Missing && w.logical_key() == add.key
            });
            if !failed && !visible {
                self.report_error(format!(
                    "Widget {} auf Panel {} wurde angelegt, erscheint aber nicht im Status",
                    key_name(&add.key),
                    add.panel
                ));
            }
        }
    }

    /// Records the source of a planned user change and stops the type if it keeps alternating
    /// between panels (two panels undoing each other, e.g. through a setting that one of them
    /// rewrites). Returns true if the type is stopped now.
    fn flip_flopping(&mut self, tp: &TypePlan, now: Instant) -> bool {
        let (Action::Sync(sync), Reason::SingleSource | Reason::SameChange) =
            (&tp.action, tp.reason)
        else {
            return false;
        };
        let Source::Panel(panel) = sync.source else {
            return false;
        };
        let log = self.sources.entry(tp.key.clone()).or_default();
        while log
            .front()
            .is_some_and(|(at, _)| now.saturating_duration_since(*at) > FLIP_WINDOW)
        {
            log.pop_front();
        }
        if log.back().map(|(_, p)| *p) != Some(panel) {
            log.push_back((now, panel));
        }
        if log.len() < FLIP_LIMIT {
            return false;
        }
        let panels: BTreeSet<u32> = log.iter().map(|(_, p)| *p).collect();
        let list: Vec<String> = panels.iter().map(u32::to_string).collect();
        let text = format!(
            "{FLIP_FLOP_PREFIX} zwischen Panel {} ({}), Auto-Sync für diesen Typ gestoppt. \"Jetzt syncen\" setzt ihn fort.",
            list.join(" und "),
            key_name(&tp.key),
        );
        self.halted.insert(tp.key.clone());
        self.report_error(text);
        true
    }

    /// Stores a planned canonical config and member list in the snapshot (memory only).
    fn store_type(&mut self, widget_type: &str, new: &planner::NewSnapshot) {
        match serde_json::to_value(&new.canonical) {
            Ok(value) => self
                .snapshot
                .set_entry(widget_type, value, new.members.clone()),
            Err(e) => self.report_error(format!("could not store the snapshot: {e}")),
        }
    }

    /// Saves the snapshot; a failure is reported but does not stop the sync.
    fn persist_snapshot(&mut self) {
        if let Err(e) = (self.save_snapshot)(&self.snapshot) {
            let text = format!("could not save snapshot: {e}");
            eprintln!("kdetaskbarsync: {text}");
            self.report_error(text);
        }
    }

    /// Makes the planned snapshots of the verified (or never changing) types final and clears
    /// `pending`. Types in `skip` stay as they are.
    fn commit(&mut self, plan: &Plan, skip: &HashSet<&str>) {
        let before = self.snapshot.clone();
        for tp in &plan.types {
            if let Some(new) = &tp.new_snapshot
                && !skip.contains(tp.key.as_str())
            {
                self.store_type(&tp.key, new);
            }
        }
        self.snapshot.set_pending(false);
        if self.snapshot != before {
            self.persist_snapshot();
        }
    }

    /// A status read before the snapshot got new types compared against the legacy master or
    /// had no baseline for them: read it again so the table shows the final state.
    fn rebaselined(&mut self, report: Report) -> Res<Report> {
        let outdated = report.results.iter().any(|w| {
            w.status == Status::Master
                || (w.status == Status::NoBaseline
                    && self.snapshot.entry(&w.logical_key()).is_some())
        });
        if outdated {
            self.read_status()
        } else {
            Ok(report)
        }
    }

    /// Reports the panel the planned change comes from, for the window.
    fn emit_source(&self, plan: &Plan, report: &Report) {
        let panel = plan
            .types
            .iter()
            .find_map(|tp| match (&tp.action, tp.reason) {
                (
                    Action::Sync(sync),
                    Reason::SingleSource
                    | Reason::SameChange
                    | Reason::Merged
                    | Reason::Conflict
                    | Reason::Primary
                    | Reason::Forced,
                ) => match &sync.source {
                    Source::Panel(panel) => Some(*panel),
                    Source::Merged(panels) => panels.first().copied(),
                    Source::Canonical => None,
                },
                _ => None,
            });
        let source = panel.and_then(|p| {
            let screen = report.results.iter().find(|w| w.panel == p)?.screen;
            Some((p, screen))
        });
        if source.is_some() {
            (self.emit)(AppEvent::LastSource(source));
        }
    }

    /// Emits the status of a finished check and remembers the fingerprints it saw.
    fn emit_status(&mut self, report: Report) {
        self.last_seen = seen_in(&report);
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
    use crate::config::{Entry, Value};
    use crate::plasma::{Added, FpEntry, FpReport, Master, Mode, Primary, Removed, WidgetResult};
    use std::cell::{Cell, RefCell};
    use std::rc::Rc;

    const TASKS: &str = "org.kde.plasma.icontasks";
    const TRAY: &str = "org.kde.plasma.systemtray";
    // logical keys of the single instance of each type
    const TASKS_K: &str = "org.kde.plasma.icontasks#0";
    const TRAY_K: &str = "org.kde.plasma.systemtray#0";
    /// The panel on screen 0.
    const PRIMARY: u32 = 179;
    const PANELS: [(u32, i32); 3] = [(179, 0), (104, 1), (79, 2)];
    const BASE_L: [&str; 3] = [
        "applications:a.desktop",
        "applications:b.desktop",
        "applications:c.desktop",
    ];
    const BASE_T: [&str; 2] = ["org.kde.plasma.a", "org.kde.plasma.b"];

    /// Widget ids: the task manager of panel `p` is `p + 1000`, its tray `p + 2000`.
    fn tw(panel: u32) -> u32 {
        panel + 1000
    }
    fn yw(panel: u32) -> u32 {
        panel + 2000
    }

    fn entry(list: bool, set: bool, items: &[&str]) -> Entry {
        Entry {
            list,
            set,
            v: Value::List(items.iter().map(|s| s.to_string()).collect()),
        }
    }

    fn cfg(entries: Vec<(&str, Entry)>) -> Config {
        Config {
            keys: entries.iter().map(|(k, _)| k.to_string()).collect(),
            vals: entries
                .into_iter()
                .map(|(k, e)| (k.to_string(), e))
                .collect(),
        }
    }

    fn tasks(launchers: &[&str]) -> Config {
        cfg(vec![
            (
                "indicateAudioStreams",
                Entry {
                    list: false,
                    set: false,
                    v: Value::Scalar("false".into()),
                },
            ),
            ("launchers", entry(true, false, launchers)),
        ])
    }

    fn tray(extra: &[&str]) -> Config {
        cfg(vec![
            ("extraItems", entry(true, true, extra)),
            ("hiddenItems", entry(true, true, &["h"])),
        ])
    }

    fn strs(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    fn with(base: &[&str], extra: &str) -> Vec<String> {
        let mut v = strs(base);
        v.push(extra.to_string());
        v
    }

    fn launchers(c: &Config) -> Vec<String> {
        match &c.vals["launchers"].v {
            Value::List(l) => l.clone(),
            Value::Scalar(s) => vec![s.clone()],
        }
    }

    fn set_launchers(c: &mut Config, items: &[String]) {
        let items: Vec<&str> = items.iter().map(String::as_str).collect();
        c.vals
            .insert("launchers".into(), entry(true, false, &items));
    }

    /// An edit the user makes at a chosen moment, and whether it stays armed for later calls.
    type Race = (Rc<dyn Fn(&mut Vec<FakeWidget>)>, bool);

    #[derive(Clone)]
    struct FakeWidget {
        panel: u32,
        screen: i32,
        ty: &'static str,
        /// Ordinal among the widgets of the type on the panel.
        instance: u32,
        widget: u32,
        config: Config,
    }

    /// Three panels (179/104/79 on screens 0/1/2), each with a task manager and a tray, all
    /// looking the same.
    fn world() -> Vec<FakeWidget> {
        PANELS
            .iter()
            .flat_map(|&(panel, screen)| {
                [
                    FakeWidget {
                        panel,
                        screen,
                        ty: TASKS,
                        instance: 0,
                        widget: tw(panel),
                        config: tasks(&BASE_L),
                    },
                    FakeWidget {
                        panel,
                        screen,
                        ty: TRAY,
                        instance: 0,
                        widget: yw(panel),
                        config: tray(&BASE_T),
                    },
                ]
            })
            .collect()
    }

    /// A snapshot in which `BASE_L`/`BASE_T` are agreed and all three panels are members.
    fn agreed() -> Snapshot {
        let mut snap = Snapshot::default();
        let value = |c: Config| serde_json::to_value(c).expect("serialises");
        let members = |f: fn(u32) -> u32| PANELS.iter().map(|(p, _)| f(*p)).collect::<Vec<_>>();
        let mut t = members(tw);
        t.sort_unstable();
        let mut y = members(yw);
        y.sort_unstable();
        snap.set_entry(TASKS_K, value(tasks(&BASE_L)), t);
        snap.set_entry(TRAY_K, value(tray(&BASE_T)), y);
        snap
    }

    /// Fake plasmashell: a list of widgets that status, sync and fp calls read and write like
    /// the real script does (compare against `DESIRED`, compare-and-swap with `EXPECT`,
    /// restrict writes to `TARGETS`).
    #[derive(Default)]
    struct Sim {
        widgets: Vec<FakeWidget>,
        log: Vec<&'static str>,
        /// Script mode and input of every call, in order.
        inputs: Vec<(Mode, ScriptInput)>,
        /// Widget ids written by sync calls, in order.
        writes: Vec<u32>,
        /// A sync that never changes anything.
        stuck: bool,
        /// Errors returned by the next calls, in order.
        fail_next: VecDeque<PlasmaError>,
        /// Errors returned by the next status calls only, in order.
        fail_status: VecDeque<PlasmaError>,
        /// Errors returned by the next connection attempts, in order.
        connect_fail: VecDeque<PlasmaError>,
        connects: u32,
        /// The user edits something right before the next sync call looks at the widgets
        /// (the closure, and whether it stays armed for later calls).
        race: Option<Race>,
        /// Creations asked for by sync calls: (panel, key, new widget id).
        created: Vec<(u32, String, u32)>,
        /// Every creation fails with an error and no widget.
        add_fails: bool,
        /// A creation reports success and a widget id, but no widget ever shows up.
        add_ghosts: bool,
        /// Widget ids `remove()` was called for successfully, in order.
        removed: Vec<u32>,
        /// Every removal fails with an error and the widget stays.
        remove_fails: bool,
        /// A removal reports success, but the widget stays for ever.
        remove_ghosts: bool,
        /// A removed widget is still listed by this many more status calls.
        remove_lag: u32,
        /// Removed widgets that are still listed: id and status calls left.
        lingering: Vec<(u32, u32)>,
    }

    impl Sim {
        fn count(&self, what: &str) -> usize {
            self.log.iter().filter(|l| **l == what).count()
        }

        /// What the script does for one `ADD` entry: refuses what it must refuse, otherwise
        /// creates the widget with the desired config (or fakes it, see `add_ghosts`).
        fn create(&mut self, req: &AddRequest, desired: &Desired) -> Added {
            let mut out = Added {
                panel: req.panel,
                key: req.key.clone(),
                widget: None,
                index: None,
                positioned: None,
                repaired_keys: None,
                verified_in_sync: None,
                error: None,
            };
            let on_panel = |w: &&FakeWidget| w.panel == req.panel;
            let screen = self.widgets.iter().find(on_panel).map(|w| w.screen);
            let has_bar = self
                .widgets
                .iter()
                .filter(on_panel)
                .any(|w| crate::plasma::TASKBAR_TYPES.contains(&w.ty));
            let have = self
                .widgets
                .iter()
                .filter(on_panel)
                .filter(|w| w.ty == req.widget_type)
                .count();
            let refusal = if req.widget_type != SM {
                Some("type is not allowed to be added")
            } else if !screen.is_some_and(|s| s >= 0) || !has_bar {
                Some("panel has no task manager")
            } else if usize::try_from(req.instance) != Ok(have) {
                Some("instance ordinal mismatch")
            } else if !desired.contains_key(&req.key) {
                Some("no desired config")
            } else {
                None
            };
            if let Some(why) = refusal {
                out.error = Some(why.into());
            } else if self.add_fails {
                out.error = Some("addWidget failed: boom".into());
            } else {
                let id = 9000 + u32::try_from(self.created.len()).unwrap_or(0);
                if !self.add_ghosts {
                    self.widgets.push(FakeWidget {
                        panel: req.panel,
                        screen: screen.unwrap_or(0),
                        ty: SM,
                        instance: req.instance,
                        widget: id,
                        config: desired[&req.key].clone(),
                    });
                }
                self.created.push((req.panel, req.key.clone(), id));
                out.widget = Some(id);
                out.index = Some(3);
                out.positioned = Some("anchor".into());
                out.verified_in_sync = Some(true);
            }
            out
        }
    }

    impl Sim {
        /// What the script does for one `REMOVE` entry: refuses the primary panel and
        /// everything that does not match its key, otherwise removes the widget (or fakes it).
        fn remove(&mut self, req: &RemoveRequest, input: &ScriptInput) -> Removed {
            let mut out = Removed {
                panel: req.panel,
                key: req.key.clone(),
                widget: Some(req.widget),
                error: None,
            };
            let (ty, n) = crate::plasma::split_logical_key(&req.key);
            let screen = self
                .widgets
                .iter()
                .find(|w| w.panel == req.panel)
                .map(|w| w.screen);
            let found = self
                .widgets
                .iter()
                .find(|w| w.panel == req.panel && w.widget == req.widget);
            let refusal = if screen.is_none_or(|s| s <= 0) {
                Some("panel is on screen 0")
            } else if ty != SM {
                Some("type is not allowed to be removed")
            } else if input
                .targets
                .as_ref()
                .is_some_and(|t| !t.contains(&req.panel))
            {
                Some("panel is not targeted")
            } else if found.is_none_or(|w| w.ty != ty || w.instance != n) {
                Some("no such widget with this key")
            } else {
                None
            };
            if let Some(why) = refusal {
                out.error = Some(why.into());
            } else if self.remove_fails {
                out.error = Some("remove failed: boom".into());
            } else {
                self.removed.push(req.widget);
                if self.remove_lag > 0 {
                    self.lingering.push((req.widget, self.remove_lag));
                } else if !self.remove_ghosts {
                    self.drop_widget(req.widget);
                }
            }
            out
        }

        /// Takes a widget away; the instances of its type behind it move up.
        fn drop_widget(&mut self, widget: u32) {
            let Some(at) = self.widgets.iter().position(|w| w.widget == widget) else {
                return;
            };
            let gone = self.widgets.remove(at);
            for w in self.widgets.iter_mut() {
                if w.panel == gone.panel && w.ty == gone.ty && w.instance > gone.instance {
                    w.instance -= 1;
                }
            }
        }
    }

    #[derive(Clone, Default)]
    struct Fake(Rc<RefCell<Sim>>);

    impl Fake {
        fn with_world(widgets: Vec<FakeWidget>) -> Fake {
            let fake = Fake::default();
            fake.0.borrow_mut().widgets = widgets;
            fake
        }

        /// The user deletes a widget; the instances of its type behind it move up.
        fn delete(&self, widget: u32) {
            self.0.borrow_mut().drop_widget(widget);
        }

        fn enter(&self, what: &'static str) -> Result<(), PlasmaError> {
            let mut sim = self.0.borrow_mut();
            sim.log.push(what);
            sim.fail_next.pop_front().map_or(Ok(()), Err)
        }

        fn count(&self, what: &str) -> usize {
            self.0.borrow().count(what)
        }

        /// The user changes a widget's config.
        fn edit(&self, widget: u32, f: impl FnOnce(&mut Config)) {
            let mut sim = self.0.borrow_mut();
            let w = sim
                .widgets
                .iter_mut()
                .find(|w| w.widget == widget)
                .expect("widget exists");
            f(&mut w.config);
        }

        fn config(&self, widget: u32) -> Config {
            let sim = self.0.borrow();
            sim.widgets
                .iter()
                .find(|w| w.widget == widget)
                .expect("widget exists")
                .config
                .clone()
        }

        fn launchers(&self, panel: u32) -> Vec<String> {
            launchers(&self.config(tw(panel)))
        }

        fn is_uniform(&self, ty: &str) -> bool {
            let sim = self.0.borrow();
            let mut canons = sim
                .widgets
                .iter()
                .filter(|w| w.ty == ty)
                .map(|w| w.config.canon());
            let first = canons.next();
            canons.all(|c| Some(c) == first)
        }
    }

    impl FakeWidget {
        /// Logical key `type#n`.
        fn key(&self) -> String {
            format!("{}#{}", self.ty, self.instance)
        }
    }

    /// The result for a logical key that a panel lacks.
    fn missing_result(panel: u32, screen: i32, key: &str) -> WidgetResult {
        let (ty, instance) = crate::plasma::split_logical_key(key);
        WidgetResult {
            panel,
            screen,
            widget_type: ty.to_string(),
            widget: None,
            instance: Some(instance),
            status: Status::Missing,
            changed_keys: vec![],
            diff_keys: None,
            verified_in_sync: None,
            reorder_only_keys: None,
            unresolved_keys: None,
            repaired_keys: None,
            error: None,
            config: None,
            canon: None,
            fp: None,
            stale: false,
            not_targeted: false,
        }
    }

    fn result_of(w: &FakeWidget, status: Status) -> WidgetResult {
        WidgetResult {
            panel: w.panel,
            screen: w.screen,
            widget_type: w.ty.to_string(),
            widget: Some(w.widget),
            instance: Some(w.instance),
            status,
            changed_keys: vec![],
            diff_keys: (status == Status::Differs).then(|| vec!["launchers".to_string()]),
            verified_in_sync: None,
            reorder_only_keys: None,
            unresolved_keys: None,
            repaired_keys: None,
            error: None,
            config: Some(w.config.clone()),
            canon: Some(w.config.canon()),
            fp: Some(w.config.canon().fp()),
            stale: false,
            not_targeted: false,
        }
    }

    fn report_of(mode: Mode, results: Vec<WidgetResult>) -> Report {
        Report {
            mode,
            plasma: "6.8.4".into(),
            master: Some(Master {
                panel: PRIMARY,
                screen: 0,
                candidates: 1,
            }),
            primary: Some(Primary {
                panel: PRIMARY,
                screen: 0,
            }),
            results,
            skipped: vec![],
            errors: vec![],
            added: vec![],
            removed: vec![],
        }
    }

    impl PlasmaApi for Fake {
        fn run(&self, mode: Mode, input: &ScriptInput) -> Result<Report, PlasmaError> {
            self.0.borrow_mut().inputs.push((mode, input.clone()));
            match mode {
                Mode::Status => self.status_impl(input),
                Mode::Sync => self.sync_impl(input),
                Mode::Fp => Err(PlasmaError::Script("use fingerprints()".into())),
            }
        }

        fn fingerprints(&self) -> Result<FpReport, PlasmaError> {
            self.enter("fp")?;
            let sim = self.0.borrow();
            Ok(FpReport {
                results: sim
                    .widgets
                    .iter()
                    .filter(|w| w.screen >= 0)
                    .map(|w| FpEntry {
                        panel: w.panel,
                        screen: w.screen,
                        widget_type: w.ty.to_string(),
                        widget: w.widget,
                        instance: Some(w.instance),
                        fp: w.config.canon().fp(),
                    })
                    .collect(),
                errors: vec![],
            })
        }
    }

    impl Fake {
        fn status_impl(&self, input: &ScriptInput) -> Result<Report, PlasmaError> {
            self.enter("status")?;
            if let Some(e) = self.0.borrow_mut().fail_status.pop_front() {
                return Err(e);
            }
            {
                // removed widgets that plasmashell still lists go away call by call
                let mut sim = self.0.borrow_mut();
                let (due, waiting): (Vec<_>, Vec<_>) = std::mem::take(&mut sim.lingering)
                    .into_iter()
                    .partition(|(_, n)| *n == 0);
                sim.lingering = waiting.into_iter().map(|(w, n)| (w, n - 1)).collect();
                for (widget, _) in due {
                    sim.drop_widget(widget);
                }
            }
            let sim = self.0.borrow();
            let mut results = Vec::new();
            for w in sim.widgets.iter().filter(|w| w.screen >= 0) {
                let canon = w.config.canon();
                let status = match &input.desired {
                    Some(desired) => match desired.get(&w.key()) {
                        None => Status::NoBaseline,
                        Some(c) if c.canon() == canon => Status::InSync,
                        Some(_) => Status::Differs,
                    },
                    // legacy: the first widget of each type on screen 0 is the master; the
                    // script never reads the nested types in this mode
                    None if w.ty == SM => continue,
                    None => {
                        let master = sim
                            .widgets
                            .iter()
                            .find(|m| m.ty == w.ty && m.screen == 0)
                            .map(|m| (m.widget, m.config.canon()));
                        match master {
                            Some((id, _)) if id == w.widget => Status::Master,
                            _ if w.screen == 0 => continue,
                            Some((_, c)) if c == canon => Status::InSync,
                            Some(_) => Status::Differs,
                            None => continue,
                        }
                    }
                };
                results.push(result_of(w, status));
            }
            // like the script: a logical key of DESIRED that a panel lacks is "missing" there
            if let Some(desired) = &input.desired {
                let panels: BTreeSet<(i32, u32)> = sim
                    .widgets
                    .iter()
                    .filter(|w| w.screen >= 0)
                    .map(|w| (w.screen, w.panel))
                    .collect();
                for (screen, panel) in panels {
                    for key in desired.keys() {
                        let (ty, n) = crate::plasma::split_logical_key(key);
                        let there = sim
                            .widgets
                            .iter()
                            .any(|w| w.panel == panel && w.ty == ty && w.instance == n);
                        if !there {
                            results.push(missing_result(panel, screen, key));
                        }
                    }
                }
            }
            Ok(report_of(Mode::Status, results))
        }

        fn sync_impl(&self, input: &ScriptInput) -> Result<Report, PlasmaError> {
            self.enter("sync")?;
            let race = {
                let mut sim = self.0.borrow_mut();
                match sim.race.take() {
                    Some((f, repeat)) => {
                        if repeat {
                            sim.race = Some((f.clone(), true));
                        }
                        Some(f)
                    }
                    None => None,
                }
            };
            let mut guard = self.0.borrow_mut();
            let sim = &mut *guard;
            if let Some(f) = race {
                f(&mut sim.widgets);
            }
            let desired = input.desired.clone().unwrap_or_default();
            let mut removed = Vec::new();
            for req in input.remove.iter().flatten() {
                removed.push(sim.remove(req, input));
            }
            let mut added = Vec::new();
            for req in input.add.iter().flatten() {
                added.push(sim.create(req, &desired));
            }
            let mut results = Vec::new();
            for w in sim.widgets.iter_mut().filter(|w| w.screen >= 0) {
                let Some(want) = desired.get(&w.key()) else {
                    continue;
                };
                let differs = w.config.canon() != want.canon();
                let mut r = result_of(
                    w,
                    if differs {
                        Status::Differs
                    } else {
                        Status::InSync
                    },
                );
                if differs {
                    let targeted = input.targets.as_ref().is_none_or(|t| t.contains(&w.panel));
                    let expected = input.expect.as_ref().and_then(|e| e.get(&w.widget));
                    if !targeted {
                        r.not_targeted = true;
                    } else if expected.is_some_and(|fp| *fp != w.config.canon().fp()) {
                        r.stale = true;
                    } else if !sim.stuck {
                        w.config = want.clone();
                        sim.writes.push(w.widget);
                        r.changed_keys = vec!["launchers".into()];
                        r.verified_in_sync = Some(true);
                    }
                }
                results.push(r);
            }
            let mut report = report_of(Mode::Sync, results);
            report.added = added;
            report.removed = removed;
            Ok(report)
        }
    }

    type SaveStateFn = Rc<dyn Fn(&State) -> io::Result<()>>;

    /// How a test worker is set up.
    struct Opts {
        auto_sync: bool,
        mode: SourceMode,
        poll_ms: u32,
        snapshot: Snapshot,
        timing: Timing,
        /// `Shutdown` is sent once this many status events were emitted. Needed when the
        /// worker waits (backoff): a queued `Shutdown` would end that wait right away.
        stop_after_statuses: Option<usize>,
        save_state: SaveStateFn,
    }

    impl Opts {
        fn new(auto_sync: bool) -> Opts {
            Opts {
                auto_sync,
                mode: SourceMode::Any,
                poll_ms: 0,
                snapshot: agreed(),
                timing: fast(),
                stop_after_statuses: None,
                save_state: Rc::new(|_| Ok(())),
            }
        }
    }

    fn fast() -> Timing {
        Timing {
            backoff: vec![Duration::from_millis(1), Duration::from_millis(2)],
            remove_settle: Duration::from_millis(1),
            remove_checks: 5,
        }
    }

    type ConnectFn = Box<dyn FnMut() -> Result<Fake, PlasmaError>>;
    type TestWorker = Worker<Fake, ConnectFn>;

    /// A worker on a fake plus everything it reported and saved.
    struct Rig {
        worker: TestWorker,
        tx: mpsc::Sender<Msg>,
        events: Rc<RefCell<Vec<AppEvent>>>,
        /// `auto_sync` of every saved state.
        states: Rc<RefCell<Vec<bool>>>,
        snapshots: Rc<RefCell<Vec<Snapshot>>>,
    }

    fn rig(sim: &Fake, opts: Opts) -> Rig {
        let (tx, rx) = mpsc::channel();
        let events = Rc::new(RefCell::new(Vec::new()));
        let states = Rc::new(RefCell::new(Vec::new()));
        let snapshots = Rc::new(RefCell::new(Vec::new()));
        let connect_sim = sim.clone();
        let (ev, st, sn) = (events.clone(), states.clone(), snapshots.clone());
        let stop_tx = tx.clone();
        let stop_after = opts.stop_after_statuses;
        let save_state = opts.save_state;
        let connect: ConnectFn = Box::new(move || {
            let mut inner = connect_sim.0.borrow_mut();
            inner.connects += 1;
            match inner.connect_fail.pop_front() {
                Some(e) => Err(e),
                None => Ok(connect_sim.clone()),
            }
        });
        let worker = Worker::new(
            rx,
            connect,
            State {
                auto_sync: opts.auto_sync,
                source_mode: opts.mode,
                poll_ms: opts.poll_ms,
                ..State::default()
            },
            Persist {
                snapshot: opts.snapshot,
                save_state: Box::new(move |s| {
                    st.borrow_mut().push(s.auto_sync);
                    save_state(s)
                }),
                save_snapshot: Box::new(move |s| {
                    sn.borrow_mut().push(s.clone());
                    Ok(())
                }),
            },
            move |e| {
                let mut events = ev.borrow_mut();
                events.push(e);
                let seen = events
                    .iter()
                    .filter(|e| matches!(e, AppEvent::Status { .. }))
                    .count();
                if Some(seen) == stop_after {
                    // The receiver is alive as long as the worker is.
                    let _ = stop_tx.send(Msg::Shutdown);
                }
            },
            opts.timing,
        );
        Rig {
            worker,
            tx,
            events,
            states,
            snapshots,
        }
    }

    struct Outcome {
        events: Vec<AppEvent>,
        /// `auto_sync` of every saved state.
        saved: Vec<bool>,
        snapshots: Vec<Snapshot>,
    }

    impl Outcome {
        fn statuses(&self) -> Vec<(&Report, Option<SystemTime>)> {
            statuses(&self.events)
        }
        fn errors(&self) -> Vec<&str> {
            errors(&self.events)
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

    fn statuses(events: &[AppEvent]) -> Vec<(&Report, Option<SystemTime>)> {
        events
            .iter()
            .filter_map(|e| match e {
                AppEvent::Status { report, last_sync } => Some((report, *last_sync)),
                _ => None,
            })
            .collect()
    }

    fn errors(events: &[AppEvent]) -> Vec<&str> {
        events
            .iter()
            .filter_map(|e| match e {
                AppEvent::Error(t) => Some(t.as_str()),
                _ => None,
            })
            .collect()
    }

    fn notices(events: &[AppEvent]) -> Vec<Option<&str>> {
        events
            .iter()
            .filter_map(|e| match e {
                AppEvent::Notice(n) => Some(n.as_deref()),
                _ => None,
            })
            .collect()
    }

    fn sources(events: &[AppEvent]) -> Vec<Option<(u32, i32)>> {
        events
            .iter()
            .filter_map(|e| match e {
                AppEvent::LastSource(s) => Some(*s),
                _ => None,
            })
            .collect()
    }

    /// Queues `msgs` followed by `Shutdown` (unless `stop_after_statuses` is set) and runs
    /// the worker to completion on this thread.
    fn go(sim: &Fake, opts: Opts, msgs: &[Msg]) -> Outcome {
        let stop_after = opts.stop_after_statuses.is_some();
        let rig = rig(sim, opts);
        for m in msgs {
            rig.tx.send(m.clone()).expect("receiver alive");
        }
        if !stop_after {
            rig.tx.send(Msg::Shutdown).expect("receiver alive");
        }
        let Rig {
            worker,
            tx,
            events,
            states,
            snapshots,
        } = rig;
        worker.run();
        drop(tx);
        Outcome {
            events: events.borrow().clone(),
            saved: states.borrow().clone(),
            snapshots: snapshots.borrow().clone(),
        }
    }

    fn run(sim: &Fake, auto_sync: bool, msgs: &[Msg]) -> Outcome {
        go(sim, Opts::new(auto_sync), msgs)
    }

    fn run_until(sim: &Fake, auto_sync: bool, msgs: &[Msg], statuses: usize) -> Outcome {
        let mut opts = Opts::new(auto_sync);
        opts.stop_after_statuses = Some(statuses);
        go(sim, opts, msgs)
    }

    /// A worker that is driven step by step: nothing runs until the test says so.
    struct Steps {
        rig: Rig,
    }

    impl Steps {
        fn new(sim: Fake, opts: Opts) -> Steps {
            Steps {
                rig: rig(&sim, opts),
            }
        }

        /// Starts the worker (initial events and first check).
        fn started(sim: Fake, opts: Opts) -> Steps {
            let mut steps = Steps::new(sim, opts);
            assert!(steps.rig.worker.start().is_ok());
            steps
        }

        fn send(&mut self, msg: Msg) {
            assert!(self.rig.worker.handle(msg).is_ok());
        }

        fn tick(&mut self) {
            assert!(self.rig.worker.tick().is_ok());
        }

        fn events(&self) -> Vec<AppEvent> {
            self.rig.events.borrow().clone()
        }

        fn snapshot(&self) -> &Snapshot {
            &self.rig.worker.snapshot
        }

        /// The canonical launchers of the task manager in the worker's snapshot.
        fn canonical_launchers(&self) -> Vec<String> {
            let entry = self.snapshot().entry(TASKS_K).expect("tasks in snapshot");
            launchers(&serde_json::from_value::<Config>(entry.canonical.clone()).expect("config"))
        }

        /// Forgets our own writes, as if the settle window had passed.
        fn settle(&mut self) {
            self.rig.worker.recently_written.clear();
        }
    }

    /// The user pins `extra` on the task manager of `panel`.
    fn pin(sim: &Fake, panel: u32, extra: &str) {
        sim.edit(tw(panel), |c| {
            let mut l = launchers(c);
            l.push(extra.to_string());
            set_launchers(c, &l);
        });
    }

    // ---- start-up ----

    #[test]
    fn first_start_adopts_agreeing_panels_without_writing() {
        let sim = Fake::with_world(world());
        let mut opts = Opts::new(true);
        opts.snapshot = Snapshot::default();
        let out = go(&sim, opts, &[]);
        assert_eq!(sim.count("sync"), 0);
        assert_eq!(out.auto_sync_events(), [true]);
        let last = out.snapshots.last().expect("snapshot saved");
        assert!(!last.pending());
        assert_eq!(last.entry(TASKS_K).map(|e| e.members.len()), Some(3));
        assert_eq!(last.entry(TRAY_K).map(|e| e.members.len()), Some(3));
        // the first status was read against the legacy master, so it is read again against
        // the new snapshot and that is what the table shows
        assert_eq!(sim.count("status"), 2);
        let statuses = out.statuses();
        assert_eq!(statuses.len(), 1);
        assert!(statuses[0].0.is_all_in_sync());
        assert!(
            statuses[0]
                .0
                .results
                .iter()
                .all(|w| w.status == Status::InSync)
        );
    }

    #[test]
    fn first_start_lets_the_primary_win_once() {
        let sim = Fake::with_world(world());
        pin(&sim, 104, "applications:own.desktop");
        let mut opts = Opts::new(true);
        opts.snapshot = Snapshot::default();
        let out = go(&sim, opts, &[]);
        assert_eq!(sim.count("sync"), 1);
        assert_eq!(sim.launchers(104), strs(&BASE_L));
        assert!(sim.is_uniform(TASKS));
        assert!(out.statuses().iter().all(|(r, _)| r.is_all_in_sync()));
        assert!(!out.snapshots.last().expect("saved").pending());
        assert!(
            out.statuses()[0].1.is_some(),
            "last_sync is set after a sync"
        );
    }

    #[test]
    fn pending_snapshot_at_start_is_recovered_from_the_canonical_config() {
        // The app died after writing 104 (the user's pin) but before 179 and 79.
        let new = with(&BASE_L, "applications:new.desktop");
        let sim = Fake::with_world(world());
        pin(&sim, 104, "applications:new.desktop");
        let mut snapshot = agreed();
        let mut canonical = tasks(&BASE_L);
        set_launchers(&mut canonical, &new);
        snapshot.set_entry(
            TASKS_K,
            serde_json::to_value(canonical).expect("serialises"),
            vec![1079, 1104, 1179],
        );
        snapshot.set_pending(true);
        let mut opts = Opts::new(true);
        opts.snapshot = snapshot;
        let out = go(&sim, opts, &[]);
        assert_eq!(sim.count("sync"), 1);
        assert!(sim.is_uniform(TASKS));
        assert_eq!(sim.launchers(179), new);
        assert_eq!(sim.launchers(79), new);
        assert!(out.errors().is_empty());
        assert!(notices_none(&out.events), "a recovery is no conflict");
        let last = out.snapshots.last().expect("saved");
        assert!(!last.pending(), "pending is cleared once verified");
    }

    fn notices_none(events: &[AppEvent]) -> bool {
        notices(events).iter().all(Option::is_none)
    }

    #[test]
    fn pending_snapshot_is_cleared_when_everything_already_matches() {
        let sim = Fake::with_world(world());
        let mut snapshot = agreed();
        snapshot.set_pending(true);
        let mut opts = Opts::new(true);
        opts.snapshot = snapshot;
        let out = go(&sim, opts, &[]);
        assert_eq!(sim.count("sync"), 0);
        assert!(!out.snapshots.last().expect("saved").pending());
    }

    // ---- changes on any monitor ----

    #[test]
    fn pin_on_a_secondary_monitor_becomes_the_source() {
        let sim = Fake::with_world(world());
        let mut steps = Steps::started(sim.clone(), Opts::new(true));
        assert_eq!(sim.count("sync"), 0);
        pin(&sim, 104, "applications:new.desktop");
        steps.send(Msg::ConfigChanged);

        let new = with(&BASE_L, "applications:new.desktop");
        assert_eq!(sim.count("sync"), 1);
        assert_eq!(sim.launchers(179), new);
        assert_eq!(sim.launchers(79), new);
        assert_eq!(sim.launchers(104), new);
        assert_eq!(sim.0.borrow().writes.len(), 2, "only the other two panels");
        assert_eq!(steps.canonical_launchers(), new);
        assert!(!steps.snapshot().pending());

        // write-ahead: the snapshot was saved as pending with the new config before the
        // write, and committed afterwards
        let saved = steps.rig.snapshots.borrow();
        assert_eq!(saved.len(), 2);
        assert!(saved[0].pending() && !saved[1].pending());
        assert_eq!(saved[0].entry(TASKS_K), saved[1].entry(TASKS_K));

        let events = steps.events();
        assert_eq!(sources(&events), [Some((104, 1))]);
        assert_eq!(notices(&events), [None]);
        let last = statuses(&events).pop().expect("status");
        assert!(last.0.is_all_in_sync());
        assert!(last.1.is_some());
    }

    #[test]
    fn one_sync_call_serves_all_types() {
        let sim = Fake::with_world(world());
        let mut steps = Steps::started(sim.clone(), Opts::new(true));
        pin(&sim, 104, "applications:new.desktop");
        sim.edit(yw(79), |c| {
            c.vals.insert(
                "extraItems".into(),
                entry(true, true, &["org.kde.plasma.a", "org.kde.plasma.b", "obs"]),
            );
        });
        steps.send(Msg::ConfigChanged);
        assert_eq!(sim.count("sync"), 1);
        assert!(sim.is_uniform(TASKS) && sim.is_uniform(TRAY));
        let sim = sim.0.borrow();
        let (_, input) = sim
            .inputs
            .iter()
            .find(|(mode, _)| *mode == Mode::Sync)
            .expect("one sync");
        let desired = input.desired.as_ref().expect("desired");
        assert_eq!(
            desired.keys().map(String::as_str).collect::<Vec<_>>(),
            [TASKS_K, TRAY_K]
        );
        let expect = input.expect.as_ref().expect("expect");
        assert!(expect.contains_key(&tw(104)) && expect.contains_key(&yw(79)));
        assert_eq!(input.targets.as_deref(), Some(&[79, 104, 179][..]));
    }

    #[test]
    fn reorder_on_a_secondary_monitor_propagates_in_that_order() {
        let sim = Fake::with_world(world());
        let mut steps = Steps::started(sim.clone(), Opts::new(true));
        let reordered = strs(&[BASE_L[2], BASE_L[0], BASE_L[1]]);
        sim.edit(tw(79), |c| set_launchers(c, &reordered));
        steps.send(Msg::ConfigChanged);
        assert_eq!(sim.count("sync"), 1);
        assert_eq!(sim.launchers(179), reordered);
        assert_eq!(sim.launchers(104), reordered);
        assert_eq!(steps.canonical_launchers(), reordered);
        assert_eq!(sources(&steps.events()), [Some((79, 2))]);
        // a single call, no waiting step in between
        let s = sim.0.borrow();
        let modes: Vec<Mode> = s.inputs.iter().map(|(m, _)| *m).collect();
        assert_eq!(
            modes,
            [Mode::Status, Mode::Status, Mode::Sync, Mode::Status]
        );
    }

    #[test]
    fn own_write_does_not_trigger_a_second_sync() {
        let sim = Fake::with_world(world());
        let mut steps = Steps::started(sim.clone(), Opts::new(true));
        pin(&sim, 104, "applications:new.desktop");
        steps.send(Msg::ConfigChanged);
        // the watcher reports our own write (twice)
        steps.send(Msg::ConfigChanged);
        steps.send(Msg::ConfigChanged);
        assert_eq!(sim.count("sync"), 1);
        assert!(
            statuses(&steps.events())
                .iter()
                .all(|(r, _)| r.is_all_in_sync())
        );
    }

    #[test]
    fn conflicting_changes_emit_a_notice() {
        let sim = Fake::with_world(world());
        let mut steps = Steps::started(sim.clone(), Opts::new(true));
        pin(&sim, 104, "applications:one.desktop");
        pin(&sim, 79, "applications:two.desktop");
        steps.send(Msg::ConfigChanged);
        assert_eq!(sim.count("sync"), 1);
        let events = steps.events();
        let notice = notices(&events)
            .into_iter()
            .flatten()
            .next()
            .expect("a notice");
        assert!(notice.contains("Konflikt"), "{notice}");
        assert!(notice.contains("Panel 79"), "{notice}");
        // lowest screen among the changed panels wins
        assert_eq!(sim.launchers(79), with(&BASE_L, "applications:one.desktop"));
        assert!(sim.is_uniform(TASKS));
    }

    #[test]
    fn changes_to_different_types_on_different_monitors_both_survive() {
        let sim = Fake::with_world(world());
        let mut steps = Steps::started(sim.clone(), Opts::new(true));
        pin(&sim, 104, "applications:new.desktop");
        sim.edit(yw(79), |c| {
            c.vals.insert(
                "extraItems".into(),
                entry(true, true, &["org.kde.plasma.a", "obs"]),
            );
        });
        steps.send(Msg::ConfigChanged);
        assert_eq!(
            sim.launchers(179),
            with(&BASE_L, "applications:new.desktop")
        );
        let extra = sim.config(yw(179)).canon();
        assert_eq!(extra.0["extraItems"], strs(&["obs", "org.kde.plasma.a"]),);
    }

    // ---- compare-and-swap ----

    #[test]
    fn stale_write_is_planned_again() {
        let sim = Fake::with_world(world());
        let mut steps = Steps::started(sim.clone(), Opts::new(true));
        pin(&sim, 104, "applications:one.desktop");
        // while we write, the user changes panel 79 too
        sim.0.borrow_mut().race = Some((
            Rc::new(|widgets: &mut Vec<FakeWidget>| {
                let w = widgets.iter_mut().find(|w| w.widget == tw(79)).expect("79");
                let mut l = launchers(&w.config);
                l.push("applications:two.desktop".into());
                set_launchers(&mut w.config, &l);
            }),
            false,
        ));
        steps.send(Msg::ConfigChanged);
        assert_eq!(sim.count("sync"), 2, "planned again after the stale result");
        assert!(sim.is_uniform(TASKS));
        assert_eq!(sim.launchers(79), with(&BASE_L, "applications:one.desktop"));
        assert!(!steps.snapshot().pending());
        assert!(errors(&steps.events()).is_empty());
        let events = steps.events();
        assert_eq!(
            statuses(&events).len(),
            2,
            "one status for the start, one for the whole check"
        );
    }

    #[test]
    fn stale_retries_are_limited_and_roll_the_snapshot_back() {
        let sim = Fake::with_world(world());
        let mut steps = Steps::started(sim.clone(), Opts::new(true));
        let before = steps.snapshot().clone();
        pin(&sim, 104, "applications:one.desktop");
        let n = Rc::new(Cell::new(0));
        sim.0.borrow_mut().race = Some((
            Rc::new(move |widgets: &mut Vec<FakeWidget>| {
                n.set(n.get() + 1);
                let w = widgets.iter_mut().find(|w| w.widget == tw(79)).expect("79");
                let mut l = launchers(&w.config);
                l.push(format!("applications:other{}.desktop", n.get()));
                set_launchers(&mut w.config, &l);
            }),
            true,
        ));
        steps.send(Msg::ConfigChanged);
        assert_eq!(sim.count("sync"), 3, "the first try and two retries");
        assert!(
            errors(&steps.events())
                .iter()
                .any(|e| e.contains("kept changing"))
        );
        assert_eq!(steps.snapshot(), &before, "nothing was committed");
        assert_eq!(statuses(&steps.events()).len(), 2);
    }

    // ---- switches ----

    #[test]
    fn auto_sync_off_plans_for_display_but_never_writes() {
        let sim = Fake::with_world(world());
        let mut steps = Steps::started(sim.clone(), Opts::new(false));
        pin(&sim, 104, "applications:new.desktop");
        steps.send(Msg::ConfigChanged);
        assert_eq!(sim.count("sync"), 0);
        assert!(
            steps.rig.snapshots.borrow().is_empty(),
            "snapshot untouched"
        );
        let events = steps.events();
        let statuses = statuses(&events);
        assert_eq!(
            statuses.len(),
            2,
            "initial status and one per config change"
        );
        assert!(statuses[1].0.needs_sync() && statuses[1].1.is_none());
        assert_eq!(
            sources(&events),
            [Some((104, 1))],
            "the planner's source is shown"
        );
        assert_ne!(sim.launchers(179), sim.launchers(104));
    }

    #[test]
    fn sync_now_syncs_even_with_auto_sync_off() {
        let sim = Fake::with_world(world());
        let mut steps = Steps::started(sim.clone(), Opts::new(false));
        pin(&sim, 79, "applications:new.desktop");
        steps.send(Msg::SyncNow);
        assert_eq!(sim.count("sync"), 1);
        assert!(sim.is_uniform(TASKS));
        assert!(
            statuses(&steps.events())
                .last()
                .is_some_and(|(_, t)| t.is_some())
        );
    }

    #[test]
    fn sync_now_with_nothing_to_do_writes_nothing() {
        let sim = Fake::with_world(world());
        let mut steps = Steps::started(sim.clone(), Opts::new(true));
        steps.send(Msg::SyncNow);
        assert_eq!(sim.count("sync"), 0);
    }

    #[test]
    fn set_auto_sync_persists_and_syncs_when_enabled() {
        let sim = Fake::with_world(world());
        pin(&sim, 104, "applications:new.desktop");
        let out = run(&sim, false, &[Msg::SetAutoSync(true)]);
        assert_eq!(out.saved, [true]);
        assert_eq!(out.auto_sync_events(), [false, true]);
        assert_eq!(
            sim.count("sync"),
            1,
            "the change made while off is picked up"
        );
        assert!(
            out.statuses()
                .last()
                .is_some_and(|(r, _)| r.is_all_in_sync())
        );
    }

    #[test]
    fn update_settings_are_saved_once_per_change() {
        let sim = Fake::with_world(world());
        let seen = Rc::new(RefCell::new(Vec::new()));
        let mut opts = Opts::new(false);
        let s = seen.clone();
        opts.save_state = Rc::new(move |st| {
            s.borrow_mut()
                .push((st.update_check, st.ignored_version.clone()));
            Ok(())
        });
        let tag = Some("v0.3.0".to_string());
        let out = go(
            &sim,
            opts,
            &[
                Msg::SetUpdateCheck(false),
                Msg::SetUpdateCheck(false),
                Msg::SetIgnoredVersion(tag.clone()),
                Msg::SetIgnoredVersion(tag.clone()),
                Msg::SetIgnoredVersion(None),
            ],
        );
        assert_eq!(
            *seen.borrow(),
            [(false, None), (false, tag), (false, None),]
        );
        assert!(out.errors().is_empty());
    }

    #[test]
    fn disabling_auto_sync_persists_and_stops_syncing() {
        let sim = Fake::with_world(world());
        pin(&sim, 104, "applications:new.desktop");
        let out = run(&sim, true, &[Msg::SetAutoSync(false), Msg::ConfigChanged]);
        assert_eq!(out.saved, [false]);
        assert_eq!(out.auto_sync_events(), [true, false]);
        assert_eq!(sim.count("sync"), 1, "only the start-up sync");
        // setting the same value again does not write the state file again
        let out = run(&sim, false, &[Msg::SetAutoSync(false)]);
        assert!(out.saved.is_empty());
    }

    #[test]
    fn notified_version_is_saved_once_per_change() {
        let sim = Fake::with_world(world());
        let seen = Rc::new(RefCell::new(Vec::new()));
        let mut opts = Opts::new(false);
        let s = seen.clone();
        opts.save_state = Rc::new(move |st| {
            s.borrow_mut().push(st.notified_version.clone());
            Ok(())
        });
        let tag = Some("v0.3.0".to_string());
        let out = go(
            &sim,
            opts,
            &[
                Msg::SetNotifiedVersion(tag.clone()),
                Msg::SetNotifiedVersion(tag.clone()),
            ],
        );
        assert_eq!(*seen.borrow(), [tag]);
        assert!(out.errors().is_empty());
    }

    #[test]
    fn last_check_is_saved_with_the_rest_of_the_state() {
        let sim = Fake::with_world(world());
        let seen = Rc::new(RefCell::new(Vec::new()));
        let mut opts = Opts::new(false);
        let s = seen.clone();
        opts.save_state = Rc::new(move |st| {
            s.borrow_mut().push((st.auto_sync, st.last_check));
            Ok(())
        });
        let out = go(
            &sim,
            opts,
            &[
                Msg::SetLastCheck(1_765_000_000),
                Msg::SetLastCheck(1_765_000_000),
                Msg::SetAutoSync(true),
            ],
        );
        // Saved once for the timestamp (the same value again is a no-op); the later save keeps it.
        assert_eq!(
            *seen.borrow(),
            [(false, 1_765_000_000), (true, 1_765_000_000)]
        );
        assert!(out.errors().is_empty());
    }

    #[test]
    fn state_save_failure_is_reported() {
        let sim = Fake::with_world(world());
        let mut opts = Opts::new(true);
        opts.save_state = Rc::new(|_| Err(io::Error::other("disk full")));
        let out = go(&sim, opts, &[Msg::SetAutoSync(false)]);
        assert!(out.errors().iter().any(|e| e.contains("disk full")));
        assert_eq!(out.auto_sync_events(), [true, false], "state still applies");
    }

    #[test]
    fn set_source_mode_persists_and_echoes() {
        let sim = Fake::with_world(world());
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
    fn primary_mode_makes_the_primary_win() {
        let sim = Fake::with_world(world());
        let mut opts = Opts::new(true);
        opts.mode = SourceMode::Primary;
        let mut steps = Steps::started(sim.clone(), opts);
        pin(&sim, 104, "applications:new.desktop");
        steps.send(Msg::ConfigChanged);
        assert_eq!(sim.count("sync"), 1);
        assert_eq!(
            sim.launchers(104),
            strs(&BASE_L),
            "104 is reset to the primary"
        );
        assert_eq!(sim.launchers(79), strs(&BASE_L));
        // a change on the primary spreads
        pin(&sim, 179, "applications:mine.desktop");
        steps.settle();
        steps.send(Msg::ConfigChanged);
        assert_eq!(
            sim.launchers(104),
            with(&BASE_L, "applications:mine.desktop")
        );
        assert!(sim.is_uniform(TASKS));
    }

    #[test]
    fn switching_to_primary_mode_syncs_to_the_primary() {
        let sim = Fake::with_world(world());
        let mut steps = Steps::started(sim.clone(), Opts::new(true));
        sim.0.borrow_mut().widgets.retain(|w| w.panel != 79);
        pin(&sim, 104, "applications:new.desktop");
        steps.send(Msg::SetSourceMode(SourceMode::Primary));
        assert_eq!(sim.launchers(104), strs(&BASE_L));
    }

    // ---- poll tick and fingerprint gate ----

    fn polling(sim: &Fake) -> Steps {
        let mut opts = Opts::new(true);
        opts.poll_ms = 750;
        Steps::started(sim.clone(), opts)
    }

    #[test]
    fn poll_with_unchanged_fingerprints_makes_no_status_call() {
        let sim = Fake::with_world(world());
        let mut steps = polling(&sim);
        let statuses_before = sim.count("status");
        assert_eq!(sim.count("fp"), 0);
        steps.tick();
        steps.tick();
        assert_eq!(sim.count("fp"), 2);
        assert_eq!(sim.count("status"), statuses_before);
        assert_eq!(sim.count("sync"), 0);
        assert_eq!(statuses(&steps.events()).len(), 1);
    }

    #[test]
    fn poll_with_a_changed_fingerprint_checks_and_syncs() {
        let sim = Fake::with_world(world());
        let mut steps = polling(&sim);
        let statuses_before = sim.count("status");
        pin(&sim, 79, "applications:new.desktop");
        steps.tick();
        assert_eq!(sim.count("fp"), 1);
        assert!(sim.count("status") > statuses_before);
        assert_eq!(sim.count("sync"), 1);
        assert!(sim.is_uniform(TASKS));
        assert_eq!(sources(&steps.events()), [Some((79, 2))]);
        // the next tick sees the state we left behind and stays quiet
        let statuses_after = sim.count("status");
        steps.tick();
        assert_eq!(sim.count("status"), statuses_after);
        assert_eq!(sim.count("sync"), 1);
    }

    #[test]
    fn a_new_or_vanished_widget_counts_as_a_change() {
        let sim = Fake::with_world(world());
        let mut steps = polling(&sim);
        let removed = sim.0.borrow_mut().widgets.pop().expect("a widget");
        steps.tick();
        assert_eq!(
            sim.count("status"),
            2,
            "the vanished widget triggers a check"
        );
        sim.0.borrow_mut().widgets.push(removed);
        steps.tick();
        assert_eq!(sim.count("status"), 3, "and so does its return");
    }

    #[test]
    fn config_events_go_through_the_fingerprint_gate() {
        let sim = Fake::with_world(world());
        let mut steps = polling(&sim);
        let statuses_before = sim.count("status");
        // plasmashell saved something unrelated: nothing we watch changed
        steps.send(Msg::ConfigChanged);
        assert_eq!(sim.count("fp"), 1);
        assert_eq!(sim.count("status"), statuses_before);
        // a real change passes the gate
        pin(&sim, 104, "applications:new.desktop");
        steps.send(Msg::ConfigChanged);
        assert_eq!(sim.count("sync"), 1);
        // the echo of our own write does not
        let statuses_after = sim.count("status");
        steps.send(Msg::ConfigChanged);
        steps.send(Msg::ConfigChanged);
        assert_eq!(sim.count("status"), statuses_after);
        assert_eq!(sim.count("sync"), 1);
    }

    #[test]
    fn the_gate_is_also_used_while_auto_sync_is_off() {
        let sim = Fake::with_world(world());
        let mut steps = Steps::started(sim.clone(), Opts::new(false));
        steps.send(Msg::ConfigChanged);
        assert_eq!(sim.count("status"), 1, "nothing changed, no status");
        pin(&sim, 104, "applications:new.desktop");
        steps.send(Msg::ConfigChanged);
        assert_eq!(sim.count("status"), 2);
        assert_eq!(sim.count("sync"), 0);
    }

    #[test]
    fn ticks_are_skipped_when_polling_makes_no_sense() {
        // poll_ms 0: off
        let sim = Fake::with_world(world());
        let mut steps = Steps::started(sim.clone(), Opts::new(true));
        assert_eq!(steps.rig.worker.next_tick(), None);
        steps.tick();
        // auto-sync off
        let sim2 = Fake::with_world(world());
        let mut opts = Opts::new(false);
        opts.poll_ms = 750;
        let mut steps2 = Steps::started(sim2.clone(), opts);
        assert_eq!(steps2.rig.worker.next_tick(), None);
        steps2.tick();
        // not connected yet
        let sim3 = Fake::with_world(world());
        let mut opts = Opts::new(true);
        opts.poll_ms = 750;
        let mut steps3 = Steps::new(sim3.clone(), opts);
        assert_eq!(steps3.rig.worker.next_tick(), None);
        steps3.tick();
        assert_eq!(sim.count("fp") + sim2.count("fp") + sim3.count("fp"), 0);
        assert_eq!(sim3.count("status"), 0);
        // connected, auto-sync on, polling on
        let sim4 = Fake::with_world(world());
        let steps4 = polling(&sim4);
        assert_eq!(
            steps4.rig.worker.next_tick(),
            Some(Duration::from_millis(750))
        );
    }

    #[test]
    fn no_tick_runs_while_the_worker_waits_for_plasma() {
        // the status fails twice at start; the worker sits in its backoff and must not poll
        let sim = Fake::with_world(world());
        sim.0.borrow_mut().fail_next = [PlasmaError::NotRunning, PlasmaError::NotRunning].into();
        let mut opts = Opts::new(true);
        opts.poll_ms = 750;
        opts.stop_after_statuses = Some(1);
        go(&sim, opts, &[]);
        assert_eq!(sim.count("fp"), 0);
        assert_eq!(sim.count("status"), 3);
    }

    #[test]
    fn the_duty_cap_stretches_the_interval() {
        let ms = Duration::from_millis;
        assert_eq!(effective_poll(0, ms(5)), None);
        assert_eq!(effective_poll(750, ms(5)), Some(ms(750)));
        assert_eq!(
            effective_poll(750, ms(15)),
            Some(ms(750)),
            "15 ms * 50 = 750 ms"
        );
        assert_eq!(effective_poll(750, ms(40)), Some(ms(2000)));
        assert_eq!(effective_poll(200, ms(4)), Some(ms(200)));
        assert_eq!(
            effective_poll(750, Duration::from_secs(5)),
            Some(MAX_STRETCH),
            "one very slow call does not stall polling for good"
        );
        assert_eq!(effective_poll(20_000, ms(1)), Some(ms(20_000)));

        let sim = Fake::with_world(world());
        let mut steps = polling(&sim);
        steps.rig.worker.last_fp = ms(100);
        assert_eq!(steps.rig.worker.next_tick(), Some(Duration::from_secs(5)));
    }

    #[test]
    fn the_fingerprint_duration_is_measured_per_call() {
        let sim = Fake::with_world(world());
        let mut steps = polling(&sim);
        steps.rig.worker.last_fp = Duration::from_secs(1);
        steps.tick();
        assert!(steps.rig.worker.last_fp < Duration::from_millis(500));
    }

    #[test]
    fn a_failing_check_is_not_retried_at_every_tick() {
        let sim = Fake::with_world(world());
        let mut steps = polling(&sim);
        pin(&sim, 104, "applications:new.desktop");
        let parse_err = Report::parse("x").expect_err("invalid json");
        sim.0.borrow_mut().fail_status = [parse_err].into();
        steps.tick();
        let after_failure = sim.count("status");
        assert_eq!(after_failure, 2, "the check failed");
        steps.tick();
        steps.tick();
        assert_eq!(
            sim.count("status"),
            after_failure,
            "waits for the next change"
        );
        assert_eq!(sim.count("sync"), 0);
        // a new change is looked at again
        pin(&sim, 104, "applications:other.desktop");
        steps.tick();
        assert_eq!(sim.count("sync"), 1);
    }

    // ---- several instances of one type ----

    const SM: &str = "org.kde.plasma.systemmonitor";
    const TITLES: [&str; 3] = ["CPU", "GPU", "RAM"];

    fn sm_k(n: u32) -> String {
        format!("{SM}#{n}")
    }

    fn sm_cfg(title: &str) -> Config {
        cfg(vec![(
            "Appearance|title",
            Entry {
                list: false,
                set: false,
                v: Value::Scalar(title.into()),
            },
        )])
    }

    /// Widget id of instance `n` of the systemmonitor on `panel`.
    fn smw(panel: u32, n: u32) -> u32 {
        4000 + panel * 10 + n
    }

    /// `world()` plus three systemmonitor widgets (CPU, GPU, RAM) on every panel.
    fn sm_world() -> Vec<FakeWidget> {
        let mut widgets = world();
        for &(panel, screen) in &PANELS {
            for (n, title) in (0u32..).zip(TITLES) {
                widgets.push(FakeWidget {
                    panel,
                    screen,
                    ty: SM,
                    instance: n,
                    widget: smw(panel, n),
                    config: sm_cfg(title),
                });
            }
        }
        widgets
    }

    /// `agreed()` plus the three systemmonitor instances.
    fn sm_agreed() -> Snapshot {
        let mut snap = agreed();
        for (n, title) in (0u32..).zip(TITLES) {
            let mut members: Vec<u32> = PANELS.iter().map(|(p, _)| smw(*p, n)).collect();
            members.sort_unstable();
            let value = serde_json::to_value(sm_cfg(title)).expect("serialises");
            snap.set_entry(&sm_k(n), value, members);
        }
        snap
    }

    fn retitle(sim: &Fake, panel: u32, n: u32, title: &str) {
        sim.edit(smw(panel, n), |c| *c = sm_cfg(title));
    }

    fn title_of(sim: &Fake, panel: u32, n: u32) -> Config {
        sim.config(smw(panel, n))
    }

    fn sm_opts() -> Opts {
        let mut opts = Opts::new(true);
        opts.snapshot = sm_agreed();
        opts
    }

    #[test]
    fn a_change_on_instance_1_reaches_only_instance_1_elsewhere() {
        let sim = Fake::with_world(sm_world());
        let mut steps = Steps::started(sim.clone(), sm_opts());
        assert_eq!(
            sim.count("sync"),
            0,
            "three different master instances are no change"
        );
        retitle(&sim, 104, 1, "GPU 2");
        steps.send(Msg::ConfigChanged);
        assert_eq!(sim.count("sync"), 1);
        for panel in [179, 79] {
            assert_eq!(title_of(&sim, panel, 1), sm_cfg("GPU 2"));
            assert_eq!(title_of(&sim, panel, 0), sm_cfg("CPU"));
            assert_eq!(title_of(&sim, panel, 2), sm_cfg("RAM"));
        }
        let sim = sim.0.borrow();
        let (_, input) = sim
            .inputs
            .iter()
            .find(|(mode, _)| *mode == Mode::Sync)
            .expect("one sync");
        let keys: Vec<&str> = input
            .desired
            .iter()
            .flat_map(|d| d.keys())
            .map(String::as_str)
            .collect();
        assert_eq!(keys, [sm_k(1)]);
        assert_eq!(sim.writes, [smw(179, 1), smw(79, 1)]);
        // the snapshot knows the new instance title, the others are untouched
        let (_, last) = (steps.snapshot().clone(), steps.snapshot());
        let canonical = |n: u32| last.entry(&sm_k(n)).expect("stored").canonical.clone();
        assert_eq!(
            canonical(1),
            serde_json::to_value(sm_cfg("GPU 2")).expect("serialises")
        );
        assert_eq!(
            canonical(0),
            serde_json::to_value(sm_cfg("CPU")).expect("serialises")
        );
    }

    #[test]
    fn first_start_adopts_three_different_instances_without_writing() {
        let sim = Fake::with_world(sm_world());
        let mut opts = Opts::new(true);
        opts.snapshot = Snapshot::default();
        let out = go(&sim, opts, &[]);
        assert_eq!(sim.count("sync"), 0);
        let last = out.snapshots.last().expect("snapshot saved");
        for n in 0..3 {
            assert_eq!(last.entry(&sm_k(n)).map(|e| e.members.len()), Some(3));
        }
        assert!(out.statuses()[0].0.is_all_in_sync());
    }

    #[test]
    fn a_v1_snapshot_is_adopted_without_any_write() {
        // a v1 file: the same content as `agreed()`, keyed by the bare type
        let dir =
            std::env::temp_dir().join(format!("kdetaskbarsync-app-v1-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp dir");
        let path = dir.join("snapshot.json");
        let mut v1 = serde_json::to_value(agreed()).expect("serialises");
        let keys = v1["keys"].take();
        let types: serde_json::Map<String, serde_json::Value> = keys
            .as_object()
            .expect("object")
            .iter()
            .map(|(k, v)| (k.trim_end_matches("#0").to_string(), v.clone()))
            .collect();
        v1 = serde_json::json!({"version": 1, "pending": false, "types": types});
        std::fs::write(&path, v1.to_string()).expect("write");
        let (snapshot, status) = Snapshot::load_from(&path);
        assert_eq!(status, LoadStatus::Migrated);
        let sim = Fake::with_world(world());
        let mut opts = Opts::new(true);
        opts.snapshot = snapshot;
        let out = go(&sim, opts, &[]);
        assert_eq!(
            sim.count("sync"),
            0,
            "an old snapshot is no reason to write"
        );
        assert!(out.snapshots.is_empty(), "and none to save the snapshot");
        assert!(out.statuses()[0].0.is_all_in_sync());
        assert_eq!(
            std::fs::read_to_string(&path).expect("read"),
            v1.to_string(),
            "the old file is untouched"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn alternating_sources_stop_only_that_instance() {
        let sim = Fake::with_world(sm_world());
        let mut steps = Steps::started(sim.clone(), sm_opts());
        for i in 0..4 {
            let panel = if i % 2 == 0 { 104 } else { 179 };
            steps.settle();
            retitle(&sim, panel, 1, &format!("flip {i}"));
            steps.send(Msg::ConfigChanged);
        }
        let halted: Vec<&String> = steps.rig.worker.halted.iter().collect();
        assert_eq!(halted, [&sm_k(1)]);
        let events = steps.events();
        let errs = errors(&events);
        assert_eq!(errs.len(), 1);
        assert!(
            errs[0].starts_with(FLIP_FLOP_PREFIX) && errs[0].contains("Systemmonitor 2"),
            "{}",
            errs[0]
        );
        // the other instances and types keep syncing
        let syncs = sim.count("sync");
        steps.settle();
        retitle(&sim, 79, 0, "CPU 2");
        steps.send(Msg::ConfigChanged);
        assert_eq!(sim.count("sync"), syncs + 1);
        assert_eq!(title_of(&sim, 179, 0), sm_cfg("CPU 2"));
        assert_eq!(title_of(&sim, 104, 0), sm_cfg("CPU 2"));
        assert!(steps.rig.worker.sources.contains_key(&sm_k(1)));
        assert!(!steps.rig.worker.halted.contains(&sm_k(0)));
    }

    #[test]
    fn moving_a_widget_changes_the_poll_gate() {
        // same widgets, same configs, but two instances swapped places on one panel
        let sim = Fake::with_world(sm_world());
        let mut opts = sm_opts();
        opts.poll_ms = 750;
        let mut steps = Steps::started(sim.clone(), opts);
        steps.tick();
        let before = sim.count("status");
        for w in sim
            .0
            .borrow_mut()
            .widgets
            .iter_mut()
            .filter(|w| w.panel == 104 && w.ty == SM)
        {
            w.instance = [1, 0, 2][w.instance as usize];
        }
        steps.tick();
        assert!(
            sim.count("status") > before,
            "the changed ordinals trigger a check"
        );
    }

    // ---- creating missing widgets ----

    /// A top bar: on screen 3, a tray but no task manager.
    const TOP_BAR: u32 = 90;

    /// The systemmonitors exist on the primary panel only; 104 and 79 have a task manager,
    /// the top bar has none.
    fn add_world() -> Vec<FakeWidget> {
        let mut widgets = world();
        widgets.retain(|w| w.panel == PRIMARY || w.ty == TASKS || w.ty == TRAY);
        widgets.extend(
            sm_world()
                .into_iter()
                .filter(|w| w.panel == PRIMARY && w.ty == SM),
        );
        widgets.push(FakeWidget {
            panel: TOP_BAR,
            screen: 3,
            ty: TRAY,
            instance: 0,
            widget: yw(TOP_BAR),
            config: tray(&BASE_T),
        });
        widgets
    }

    /// `sm_agreed()` with the monitors known on the primary panel only.
    fn add_agreed() -> Snapshot {
        let mut snap = agreed();
        for (n, title) in (0u32..).zip(TITLES) {
            let value = serde_json::to_value(sm_cfg(title)).expect("serialises");
            snap.set_entry(&sm_k(n), value, vec![smw(PRIMARY, n)]);
        }
        snap
    }

    fn add_opts() -> Opts {
        let mut opts = Opts::new(true);
        opts.snapshot = add_agreed();
        opts
    }

    fn created_of(sim: &Fake) -> Vec<(u32, String)> {
        let sim = sim.0.borrow();
        sim.created
            .iter()
            .map(|(p, k, _)| (*p, k.clone()))
            .collect()
    }

    fn six() -> Vec<(u32, String)> {
        [104, 79]
            .into_iter()
            .flat_map(|p| (0..3).map(move |n| (p, sm_k(n))))
            .collect()
    }

    /// The sync calls that carried an `ADD` list.
    fn add_calls(sim: &Fake) -> usize {
        let sim = sim.0.borrow();
        sim.inputs
            .iter()
            .filter(|(mode, input)| *mode == Mode::Sync && input.add.is_some())
            .count()
    }

    #[test]
    fn missing_instances_are_created_on_task_manager_panels_and_recorded() {
        let sim = Fake::with_world(add_world());
        let mut steps = Steps::started(sim.clone(), add_opts());
        assert_eq!(sim.count("sync"), 1);
        assert_eq!(
            created_of(&sim),
            six(),
            "ascending per panel, never the top bar"
        );
        {
            let sim = sim.0.borrow();
            let (_, input) = sim
                .inputs
                .iter()
                .find(|(mode, i)| *mode == Mode::Sync && i.add.is_some())
                .expect("the sync");
            let add = input.add.as_ref().expect("add list");
            assert_eq!(add.len(), 6);
            assert!(add.iter().all(|a| a.from == PRIMARY && a.widget_type == SM));
            assert_eq!(input.targets, Some(vec![79, 104]));
            let keys: Vec<&String> = input.desired.iter().flat_map(|d| d.keys()).collect();
            assert_eq!(keys, [&sm_k(0), &sm_k(1), &sm_k(2)]);
            assert!(sim.writes.is_empty(), "no existing widget is written");
        }
        // the new widgets carry the desired config and are in the status
        for (_, key, id) in sim.0.borrow().created.iter() {
            let n = crate::plasma::split_logical_key(key).1;
            assert_eq!(sim.config(*id), sm_cfg(TITLES[n as usize]));
        }
        // recorded per key: created and members, 104 first
        let snap = steps.snapshot().clone();
        for n in 0..3u32 {
            let e = snap.entry(&sm_k(n)).expect("stored");
            assert_eq!(e.created, [9000 + n, 9003 + n]);
            let mut members = vec![smw(PRIMARY, n), 9000 + n, 9003 + n];
            members.sort_unstable();
            assert_eq!(e.members, members);
        }
        assert!(!snap.pending());
        let events = steps.events();
        let last = statuses(&events).last().expect("status").0.clone();
        assert!(last.is_all_in_sync());
        assert!(errors(&events).is_empty(), "{:?}", errors(&events));
        // the follow-up cycle is a no-op: no write, no add, same snapshot
        steps.settle();
        steps.send(Msg::SyncNow);
        steps.send(Msg::ConfigChanged);
        assert_eq!(sim.count("sync"), 1);
        assert_eq!(steps.snapshot(), &snap);
    }

    #[test]
    fn a_new_key_is_adopted_first_and_created_on_the_next_look() {
        // the snapshot knows the task bar and tray only: the monitors are adopted, and the same
        // check goes on to create them elsewhere
        let sim = Fake::with_world(add_world());
        let mut opts = Opts::new(true);
        opts.snapshot = agreed();
        let steps = Steps::started(sim.clone(), opts);
        assert_eq!(created_of(&sim), six());
        assert_eq!(
            steps.snapshot().entry(&sm_k(2)).map(|e| e.created.len()),
            Some(2)
        );
    }

    #[test]
    fn nothing_is_created_without_auto_sync() {
        let sim = Fake::with_world(add_world());
        let mut opts = add_opts();
        opts.auto_sync = false;
        let _steps = Steps::started(sim.clone(), opts);
        assert_eq!(sim.count("sync"), 0);
        assert!(created_of(&sim).is_empty());
    }

    #[test]
    fn a_halted_key_gets_no_widgets_and_cuts_off_the_later_instances() {
        let sim = Fake::with_world(add_world());
        let mut steps = Steps::new(sim.clone(), add_opts());
        steps.rig.worker.halted.insert(sm_k(1));
        steps.send(Msg::ConfigChanged);
        assert_eq!(
            created_of(&sim),
            vec![(104, sm_k(0)), (79, sm_k(0))],
            "#2 would get the wrong ordinal without #1"
        );
        // the planner is never asked to write the halted key
        let snap = steps.snapshot();
        assert!(snap.entry(&sm_k(1)).is_some_and(|e| e.created.is_empty()));
    }

    #[test]
    fn a_failed_add_is_reported_and_not_retried_until_the_config_changes() {
        let sim = Fake::with_world(add_world());
        sim.0.borrow_mut().add_fails = true;
        let mut steps = Steps::started(sim.clone(), add_opts());
        assert_eq!(add_calls(&sim), 1);
        assert!(created_of(&sim).is_empty());
        let events = steps.events();
        assert!(
            errors(&events)
                .iter()
                .any(|e| e
                    .starts_with("Widget anlegen fehlgeschlagen: Systemmonitor 1 auf Panel 104")),
            "{:?}",
            errors(&events)
        );
        assert!(
            steps
                .snapshot()
                .entry(&sm_k(0))
                .is_some_and(|e| e.created.is_empty())
        );
        // later cycles (a user change elsewhere) do not try again
        for i in 0..3 {
            steps.settle();
            pin(&sim, 104, &format!("applications:p{i}.desktop"));
            steps.send(Msg::ConfigChanged);
        }
        assert_eq!(add_calls(&sim), 1, "once per run");
        // a changed desired config for a key allows its next attempt, the others stay tried
        sim.0.borrow_mut().add_fails = false;
        steps.settle();
        retitle(&sim, PRIMARY, 0, "CPU 2");
        steps.send(Msg::ConfigChanged);
        assert_eq!(add_calls(&sim), 2);
        assert_eq!(created_of(&sim), vec![(104, sm_k(0)), (79, sm_k(0))]);
        for (_, _, id) in sim.0.borrow().created.iter() {
            assert_eq!(sim.config(*id), sm_cfg("CPU 2"));
        }
        // "sync now" tries everything again
        steps.send(Msg::SyncNow);
        assert_eq!(add_calls(&sim), 3);
        assert_eq!(created_of(&sim).len(), 6);
    }

    #[test]
    fn an_add_that_never_shows_up_is_recorded_reported_and_not_looped() {
        let sim = Fake::with_world(add_world());
        sim.0.borrow_mut().add_ghosts = true;
        let mut steps = Steps::started(sim.clone(), add_opts());
        assert_eq!(add_calls(&sim), 1);
        let events = steps.events();
        assert!(
            errors(&events)
                .iter()
                .any(|e| e.contains("erscheint aber nicht im Status")),
            "{:?}",
            errors(&events)
        );
        // the ids the script reported are recorded anyway (nothing is orphaned silently)
        assert_eq!(
            steps.snapshot().entry(&sm_k(0)).map(|e| e.created.clone()),
            Some(vec![9000, 9001]),
            "104 and 79 each got a (ghost) instance 0; the later ordinals were refused"
        );
        steps.settle();
        pin(&sim, 79, "applications:x.desktop");
        steps.send(Msg::ConfigChanged);
        steps.send(Msg::ConfigChanged);
        assert_eq!(add_calls(&sim), 1);
    }

    // ---- removing the copies of a widget deleted on the primary panel ----

    /// All copies on 104 and 79 (`copies`: instances 0..3 of both) were made by the sync.
    fn rm_agreed(created: &[u32]) -> Snapshot {
        let mut snap = sm_agreed();
        for n in 0..3 {
            let made: Vec<u32> = [104, 79]
                .iter()
                .map(|p| smw(*p, n))
                .filter(|id| created.contains(id))
                .collect();
            assert!(snap.record_created(&sm_k(n), &made));
        }
        snap
    }

    fn all_copies() -> Vec<u32> {
        [104, 79]
            .iter()
            .flat_map(|p| (0..3).map(move |n| smw(*p, n)))
            .collect()
    }

    fn rm_opts(created: &[u32]) -> Opts {
        let mut opts = Opts::new(true);
        opts.snapshot = rm_agreed(created);
        opts
    }

    /// The monitors of a panel as (instance, config title), in layout order.
    fn monitors(sim: &Fake, panel: u32) -> Vec<(u32, Config)> {
        let sim = sim.0.borrow();
        let mut found: Vec<(u32, Config)> = sim
            .widgets
            .iter()
            .filter(|w| w.panel == panel && w.ty == SM)
            .map(|w| (w.instance, w.config.clone()))
            .collect();
        found.sort_by_key(|(n, _)| *n);
        found
    }

    fn removed_ids(sim: &Fake) -> Vec<u32> {
        let mut ids = sim.0.borrow().removed.clone();
        ids.sort_unstable();
        ids
    }

    fn sorted(ids: &[u32]) -> Vec<u32> {
        let mut v = ids.to_vec();
        v.sort_unstable();
        v
    }

    /// The sync calls that carried a `REMOVE` list.
    fn remove_calls(sim: &Fake) -> usize {
        let sim = sim.0.borrow();
        sim.inputs
            .iter()
            .filter(|(mode, input)| *mode == Mode::Sync && input.remove.is_some())
            .count()
    }

    /// The user deletes the GPU on the primary panel: the RAM becomes its instance 1.
    fn delete_gpu(sim: &Fake) {
        sim.delete(smw(PRIMARY, 1));
    }

    fn two_monitors_like_the_primary(sim: &Fake) {
        for panel in [104, 79] {
            assert_eq!(
                monitors(sim, panel),
                vec![(0, sm_cfg("CPU")), (1, sm_cfg("RAM"))],
                "panel {panel}"
            );
        }
    }

    #[test]
    fn deleting_a_widget_on_the_primary_removes_the_created_copies() {
        let sim = Fake::with_world(sm_world());
        let mut steps = Steps::started(sim.clone(), rm_opts(&all_copies()));
        assert_eq!(sim.count("sync"), 0, "all in sync");
        delete_gpu(&sim);
        steps.send(Msg::ConfigChanged);

        // one sync call: the third instance goes on both copies, the moved-up one follows the primary
        assert_eq!(sim.count("sync"), 1);
        assert_eq!(removed_ids(&sim), sorted(&[smw(104, 2), smw(79, 2)]));
        two_monitors_like_the_primary(&sim);
        assert_eq!(
            monitors(&sim, PRIMARY),
            vec![(0, sm_cfg("CPU")), (1, sm_cfg("RAM"))],
            "the primary is never touched"
        );
        assert_eq!(sim.config(smw(PRIMARY, 2)), sm_cfg("RAM"));
        {
            let sim = sim.0.borrow();
            let (_, input) = sim
                .inputs
                .iter()
                .find(|(mode, i)| *mode == Mode::Sync && i.remove.is_some())
                .expect("the sync with the removal");
            let reqs = input.remove.as_ref().expect("remove list");
            assert_eq!(
                reqs.iter()
                    .map(|r| (r.panel, r.widget, r.key.as_str()))
                    .collect::<Vec<_>>(),
                vec![
                    (79, smw(79, 2), sm_k(2).as_str()),
                    (104, smw(104, 2), sm_k(2).as_str())
                ]
            );
            assert_eq!(input.targets, Some(vec![79, 104]));
            assert!(input.add.is_none());
            assert_eq!(
                sim.writes,
                [smw(104, 1), smw(79, 1)],
                "only the moved-up copies are written"
            );
        }
        // the snapshot: the key #2 is gone, nothing else changed but the moved-up instance
        let snap = steps.snapshot().clone();
        assert!(snap.entry(&sm_k(2)).is_none(), "no member left: dropped");
        assert!(!snap.pending());
        let one = snap.entry(&sm_k(1)).expect("kept");
        assert_eq!(
            one.members,
            sorted(&[smw(104, 1), smw(79, 1), smw(PRIMARY, 2)])
        );
        assert_eq!(one.created, sorted(&[smw(104, 1), smw(79, 1)]));
        assert_eq!(
            serde_json::from_value::<Config>(one.canonical.clone()).expect("config"),
            sm_cfg("RAM")
        );
        let zero = snap.entry(&sm_k(0)).expect("kept");
        assert_eq!(zero.members.len(), 3);
        assert_eq!(zero.created, sorted(&[smw(104, 0), smw(79, 0)]));
        let events = steps.events();
        assert!(errors(&events).is_empty(), "{:?}", errors(&events));
        assert!(statuses(&events).last().expect("status").0.is_all_in_sync());

        // the follow-up cycles are no-ops: nothing is written, removed or added, the snapshot stays
        steps.settle();
        steps.send(Msg::ConfigChanged);
        steps.send(Msg::SyncNow);
        steps.tick();
        assert_eq!(sim.count("sync"), 1);
        assert_eq!(removed_ids(&sim).len(), 2);
        assert!(created_of(&sim).is_empty());
        assert_eq!(steps.snapshot(), &snap);
        assert!(errors(&steps.events()).is_empty());
    }

    #[test]
    fn deleting_the_last_widget_on_the_primary_leaves_the_others_alone() {
        let sim = Fake::with_world(sm_world());
        let mut steps = Steps::started(sim.clone(), rm_opts(&all_copies()));
        sim.delete(smw(PRIMARY, 2));
        steps.send(Msg::ConfigChanged);
        assert_eq!(removed_ids(&sim), sorted(&[smw(104, 2), smw(79, 2)]));
        assert!(
            sim.0.borrow().writes.is_empty(),
            "no instance moved: nothing to write"
        );
        for panel in [104, 79] {
            assert_eq!(
                monitors(&sim, panel),
                vec![(0, sm_cfg("CPU")), (1, sm_cfg("GPU"))]
            );
        }
    }

    #[test]
    fn a_widget_the_sync_did_not_create_is_never_removed_but_reported() {
        // the third monitor of 79 is the user's own
        let created: Vec<u32> = all_copies()
            .into_iter()
            .filter(|id| *id != smw(79, 2))
            .collect();
        let sim = Fake::with_world(sm_world());
        let mut steps = Steps::started(sim.clone(), rm_opts(&created));
        delete_gpu(&sim);
        steps.send(Msg::ConfigChanged);
        assert_eq!(removed_ids(&sim), vec![smw(104, 2)]);
        assert_eq!(monitors(&sim, 79).len(), 3, "the own widget stays");
        assert!(
            sim.0
                .borrow()
                .widgets
                .iter()
                .any(|w| w.widget == smw(79, 2))
        );
        let events = steps.events();
        let expected = format!(
            "Widget nicht entfernt: Systemmonitor 3 auf Panel 79 (Widget {}) wurde nicht vom Sync angelegt",
            smw(79, 2)
        );
        assert!(
            errors(&events).contains(&expected.as_str()),
            "{:?}",
            errors(&events)
        );
        // it stays a member of its key, the removed copy is forgotten
        let snap = steps.snapshot().clone();
        assert_eq!(
            snap.entry(&sm_k(2)).map(|e| e.members.clone()),
            Some(vec![smw(79, 2)])
        );
        assert_eq!(
            snap.entry(&sm_k(2)).map(|e| e.created.clone()),
            Some(vec![])
        );
        // later cycles leave it alone, also when nothing at all was created
        steps.settle();
        steps.send(Msg::ConfigChanged);
        assert_eq!(removed_ids(&sim), vec![smw(104, 2)]);
        let sim = Fake::with_world(sm_world());
        let mut steps = Steps::started(sim.clone(), rm_opts(&[]));
        delete_gpu(&sim);
        steps.send(Msg::ConfigChanged);
        assert!(sim.0.borrow().removed.is_empty());
        assert_eq!(monitors(&sim, 104).len(), 3);
        assert_eq!(errors(&steps.events()).len(), 2, "one hint per copy");
        // the instance that moved up still follows the primary
        assert_eq!(sim.config(smw(104, 1)), sm_cfg("RAM"));
        steps.settle();
        steps.send(Msg::ConfigChanged);
        steps.send(Msg::SyncNow);
        assert!(sim.0.borrow().removed.is_empty());
    }

    #[test]
    fn a_deletion_on_a_secondary_panel_removes_nothing_elsewhere() {
        let sim = Fake::with_world(sm_world());
        let mut steps = Steps::started(sim.clone(), rm_opts(&all_copies()));
        sim.delete(smw(104, 2));
        steps.send(Msg::ConfigChanged);
        assert!(sim.0.borrow().removed.is_empty());
        assert_eq!(remove_calls(&sim), 0);
        for panel in [PRIMARY, 79] {
            assert_eq!(monitors(&sim, panel).len(), 3, "panel {panel}");
        }
        // the existing behaviour: the copy is created again
        assert_eq!(created_of(&sim), vec![(104, sm_k(2))]);
    }

    #[test]
    fn nothing_is_removed_while_the_primary_looks_empty_or_broken() {
        // no monitor at all on the primary: the same as a panel that has not loaded yet
        let sim = Fake::with_world(sm_world());
        let mut steps = Steps::started(sim.clone(), rm_opts(&all_copies()));
        for n in 0..3 {
            sim.delete(smw(PRIMARY, 2 - n));
        }
        steps.send(Msg::ConfigChanged);
        steps.send(Msg::SyncNow);
        assert_eq!(remove_calls(&sim), 0);
        assert!(sim.0.borrow().removed.is_empty());
        assert_eq!(monitors(&sim, 104).len(), 3);

        // the task manager of the primary is gone together with a monitor
        let sim = Fake::with_world(sm_world());
        let mut steps = Steps::started(sim.clone(), rm_opts(&all_copies()));
        delete_gpu(&sim);
        sim.0
            .borrow_mut()
            .widgets
            .retain(|w| !(w.panel == PRIMARY && w.ty == TASKS));
        steps.send(Msg::ConfigChanged);
        assert_eq!(remove_calls(&sim), 0);
        assert_eq!(monitors(&sim, 79).len(), 3);
    }

    #[test]
    fn nothing_is_removed_without_auto_sync_or_without_having_seen_the_widget() {
        let sim = Fake::with_world(sm_world());
        let mut opts = rm_opts(&all_copies());
        opts.auto_sync = false;
        let mut steps = Steps::started(sim.clone(), opts);
        delete_gpu(&sim);
        steps.send(Msg::ConfigChanged);
        assert_eq!(sim.count("sync"), 0);
        // the primary was never looked at with the sync on: the deletion is not known
        steps.send(Msg::SetAutoSync(true));
        assert_eq!(remove_calls(&sim), 0);
        assert!(sim.0.borrow().removed.is_empty());
        // a deletion made while the app was not running is not followed either
        let sim = Fake::with_world(sm_world());
        delete_gpu(&sim);
        let _steps = Steps::started(sim.clone(), rm_opts(&all_copies()));
        assert!(sim.0.borrow().removed.is_empty());
    }

    #[test]
    fn a_halted_type_is_not_followed_until_sync_now() {
        let sim = Fake::with_world(sm_world());
        let mut steps = Steps::started(sim.clone(), rm_opts(&all_copies()));
        steps.rig.worker.halted.insert(sm_k(0));
        delete_gpu(&sim);
        steps.send(Msg::ConfigChanged);
        assert_eq!(remove_calls(&sim), 0);
        steps.send(Msg::SyncNow);
        assert_eq!(removed_ids(&sim), sorted(&[smw(104, 2), smw(79, 2)]));
        two_monitors_like_the_primary(&sim);
    }

    #[test]
    fn a_failed_removal_is_reported_and_not_retried_until_sync_now() {
        let sim = Fake::with_world(sm_world());
        sim.0.borrow_mut().remove_fails = true;
        let mut steps = Steps::started(sim.clone(), rm_opts(&all_copies()));
        delete_gpu(&sim);
        steps.send(Msg::ConfigChanged);
        assert_eq!(remove_calls(&sim), 1);
        let events = steps.events();
        let want = format!(
            "Widget entfernen fehlgeschlagen: Systemmonitor 3 auf Panel 79 (Widget {}): remove failed: boom",
            smw(79, 2)
        );
        assert!(
            errors(&events).contains(&want.as_str()),
            "{:?}",
            errors(&events)
        );
        assert_eq!(monitors(&sim, 104).len(), 3, "nothing was removed");
        // the widgets stay known as created, so that they can be removed later
        assert_eq!(
            steps.snapshot().entry(&sm_k(2)).map(|e| e.created.clone()),
            Some(sorted(&[smw(104, 2), smw(79, 2)]))
        );
        // later cycles do not try again, whatever changes elsewhere
        for i in 0..3 {
            steps.settle();
            pin(&sim, 104, &format!("applications:p{i}.desktop"));
            steps.send(Msg::ConfigChanged);
            steps.tick();
        }
        assert_eq!(remove_calls(&sim), 1, "once per id and run");
        // "sync now" tries again, and now it works
        sim.0.borrow_mut().remove_fails = false;
        steps.settle();
        steps.send(Msg::SyncNow);
        assert_eq!(remove_calls(&sim), 2);
        assert_eq!(removed_ids(&sim), sorted(&[smw(104, 2), smw(79, 2)]));
        two_monitors_like_the_primary(&sim);
        assert!(steps.snapshot().entry(&sm_k(2)).is_none());
        // and that was the last time
        steps.send(Msg::SyncNow);
        assert_eq!(remove_calls(&sim), 2);
    }

    #[test]
    fn a_removal_without_effect_is_reported_and_keeps_the_widget_known() {
        let sim = Fake::with_world(sm_world());
        sim.0.borrow_mut().remove_ghosts = true;
        let mut steps = Steps::started(sim.clone(), rm_opts(&all_copies()));
        delete_gpu(&sim);
        steps.send(Msg::ConfigChanged);
        assert_eq!(remove_calls(&sim), 1);
        let events = steps.events();
        assert!(
            errors(&events).iter().any(|e| e
                .starts_with("Widget entfernen fehlgeschlagen: Systemmonitor 3 auf Panel")
                && e.ends_with("das Widget ist nach dem Entfernen noch vorhanden")),
            "{:?}",
            errors(&events)
        );
        assert_eq!(
            steps.snapshot().entry(&sm_k(2)).map(|e| e.created.len()),
            Some(2)
        );
        steps.settle();
        steps.send(Msg::ConfigChanged);
        steps.tick();
        assert_eq!(remove_calls(&sim), 1, "no loop");
    }

    #[test]
    fn a_widget_that_plasma_still_lists_for_a_moment_is_waited_for() {
        let sim = Fake::with_world(sm_world());
        sim.0.borrow_mut().remove_lag = 2;
        let mut steps = Steps::started(sim.clone(), rm_opts(&all_copies()));
        delete_gpu(&sim);
        let before = sim.count("status");
        steps.send(Msg::ConfigChanged);
        assert_eq!(remove_calls(&sim), 1);
        assert!(
            sim.count("status") >= before + 4,
            "read again until the widgets vanished"
        );
        assert!(
            errors(&steps.events()).is_empty(),
            "{:?}",
            errors(&steps.events())
        );
        two_monitors_like_the_primary(&sim);
        assert!(steps.snapshot().entry(&sm_k(2)).is_none());
    }

    #[test]
    fn a_removed_own_key_is_not_created_again_from_a_remaining_widget() {
        // 79 keeps its own third monitor; 104's copy is removed and is not re-created from it
        let created: Vec<u32> = all_copies()
            .into_iter()
            .filter(|id| *id != smw(79, 2))
            .collect();
        let sim = Fake::with_world(sm_world());
        let mut steps = Steps::started(sim.clone(), rm_opts(&created));
        delete_gpu(&sim);
        steps.send(Msg::ConfigChanged);
        // any later check sees the key #2 missing on 104 (79 still has it)
        steps.settle();
        pin(&sim, 104, "applications:later.desktop");
        steps.send(Msg::ConfigChanged);
        assert_eq!(
            sim.count("sync"),
            2,
            "the pin was synced, that check did run"
        );
        assert!(created_of(&sim).is_empty());
        assert_eq!(monitors(&sim, 104).len(), 2);
    }

    // ---- flip-flop guard ----

    /// Alternates the pin between 104 (even `i`) and 179 (odd `i`) for `i` in `range`, each
    /// time after the settle window.
    fn alternate(sim: &Fake, steps: &mut Steps, range: std::ops::Range<usize>) {
        for i in range {
            let panel = if i % 2 == 0 { 104 } else { 179 };
            steps.settle();
            pin(sim, panel, &format!("applications:f{i}.desktop"));
            steps.send(Msg::ConfigChanged);
        }
    }

    #[test]
    fn alternating_sources_stop_the_auto_sync_of_that_type() {
        let sim = Fake::with_world(world());
        let mut steps = Steps::started(sim.clone(), Opts::new(true));
        alternate(&sim, &mut steps, 0..3);
        assert_eq!(sim.count("sync"), 3, "three alternations are fine");
        assert!(errors(&steps.events()).is_empty());
        alternate(&sim, &mut steps, 3..4);
        // the fourth change of the source is refused
        assert_eq!(sim.count("sync"), 3, "the fourth is not applied");
        let events = steps.events();
        let errs = errors(&events);
        assert_eq!(errs.len(), 1);
        assert!(errs[0].starts_with(FLIP_FLOP_PREFIX), "{}", errs[0]);
        assert!(
            errs[0].contains("Taskleiste") && errs[0].contains("104") && errs[0].contains("179")
        );
        assert_ne!(sim.launchers(179), sim.launchers(104));
        assert!(steps.rig.worker.halted.contains(TASKS_K));
    }

    #[test]
    fn a_stopped_type_stays_stopped_until_sync_now() {
        let sim = Fake::with_world(world());
        let mut steps = Steps::started(sim.clone(), Opts::new(true));
        alternate(&sim, &mut steps, 0..4);
        let syncs = sim.count("sync");
        pin(&sim, 79, "applications:later.desktop");
        steps.send(Msg::ConfigChanged);
        steps.tick();
        assert_eq!(sim.count("sync"), syncs, "still stopped");
        // other widget types are not affected
        sim.edit(yw(79), |c| {
            c.vals.insert(
                "extraItems".into(),
                entry(true, true, &["org.kde.plasma.a", "obs"]),
            );
        });
        steps.send(Msg::ConfigChanged);
        assert_eq!(sim.count("sync"), syncs + 1);
        assert!(sim.is_uniform(TRAY));
        assert!(!sim.is_uniform(TASKS));
        // the stopped type's snapshot was not touched while it was stopped
        assert_eq!(steps.canonical_launchers().len(), 3 + 3);
        // "sync now" resets the guard and syncs again
        steps.send(Msg::SyncNow);
        assert_eq!(sim.count("sync"), syncs + 2);
        assert!(sim.is_uniform(TASKS));
        assert!(steps.rig.worker.halted.is_empty());
    }

    #[test]
    fn the_same_panel_changing_again_and_again_is_no_flip_flop() {
        let sim = Fake::with_world(world());
        let mut steps = Steps::started(sim.clone(), Opts::new(true));
        for i in 0..8 {
            steps.settle();
            pin(&sim, 104, &format!("applications:g{i}.desktop"));
            steps.send(Msg::ConfigChanged);
        }
        assert_eq!(sim.count("sync"), 8);
        assert!(errors(&steps.events()).is_empty());
    }

    #[test]
    fn old_source_changes_expire_from_the_window() {
        let sim = Fake::with_world(world());
        let mut steps = Steps::started(sim.clone(), Opts::new(true));
        let long_ago = Instant::now()
            .checked_sub(FLIP_WINDOW * 2)
            .expect("the clock has run long enough");
        steps.rig.worker.sources.insert(
            TASKS_K.to_string(),
            VecDeque::from([(long_ago, 104), (long_ago, 179), (long_ago, 104)]),
        );
        steps.settle();
        pin(&sim, 179, "applications:new.desktop");
        steps.send(Msg::ConfigChanged);
        assert_eq!(sim.count("sync"), 1);
        assert!(errors(&steps.events()).is_empty());
        assert_eq!(steps.rig.worker.sources[TASKS_K].len(), 1);
    }

    #[test]
    fn echoes_and_recoveries_are_no_source_changes() {
        // a pending snapshot is recovered from the canonical config: that is no user change
        let sim = Fake::with_world(world());
        let mut snapshot = agreed();
        snapshot.set_pending(true);
        pin(&sim, 104, "applications:half.desktop");
        let mut opts = Opts::new(true);
        opts.snapshot = snapshot;
        let steps = Steps::started(sim.clone(), opts);
        assert!(steps.rig.worker.sources.is_empty());
    }

    // ---- robustness ----

    #[test]
    fn retries_while_plasmashell_is_not_running() {
        let sim = Fake::with_world(world());
        sim.0.borrow_mut().fail_next = [PlasmaError::NotRunning, PlasmaError::NotRunning].into();
        let out = run_until(&sim, true, &[], 1);
        assert_eq!(sim.count("status"), 3);
        assert_eq!(out.errors().len(), 1, "same error is reported once");
        assert!(out.errors()[0].contains("not running"));
        assert_eq!(out.statuses().len(), 1);
    }

    #[test]
    fn retries_when_connecting_fails() {
        let sim = Fake::with_world(world());
        sim.0.borrow_mut().connect_fail = [PlasmaError::NotRunning, PlasmaError::NotRunning].into();
        let out = run_until(&sim, true, &[], 1);
        assert_eq!(sim.0.borrow().connects, 3);
        assert_eq!(out.statuses().len(), 1);
    }

    #[test]
    fn reconnects_after_a_connection_error() {
        let sim = Fake::with_world(world());
        sim.0.borrow_mut().fail_next = [PlasmaError::Connection(zbus::Error::InvalidReply)].into();
        let out = run_until(&sim, true, &[], 1);
        assert_eq!(sim.0.borrow().connects, 2);
        assert_eq!(out.statuses().len(), 1);
    }

    #[test]
    fn script_error_at_start_is_retried_but_not_later() {
        // plasmashell may answer before its panels exist: retried during start-up
        let sim = Fake::with_world(world());
        sim.0.borrow_mut().fail_next =
            [PlasmaError::Script("no panel on screen 0 (primary)".into())].into();
        let out = run_until(&sim, true, &[], 1);
        assert_eq!(sim.count("status"), 2);
        assert_eq!(out.statuses().len(), 1);

        // an error that cannot heal by waiting is reported once, not retried
        let sim = Fake::with_world(world());
        let parse_err = Report::parse("x").expect_err("invalid json");
        sim.0.borrow_mut().fail_next = [parse_err].into();
        let out = run_until(&sim, true, &[Msg::ConfigChanged], 1);
        assert_eq!(sim.count("status"), 2, "no retry of a parse error");
        assert_eq!(out.errors().len(), 1);
        assert_eq!(out.statuses().len(), 1, "later messages still work");
    }

    #[test]
    fn shutdown_interrupts_the_backoff() {
        let sim = Fake::with_world(world());
        sim.0.borrow_mut().connect_fail = std::iter::repeat_with(|| PlasmaError::NotRunning)
            .take(100)
            .collect();
        let mut opts = Opts::new(true);
        opts.timing = Timing {
            backoff: vec![Duration::from_secs(30)],
            ..fast()
        };
        let started = Instant::now();
        let out = go(&sim, opts, &[]);
        assert!(started.elapsed() < Duration::from_secs(5));
        assert_eq!(sim.0.borrow().connects, 1);
        assert_eq!(out.errors().len(), 1);
    }

    #[test]
    fn gives_up_on_a_sync_that_never_converges() {
        // every round the user changes something else, so the gate lets each check through
        let stuck_world = || {
            let sim = Fake::with_world(world());
            sim.0.borrow_mut().stuck = true;
            sim
        };
        let rounds = |sim: &Fake, steps: &mut Steps, n: usize| {
            for i in 0..n {
                pin(sim, 104, &format!("applications:p{i}.desktop"));
                steps.send(Msg::ConfigChanged);
            }
        };
        let sim = stuck_world();
        let mut steps = Steps::started(sim.clone(), Opts::new(true));
        rounds(&sim, &mut steps, 6);
        assert_eq!(sim.count("sync"), MAX_STUCK_SYNCS as usize);
        assert!(
            errors(&steps.events())
                .iter()
                .any(|e| e.contains("does not converge"))
        );

        // an explicit "sync now" still tries again
        steps.send(Msg::SyncNow);
        assert_eq!(sim.count("sync"), MAX_STUCK_SYNCS as usize + 1);
    }

    #[test]
    fn status_calls_follow_the_snapshot() {
        // with a snapshot the status is read against its canonical configs, without one against
        // the legacy master
        let sim = Fake::with_world(world());
        let mut steps = Steps::new(sim.clone(), Opts::new(true));
        assert!(steps.rig.worker.start().is_ok());
        let inputs = sim.0.borrow().inputs.clone();
        let desired = inputs[0].1.desired.as_ref().expect("desired mode");
        assert_eq!(
            desired.keys().map(String::as_str).collect::<Vec<_>>(),
            [TASKS_K, TRAY_K]
        );
        assert!(
            inputs
                .iter()
                .all(|(m, i)| *m != Mode::Status || i.desired.is_some())
        );
        assert!(
            inputs
                .iter()
                .all(|(_, i)| i.expect.is_none() && i.targets.is_none())
        );

        let sim = Fake::with_world(world());
        let mut opts = Opts::new(true);
        opts.snapshot = Snapshot::default();
        let _ = Steps::started(sim.clone(), opts);
        assert_eq!(sim.0.borrow().inputs[0].1, ScriptInput::default());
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
    }

    fn persist_for_tests(snapshot: Snapshot, saved: &Rc<RefCell<Vec<Snapshot>>>) -> Persist {
        let saved = Rc::clone(saved);
        Persist {
            snapshot,
            save_state: Box::new(|_| Ok(())),
            save_snapshot: Box::new(move |s| {
                saved.borrow_mut().push(s.clone());
                Ok(())
            }),
        }
    }

    #[test]
    fn sync_once_runs_one_check_through_the_planner() {
        let sim = Fake::with_world(world());
        pin(&sim, 104, "applications:new.desktop");
        let saved = Rc::new(RefCell::new(Vec::new()));
        let persist = persist_for_tests(agreed(), &saved);
        let outcome = sync_once_with(|| Ok(sim.clone()), State::default(), persist);
        assert!(outcome.errors.is_empty());
        let report = outcome.report.expect("a status");
        assert!(report.is_all_in_sync());
        assert!(sim.is_uniform(TASKS));
        assert_eq!(
            sim.launchers(179),
            with(&BASE_L, "applications:new.desktop")
        );
        assert_eq!(sim.count("sync"), 1);
        let saved = saved.borrow();
        assert!(saved.len() >= 2 && !saved.last().expect("saved").pending());
    }

    #[test]
    fn sync_once_ignores_the_auto_sync_switch_but_not_the_planner() {
        let sim = Fake::with_world(world());
        let state = State {
            auto_sync: false,
            ..State::default()
        };
        let saved = Rc::new(RefCell::new(Vec::new()));
        let outcome = sync_once_with(
            || Ok(sim.clone()),
            state,
            persist_for_tests(agreed(), &saved),
        );
        assert!(outcome.report.is_some());
        assert_eq!(sim.count("sync"), 0, "nothing to do");
        assert!(saved.borrow().is_empty(), "snapshot untouched");
    }

    #[test]
    fn sync_once_fails_fast_when_plasmashell_is_not_there() {
        let started = Instant::now();
        let saved = Rc::new(RefCell::new(Vec::new()));
        let outcome = sync_once_with(
            || Err::<Fake, _>(PlasmaError::NotRunning),
            State::default(),
            persist_for_tests(agreed(), &saved),
        );
        assert!(started.elapsed() < Duration::from_secs(5));
        assert!(outcome.report.is_none());
        assert!(outcome.errors.iter().any(|e| e.contains("not running")));
    }

    #[test]
    fn sync_once_reports_a_conflict_notice() {
        let sim = Fake::with_world(world());
        pin(&sim, 104, "applications:one.desktop");
        pin(&sim, 79, "applications:two.desktop");
        let saved = Rc::new(RefCell::new(Vec::new()));
        let outcome = sync_once_with(
            || Ok(sim.clone()),
            State::default(),
            persist_for_tests(agreed(), &saved),
        );
        assert!(outcome.notice.is_some_and(|n| n.contains("Konflikt")));
    }

    #[test]
    fn status_once_is_read_only_and_follows_the_snapshot() {
        let sim = Fake::with_world(world());
        pin(&sim, 104, "applications:new.desktop");
        let report = status_once(&sim, &agreed()).expect("status");
        assert_eq!(sim.0.borrow().log, ["status"]);
        assert!(report.needs_sync(), "104 differs from the snapshot");
        let input = sim.0.borrow().inputs[0].1.clone();
        assert!(input.desired.is_some() && input.expect.is_none() && input.targets.is_none());
        // without a snapshot the legacy master is the baseline
        status_once(&sim, &Snapshot::default()).expect("status");
        assert_eq!(sim.0.borrow().inputs[1].1, ScriptInput::default());
    }
}

#[cfg(test)]
mod trace_tests {
    use super::*;

    #[test]
    fn trace_line_lists_the_steps_in_order() {
        let ms = Duration::from_millis;
        let line = trace_line(
            "inotify",
            &[("fp", ms(3)), ("status", ms(41)), ("sync", ms(58))],
            ms(110),
            "",
        );
        assert_eq!(
            line,
            "inotify: fp=3.0ms status=41.0ms sync=58.0ms done=110.0ms"
        );
        assert!(trace_line("poll", &[], ms(1), "unchanged").ends_with("done=1.0ms (unchanged)"));
    }

    #[test]
    fn a_disabled_trace_records_nothing() {
        let mut trace = Trace::default();
        trace.begin("poll");
        trace.mark("fp");
        assert!(trace.finish("").is_none());
        let mut trace = Trace {
            enabled: true,
            ..Trace::default()
        };
        trace.begin("poll");
        trace.begin("check"); // the running pass keeps its trigger
        trace.mark("fp");
        let line = trace.finish("").expect("a line");
        assert!(line.starts_with("poll: fp="), "{line}");
        assert!(trace.finish("").is_none(), "finished once");
    }
}
