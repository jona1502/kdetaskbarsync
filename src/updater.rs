//! Background update checker: decides when to look for a new release and keeps the result.
//!
//! The scheduling decision is a pure function ([`next_delay`]); the thread (added on top)
//! only executes it. The actual fetch lives in `update.rs`.

use std::io;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::update::Release;

/// Waiting times of the checker. Tests shrink them to milliseconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Timing {
    /// Minimum wait before the first automatic check after the start.
    pub first_delay: Duration,
    /// Time between two successful automatic checks.
    pub interval: Duration,
    /// Wait before trying again after a failed automatic check (offline, curl missing).
    pub retry: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Timing {
            first_delay: Duration::from_secs(60),
            interval: Duration::from_secs(24 * 60 * 60),
            retry: Duration::from_secs(60 * 60),
        }
    }
}

/// Why the next automatic check is being scheduled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum After {
    /// The app just started (or the check was just switched on): no check ran in this run yet.
    Start,
    /// An automatic or manual check succeeded and `last_check` is now fresh.
    Success,
    /// An automatic check failed.
    Failure,
}

/// How long to wait before the next automatic check, or `None` when checks are switched off
/// (then there must be no network access at all).
///
/// `now` and `last_check` are Unix seconds, `last_check == 0` meaning never. At the start the
/// wait is the longer of `first_delay` and the rest of the interval since `last_check`, so a
/// restart does not ask GitHub again within a day. A `last_check` in the future (clock jump)
/// never delays by more than one interval.
pub fn next_delay(
    timing: &Timing,
    enabled: bool,
    now: u64,
    last_check: u64,
    after: After,
) -> Option<Duration> {
    if !enabled {
        return None;
    }
    let remaining = || {
        let due = last_check.saturating_add(timing.interval.as_secs());
        Duration::from_secs(due.saturating_sub(now)).min(timing.interval)
    };
    Some(match after {
        After::Failure => timing.retry,
        After::Success => remaining(),
        After::Start => remaining().max(timing.first_delay),
    })
}

/// What the checker knows, for the UI to read.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum UpdateStatus {
    /// No check has finished in this run (or checks are off).
    #[default]
    Unknown,
    /// This build is current, or the newer release is the one the user chose to ignore.
    UpToDate {
        /// Unix seconds of the check.
        checked_at: u64,
        /// The newer release the user ignored, kept so a manual check can still show it.
        ignored: Option<Release>,
    },
    /// A newer release exists.
    Available { release: Release, checked_at: u64 },
    /// The last manual check failed (automatic failures are only logged).
    Failed(String),
}

/// Turns a fetch result into a status: a release whose tag equals `ignored_tag` counts as up
/// to date for display but is kept in `ignored`.
pub fn status_for(
    result: &Option<Release>,
    ignored_tag: Option<&str>,
    checked_at: u64,
) -> UpdateStatus {
    match result {
        Some(release) if ignored_tag == Some(release.tag.as_str()) => UpdateStatus::UpToDate {
            checked_at,
            ignored: Some(release.clone()),
        },
        Some(release) => UpdateStatus::Available {
            release: release.clone(),
            checked_at,
        },
        None => UpdateStatus::UpToDate {
            checked_at,
            ignored: None,
        },
    }
}

/// Result of one fetch: the newer release, if any.
pub type FetchResult = Result<Option<Release>, String>;

/// What the thread starts from (the persisted update settings).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settings {
    pub enabled: bool,
    pub ignored_tag: Option<String>,
    /// Unix seconds of the last successful check, 0 = never.
    pub last_check: u64,
}

#[allow(dead_code)] // used by the update UI (next task)
enum Cmd {
    CheckNow,
    SetEnabled(bool),
    SetIgnored(Option<String>),
    Stop,
}

type SharedStatus = Arc<Mutex<UpdateStatus>>;

fn lock(status: &SharedStatus) -> MutexGuard<'_, UpdateStatus> {
    // A plain value: it stays usable when a thread panicked while holding the lock.
    status.lock().unwrap_or_else(PoisonError::into_inner)
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// Handle to the checker thread. Cheap to clone. The thread ends when [`UpdateHandle::stop`]
/// is called or the last handle is dropped, so it never blocks the app exit.
#[allow(dead_code)] // used by the update UI (next task)
#[derive(Clone)]
pub struct UpdateHandle {
    tx: Sender<Cmd>,
    status: SharedStatus,
}

