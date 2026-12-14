//! The finished app: tray icon, window, app worker, config watcher and the single-instance
//! service, wired together.
//!
//! Threads: the main thread owns Slint and runs its event loop. The app worker (`app.rs`)
//! talks to Plasma and reports [`AppEvent`]s through an observer. A small dispatcher thread
//! handles [`UiCommand`]s from the window, the tray and the single-instance service. Both
//! feed the same [`Shared`] state, which pushes changes to window and tray.

use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::thread;
use std::time::{Duration, SystemTime};

use crate::app::{self, AppEvent, AppHandle, Msg};
use crate::instance::{self, Instance};
use crate::notify;
use crate::state::{SourceMode, State};
use crate::tray::TrayHandle;
use crate::ui::{Ui, UiCommand, UiHandle, ViewState};
use crate::update::{self, InstallMethod};
use crate::updater::{self, Settings, UpdateHandle, UpdateStatus};
use crate::view::ViewModel;
use crate::watcher::{self, ConfigWatcher, WatcherHandle};
use crate::{EXIT_ERROR, EXIT_IN_SYNC, WATCH_DEBOUNCE};

/// How often the "last synced ... ago" text is refreshed.
const TIME_REFRESH: Duration = Duration::from_secs(5);

/// What was last pushed, so unchanged content is not sent again.
#[derive(Default)]
struct Pushed {
    view: Option<ViewState>,
    tooltip: Option<String>,
    auto_sync: Option<bool>,
    source_any: Option<bool>,
    update_tag: Option<String>,
    /// Release tag the user ignored, for the notification decision.
    ignored: Option<String>,
    /// Release tag a notification was already shown for.
    notified: Option<String>,
}

struct Inner {
    model: ViewModel,
    pushed: Pushed,
}

/// The view model plus the outputs it is pushed to. Shared between threads.
struct Shared {
    inner: Mutex<Inner>,
    ui: UiHandle,
    tray: Option<TrayHandle>,
    /// Set once after start-up (the checker needs the worker, which needs this); stays unset
    /// when the checker thread could not start.
    updater: OnceLock<UpdateHandle>,
    /// Running version (text) and install method, for the update banner.
    installed: String,
    install_method: InstallMethod,
    /// To the worker, which persists the notified tag. Set once after the worker started.
    to_worker: OnceLock<Sender<Msg>>,
}