#[allow(dead_code)] // used by the update UI (next task)
impl UpdateHandle {
    /// The latest status. Never blocks for long.
    pub fn status(&self) -> UpdateStatus {
        lock(&self.status).clone()
    }

    /// Asks for an immediate check, also when automatic checks are off. A failure shows up
    /// as [`UpdateStatus::Failed`]. The thread may be busy with a running fetch for a while.
    pub fn check_now(&self) {
        let _ = self.tx.send(Cmd::CheckNow);
    }

    /// Switches automatic checks on or off.
    pub fn set_enabled(&self, on: bool) {
        let _ = self.tx.send(Cmd::SetEnabled(on));
    }

    /// Sets the release tag to ignore (`None` clears it) and re-evaluates the status.
    pub fn set_ignored(&self, tag: Option<String>) {
        let _ = self.tx.send(Cmd::SetIgnored(tag));
    }

    /// Asks the thread to end. Does not wait: a running fetch is abandoned at process exit.
    pub fn stop(&self) {
        let _ = self.tx.send(Cmd::Stop);
    }
}

/// Starts the checker with the real fetch (`curl`). `record` is called with the Unix time
/// after every successful check, on the checker thread: the owner of the state file persists
/// it there (the checker never writes the state file itself).
pub fn spawn(
    settings: Settings,
    record: impl Fn(u64) + Send + 'static,
) -> io::Result<UpdateHandle> {
    spawn_with(settings, Timing::default(), crate::update::check, record)
}

/// Like [`spawn`] with an injectable fetch and timing.
pub fn spawn_with(
    settings: Settings,
    timing: Timing,
    fetch: impl FnMut() -> FetchResult + Send + 'static,
    record: impl Fn(u64) + Send + 'static,
) -> io::Result<UpdateHandle> {
    let (tx, rx) = mpsc::channel();
    let status: SharedStatus = Arc::default();
    let checker = Checker {
        timing,
        enabled: settings.enabled,
        ignored_tag: settings.ignored_tag,
        last_check: settings.last_check,
        fetch,
        record,
        status: Arc::clone(&status),
        last_result: None,
    };
    thread::Builder::new()
        .name("update".into())
        .spawn(move || checker.run(rx))?;
    Ok(UpdateHandle { tx, status })
}

struct Checker<F, R> {
    timing: Timing,
    enabled: bool,
    ignored_tag: Option<String>,
    last_check: u64,
    fetch: F,
    record: R,
    status: SharedStatus,
    /// The last successful fetch (time, result), to re-evaluate when the ignored tag changes.
    last_result: Option<(u64, Option<Release>)>,
}

impl<F, R> Checker<F, R>
where
    F: FnMut() -> FetchResult,
    R: Fn(u64),
{
    fn deadline(&self, after: After) -> Option<Instant> {
        next_delay(
            &self.timing,
            self.enabled,
            unix_now(),
            self.last_check,
            after,
        )
        .map(|d| Instant::now() + d)
    }

    fn run(mut self, rx: Receiver<Cmd>) {
        let mut deadline = self.deadline(After::Start);
        loop {
            let cmd = match deadline {
                Some(at) => match rx.recv_timeout(at.saturating_duration_since(Instant::now())) {
                    Ok(cmd) => Some(cmd),
                    Err(RecvTimeoutError::Timeout) => None,
                    Err(RecvTimeoutError::Disconnected) => return,
                },
                // Off: no timer, only commands wake the thread.
                None => match rx.recv() {
                    Ok(cmd) => Some(cmd),
                    Err(_) => return,
                },
            };
            match cmd {
                None => {
                    let after = if self.check(false) {
                        After::Success
                    } else {
                        After::Failure
                    };
                    deadline = self.deadline(after);
                }
                Some(Cmd::CheckNow) => {
                    // A failed manual check leaves the schedule alone.
                    if self.check(true) {
                        deadline = self.deadline(After::Success);
                    }
                }
                Some(Cmd::SetEnabled(on)) => {
                    if on != self.enabled {
                        self.enabled = on;
                        deadline = self.deadline(After::Start);
                    }
                }
                Some(Cmd::SetIgnored(tag)) => self.set_ignored(tag),
                Some(Cmd::Stop) => return,
            }
        }
    }

    /// One fetch. Returns whether it succeeded.
    fn check(&mut self, manual: bool) -> bool {
        match (self.fetch)() {
            Ok(result) => {
                let now = unix_now();
                self.last_check = now;
                (self.record)(now);
                *lock(&self.status) = status_for(&result, self.ignored_tag.as_deref(), now);
                self.last_result = Some((now, result));
                true
            }
            Err(e) => {
                eprintln!("kdetaskbarsync: update check failed: {e}");
                if manual {
                    *lock(&self.status) = UpdateStatus::Failed(e);
                }
                false
            }
        }
    }

    fn set_ignored(&mut self, tag: Option<String>) {
        self.ignored_tag = tag;
        let mut status = lock(&self.status);
        // A shown failure stays until the next check.
        if let Some((at, result)) = &self.last_result
            && !matches!(*status, UpdateStatus::Failed(_))
        {
            *status = status_for(result, self.ignored_tag.as_deref(), *at);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DAY: u64 = 24 * 60 * 60;

    fn delay(enabled: bool, now: u64, last: u64, after: After) -> Option<Duration> {
        next_delay(&Timing::default(), enabled, now, last, after)
    }

    #[test]
    fn disabled_never_schedules() {
        for after in [After::Start, After::Success, After::Failure] {
            assert_eq!(delay(false, 1_000_000, 0, after), None);
        }
    }

    #[test]
    fn first_check_after_start_waits_60_seconds_if_never_checked() {
        assert_eq!(
            delay(true, 1_000_000, 0, After::Start),
            Some(Duration::from_secs(60))
        );
    }

    #[test]
    fn recent_check_waits_for_the_rest_of_the_day() {
        let now = 1_000_000;
        assert_eq!(
            delay(true, now, now - 3_600, After::Start),
            Some(Duration::from_secs(DAY - 3_600))
        );
    }

    #[test]
    fn old_check_is_due_after_the_start_delay() {
        let now = 10 * DAY;
        assert_eq!(
            delay(true, now, now - 2 * DAY, After::Start),
            Some(Duration::from_secs(60))
        );
        // Almost due: the 60 s floor still applies.
        assert_eq!(
            delay(true, now, now - DAY + 5, After::Start),
            Some(Duration::from_secs(60))
        );
    }

    #[test]
    fn success_waits_one_interval() {
        let now = 1_000_000;
        assert_eq!(
            delay(true, now, now, After::Success),
            Some(Duration::from_secs(DAY))
        );
    }

    #[test]
    fn failure_retries_sooner() {
        assert_eq!(
            delay(true, 1_000_000, 0, After::Failure),
            Some(Duration::from_secs(3_600))
        );
    }

    #[test]
    fn last_check_in_the_future_is_capped() {
        let now = 1_000_000;
        assert_eq!(
            delay(true, now, now + 50 * DAY, After::Start),
            Some(Duration::from_secs(DAY))
        );
    }

    fn release(tag: &str) -> Release {
        Release {
            tag: tag.into(),
            version: crate::update::parse_version(tag).expect("valid tag"),
            url: "https://github.com/jona1502/kdetaskbarsync/releases/tag/x".into(),
            body: String::new(),
        }
    }

    #[test]
    fn no_release_is_up_to_date() {
        assert_eq!(
            status_for(&None, None, 5),
            UpdateStatus::UpToDate {
                checked_at: 5,
                ignored: None
            }
        );
    }

    #[test]
    fn newer_release_is_available() {
        let r = release("v0.3.0");
        assert_eq!(
            status_for(&Some(r.clone()), Some("v0.2.5"), 5),
            UpdateStatus::Available {
                release: r,
                checked_at: 5
            }
        );
    }

    #[test]
    fn ignored_release_counts_as_up_to_date_but_is_kept() {
        let r = release("v0.3.0");
        assert_eq!(
            status_for(&Some(r.clone()), Some("v0.3.0"), 5),
            UpdateStatus::UpToDate {
                checked_at: 5,
                ignored: Some(r)
            }
        );
    }

    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    const LONG: Duration = Duration::from_secs(3600);

    fn fast() -> Timing {
        Timing {
            first_delay: Duration::from_millis(10),
            interval: LONG,
            retry: LONG,
        }
    }

    fn settings(enabled: bool, last_check: u64) -> Settings {
        Settings {
            enabled,
            ignored_tag: None,
            last_check,
        }
    }

    fn wait_for(cond: impl Fn() -> bool) -> bool {
        for _ in 0..400 {
            if cond() {
                return true;
            }
            thread::sleep(Duration::from_millis(5));
        }
        false
    }

    /// A fetch that counts its calls and returns `result`; plus the counter and the
    /// recorded times.
    #[allow(clippy::type_complexity)]
    fn counting(
        result: FetchResult,
    ) -> (
        impl FnMut() -> FetchResult + Send + 'static,
        Arc<AtomicUsize>,
        Arc<Mutex<Vec<u64>>>,
        impl Fn(u64) + Send + 'static,
    ) {
        let calls = Arc::new(AtomicUsize::new(0));
        let recorded = Arc::new(Mutex::new(Vec::new()));
        let c = Arc::clone(&calls);
        let fetch = move || {
            c.fetch_add(1, Ordering::SeqCst);
            result.clone()
        };
        let rec = {
            let r = Arc::clone(&recorded);
            move |t| r.lock().expect("lock").push(t)
        };
        (fetch, calls, recorded, rec)
    }

    #[test]
    fn automatic_check_runs_and_records_the_time() {
        let (fetch, calls, recorded, rec) = counting(Ok(Some(release("v0.3.0"))));
        let h = spawn_with(settings(true, 0), fast(), fetch, rec).expect("spawn");
        assert!(wait_for(|| matches!(
            h.status(),
            UpdateStatus::Available { .. }
        )));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(recorded.lock().expect("lock").len(), 1);
        h.stop();
    }

    #[test]
    fn disabled_makes_no_fetch() {
        let (fetch, calls, _, rec) = counting(Ok(None));
        let h = spawn_with(settings(false, 0), fast(), fetch, rec).expect("spawn");
        thread::sleep(Duration::from_millis(150));
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        assert_eq!(h.status(), UpdateStatus::Unknown);
        h.stop();
    }

    #[test]
    fn recent_last_check_throttles_the_start() {
        let (fetch, calls, _, rec) = counting(Ok(None));
        let h = spawn_with(settings(true, unix_now()), fast(), fetch, rec).expect("spawn");
        thread::sleep(Duration::from_millis(150));
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        h.stop();
    }

    #[test]
    fn manual_check_ignores_throttle_and_switch() {
        let (fetch, calls, recorded, rec) = counting(Ok(None));
        let h = spawn_with(settings(false, unix_now()), fast(), fetch, rec).expect("spawn");
        h.check_now();
        assert!(wait_for(|| matches!(
            h.status(),
            UpdateStatus::UpToDate { .. }
        )));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(recorded.lock().expect("lock").len(), 1);
        h.stop();
    }

    #[test]
    fn automatic_failure_keeps_status_manual_failure_is_stored() {
        let (fetch, calls, recorded, rec) = counting(Err("offline".into()));
        let h = spawn_with(settings(true, 0), fast(), fetch, rec).expect("spawn");
        assert!(wait_for(|| calls.load(Ordering::SeqCst) == 1));
        thread::sleep(Duration::from_millis(30));
        assert_eq!(h.status(), UpdateStatus::Unknown);
        h.check_now();
        assert!(wait_for(
            || h.status() == UpdateStatus::Failed("offline".into())
        ));
        assert!(recorded.lock().expect("lock").is_empty());
        h.stop();
    }

    #[test]
    fn enabling_schedules_a_check_and_ignoring_reevaluates() {
        let (fetch, _, _, rec) = counting(Ok(Some(release("v0.3.0"))));
        let h = spawn_with(settings(false, 0), fast(), fetch, rec).expect("spawn");
        h.set_enabled(true);
        assert!(wait_for(|| matches!(
            h.status(),
            UpdateStatus::Available { .. }
        )));
        h.set_ignored(Some("v0.3.0".into()));
        assert!(wait_for(|| matches!(
            h.status(),
            UpdateStatus::UpToDate {
                ignored: Some(_),
                ..
            }
        )));
        h.set_ignored(None);
        assert!(wait_for(|| matches!(
            h.status(),
            UpdateStatus::Available { .. }
        )));
        h.stop();
    }

    #[test]
    fn thread_ends_when_the_last_handle_is_dropped() {
        struct Guard(Arc<AtomicBool>);
        impl Drop for Guard {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }
        let ended = Arc::new(AtomicBool::new(false));
        let guard = Guard(Arc::clone(&ended));
        let fetch = move || {
            let _ = &guard;
            Ok(None)
        };
        let h = spawn_with(settings(false, 0), fast(), fetch, |_| {}).expect("spawn");
        assert!(!ended.load(Ordering::SeqCst));
        drop(h);
        assert!(wait_for(|| ended.load(Ordering::SeqCst)));
    }
}