impl Shared {
    fn new(model: ViewModel, ui: UiHandle, tray: Option<TrayHandle>, state: &State) -> Self {
        Self {
            inner: Mutex::new(Inner {
                model,
                pushed: Pushed {
                    ignored: state.ignored_version.clone(),
                    notified: state.notified_version.clone(),
                    ..Pushed::default()
                },
            }),
            to_worker: OnceLock::new(),
            ui,
            tray,
            updater: OnceLock::new(),
            installed: update::installed_version(),
            install_method: update::install_method(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        // The data stays consistent when a thread panicked while holding the lock.
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Changes the model and pushes the result.
    fn update(&self, change: impl FnOnce(&mut ViewModel)) {
        let mut inner = self.lock();
        change(&mut inner.model);
        self.push(&mut inner);
    }

    /// Like [`Shared::update`], but sends the window state even if it equals the last one:
    /// a checkbox the user just clicked may have drifted from the model (e.g. when the
    /// autostart file could not be written) and must be reset.
    fn update_forced(&self, change: impl FnOnce(&mut ViewModel)) {
        let mut inner = self.lock();
        change(&mut inner.model);
        inner.pushed.view = None;
        self.push(&mut inner);
    }

    /// Re-renders without a model change (the relative time moves on by itself).
    fn refresh(&self) {
        let mut inner = self.lock();
        self.push(&mut inner);
    }

    /// Refreshes the window and the tray for a while after a manual update action: the
    /// checker works in the background (a fetch may take seconds), so the result arrives later.
    fn refresh_soon(self: &Arc<Self>) {
        let shared = Arc::clone(self);
        // Failing to start the helper only delays the update display to the periodic refresh.
        let _ = thread::Builder::new()
            .name("update-refresh".into())
            .spawn(move || {
                for _ in 0..40 {
                    thread::sleep(Duration::from_millis(500));
                    shared.refresh();
                }
            });
    }

    fn set_ignored(&self, tag: Option<String>) {
        self.lock().pushed.ignored = tag;
    }

    /// Shows a desktop notification once per release. Marks the tag as notified at once (also
    /// when the notification server is missing), so a failure is not retried every refresh.
    fn notify_if_due(&self, inner: &mut Inner, status: &UpdateStatus) {
        let pushed = &mut inner.pushed;
        let Some(tag) = notify::should_notify(
            status,
            pushed.ignored.as_deref(),
            pushed.notified.as_deref(),
            inner.model.update_check(),
        ) else {
            return;
        };
        let UpdateStatus::Available { release, .. } = status else {
            return;
        };
        pushed.notified = Some(tag.clone());
        if let Some(to_worker) = self.to_worker.get() {
            let _ = to_worker.send(Msg::SetNotifiedVersion(Some(tag)));
        }
        let url = release.url.clone();
        let result = notify::spawn(release, &self.installed, self.install_method, move || {
            if let Err(e) = update::open_url(&url) {
                eprintln!("kdetaskbarsync: cannot open the release page: {e}");
            }
        });
        if let Err(e) = result {
            eprintln!("kdetaskbarsync: could not start the notification thread: {e}");
        }
    }

    fn push(&self, inner: &mut Inner) {
        if let Some(updater) = self.updater.get() {
            let status = updater.status();
            inner
                .model
                .set_update(&status, &self.installed, self.install_method);
            self.notify_if_due(inner, &status);
        }
        let view = inner.model.view(SystemTime::now());
        if inner.pushed.view.as_ref() != Some(&view) {
            // Fails only once the event loop has ended, when nobody looks anymore.
            let _ = self.ui.update(view.clone());
            inner.pushed.view = Some(view);
        }
        let Some(tray) = &self.tray else { return };
        let tooltip = inner.model.tooltip();
        if inner.pushed.tooltip.as_ref() != Some(&tooltip) {
            tray.set_status(&tooltip);
            inner.pushed.tooltip = Some(tooltip);
        }
        let auto_sync = inner.model.auto_sync();
        if inner.pushed.auto_sync != Some(auto_sync) {
            tray.set_auto_sync(auto_sync);
            inner.pushed.auto_sync = Some(auto_sync);
        }
        let update_tag = inner.model.update_tag().map(str::to_owned);
        if inner.pushed.update_tag != update_tag {
            tray.set_update(update_tag.as_deref());
            inner.pushed.update_tag = update_tag;
        }
        let source_any = inner.model.source_mode() == SourceMode::Any;
        if inner.pushed.source_any != Some(source_any) {
            tray.set_source_any(source_any);
            inner.pushed.source_any = Some(source_any);
        }
    }
}

/// Handles commands until `Quit`, then shuts everything down in order and ends the UI.
fn dispatch(
    commands: Receiver<UiCommand>,
    shared: Arc<Shared>,
    worker: AppHandle,
    watcher: WatcherHandle,
) {
    let updater = shared.updater.get().cloned();
    let to_worker = worker.sender();
    // A send only fails if the worker ended, which only happens during shutdown.
    for command in commands {
        match command {
            UiCommand::SyncNow => {
                let _ = to_worker.send(Msg::SyncNow);
            }
            UiCommand::SetAutoSync(on) => {
                let _ = to_worker.send(Msg::SetAutoSync(on));
                // The worker confirms with an event; this makes the tray follow at once.
                shared.update_forced(|m| m.apply(AppEvent::AutoSync(on)));
            }
            UiCommand::SetSourceMode(mode) => {
                let _ = to_worker.send(Msg::SetSourceMode(mode));
                // The worker confirms with an event; this makes window and tray follow at once.
                shared.update_forced(|m| m.apply(AppEvent::SourceMode(mode)));
            }
            UiCommand::SetAutostart(on) => {
                let result = if on {
                    crate::autostart::enable()
                } else {
                    crate::autostart::disable()
                };
                // Show what is really on disk, not what was asked for.
                let enabled = crate::autostart::is_enabled();
                let error = result.err().map(|e| e.to_string());
                shared.update_forced(|m| m.set_autostart(enabled, error));
            }
            UiCommand::SetUpdateCheck(on) => {
                let _ = to_worker.send(Msg::SetUpdateCheck(on));
                if let Some(updater) = &updater {
                    updater.set_enabled(on);
                }
                shared.update_forced(|m| m.set_update_check(on));
            }
            UiCommand::CheckForUpdates => {
                if let Some(updater) = &updater {
                    updater.check_now();
                    shared.update_forced(|m| m.set_update_error(None));
                    shared.refresh_soon();
                }
            }
            UiCommand::OpenRelease => {
                // The URL comes from the checker, never from the window.
                let url = match updater.as_ref().map(UpdateHandle::status) {
                    Some(UpdateStatus::Available { release, .. }) => Some(release.url),
                    _ => None,
                };
                if let Some(url) = url {
                    let error = update::open_url(&url).err();
                    shared.update_forced(|m| m.set_update_error(error));
                }
            }
            UiCommand::IgnoreRelease => {
                let tag = match updater.as_ref().map(UpdateHandle::status) {
                    Some(UpdateStatus::Available { release, .. }) => Some(release.tag),
                    _ => None,
                };
                if let (Some(tag), Some(updater)) = (tag, &updater) {
                    let _ = to_worker.send(Msg::SetIgnoredVersion(Some(tag.clone())));
                    shared.set_ignored(Some(tag.clone()));
                    updater.set_ignored(Some(tag));
                    shared.update_forced(|m| m.set_update_error(None));
                    shared.refresh_soon();
                }
            }
            UiCommand::ShowWindow => {
                let _ = shared.ui.show();
            }
            UiCommand::Quit => break,
        }
    }
    if let Some(updater) = &updater {
        updater.stop();
    }
    watcher.stop();
    worker.shutdown();
    let _ = shared.ui.quit();
}

/// Starts the update checker thread; a failure to start only disables update checks.
fn start_update_checker(
    state: &State,
    record: impl Fn(u64) + Send + 'static,
) -> Option<UpdateHandle> {
    let settings = Settings {
        enabled: state.update_check,
        ignored_tag: state.ignored_version.clone(),
        last_check: state.last_check,
    };
    match updater::spawn(settings, record) {
        Ok(handle) => Some(handle),
        Err(e) => {
            eprintln!("kdetaskbarsync: could not start the update checker: {e}");
            None
        }
    }
}

/// Runs the tray app until "Beenden". Returns the process exit code.
pub fn run() -> u8 {
    let (commands_tx, commands_rx) = mpsc::channel::<UiCommand>();

    // Held until the end of `run`: dropping it would release the bus name.
    let _instance = match instance::claim_with_commands(commands_tx.clone()) {
        Ok(Instance::Primary(connection)) => Some(connection),
        Ok(Instance::AlreadyRunning) => {
            return match instance::request_show() {
                Ok(()) => {
                    eprintln!("kdetaskbarsync: already running, asked it to show its window");
                    EXIT_IN_SYNC
                }
                Err(e) => {
                    eprintln!("kdetaskbarsync: already running, but it did not answer: {e}");
                    EXIT_ERROR
                }
            };
        }
        Err(e) => {
            eprintln!("kdetaskbarsync: single-instance check unavailable: {e}");
            None
        }
    };

    let state = State::load();
    let ui = match Ui::new(commands_tx.clone()) {
        Ok(ui) => ui,
        Err(e) => {
            eprintln!("kdetaskbarsync: cannot create the window: {e}");
            return EXIT_ERROR;
        }
    };
    let tray = match TrayHandle::spawn(
        state.auto_sync,
        state.source_mode == SourceMode::Any,
        commands_tx.clone(),
    ) {
        Ok(tray) => Some(tray),
        Err(e) => {
            eprintln!("kdetaskbarsync: no tray icon: {e}");
            None
        }
    };

    let mut model = ViewModel::new(state.auto_sync, crate::autostart::is_enabled());
    model.apply(AppEvent::SourceMode(state.source_mode));
    model.set_update_check(state.update_check);
    let shared = Arc::new(Shared::new(model, ui.handle(), tray.clone(), &state));
    shared.refresh();

    let observer = {
        let shared = Arc::clone(&shared);
        move |event: AppEvent| {
            let autostart = crate::autostart::is_enabled();
            shared.update(|m| {
                m.refresh_autostart(autostart);
                m.apply(event);
            });
        }
    };
    let state_for_updater = state.clone();
    let worker = match app::spawn(state, false, observer) {
        Ok(worker) => worker,
        Err(e) => {
            eprintln!("kdetaskbarsync: could not start the worker thread: {e}");
            return EXIT_ERROR;
        }
    };
    // The checker only reports successful checks; the worker owns and saves the state file.
    // Kept until the end of `run`: dropping the last handle ends the thread.
    let to_worker = worker.sender();
    // Cannot fail: set once, before the checker (which triggers notifications) exists.
    let _ = shared.to_worker.set(to_worker.clone());
    let _updater = start_update_checker(&state_for_updater, move |at| {
        // A send only fails once the worker has ended (shutdown).
        let _ = to_worker.send(Msg::SetLastCheck(at));
    });
    if let Some(updater) = &_updater {
        // Cannot fail: set once, before the dispatcher thread exists.
        let _ = shared.updater.set(updater.clone());
        shared.refresh();
    }
    let watcher = watcher::default_config_path()
        .and_then(ConfigWatcher::new)
        .and_then(|w| w.spawn(WATCH_DEBOUNCE, worker.sender()));
    let watcher = match watcher {
        Ok(w) => w,
        Err(e) => {
            eprintln!("kdetaskbarsync: could not watch the Plasma config: {e}");
            worker.shutdown();
            return EXIT_ERROR;
        }
    };

    let dispatcher = {
        let shared = Arc::clone(&shared);
        thread::Builder::new()
            .name("dispatch".into())
            .spawn(move || dispatch(commands_rx, shared, worker, watcher))
    };
    let dispatcher = match dispatcher {
        Ok(handle) => handle,
        Err(e) => {
            eprintln!("kdetaskbarsync: could not start the command thread: {e}");
            return EXIT_ERROR;
        }
    };

    // Without a tray icon the window is the only way to reach the app.
    if tray.is_none()
        && let Err(e) = ui.show()
    {
        eprintln!("kdetaskbarsync: cannot show the window: {e}");
    }

    let timer = slint::Timer::default();
    {
        let shared = Arc::clone(&shared);
        timer.start(slint::TimerMode::Repeated, TIME_REFRESH, move || {
            shared.refresh();
        });
    }

    eprintln!("kdetaskbarsync {} started", env!("CARGO_PKG_VERSION"));
    let result = ui.run();
    // Normally the dispatcher ended the loop itself; if the loop failed, stop it now.
    let _ = commands_tx.send(UiCommand::Quit);
    let _ = dispatcher.join();
    match result {
        Ok(()) => EXIT_IN_SYNC,
        Err(e) => {
            eprintln!("kdetaskbarsync: event loop failed: {e}");
            EXIT_ERROR
        }
    }
}
