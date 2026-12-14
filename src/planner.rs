//! Pure sync planner: decides, per logical widget key `type#n` (widget plugin id plus instance
//! ordinal on its panel), what every participant should look like and which widgets must be written.
//! Instances of one type are matched by ordinal across panels and never compared with each other. No I/O; the caller reads the status, runs the plan through
//! `sync.js` and commits the snapshot afterwards. See `docs/multi-source.md`.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::time::{Duration, Instant};

use crate::config::{Canon, Config, Entry, Value};
use crate::plasma::{Primary, Report, Status, WidgetResult, split_logical_key};
use crate::snapshot::Snapshot;

/// How long after our own write a widget is not trusted as a source (echo of the write).
pub const SETTLE: Duration = Duration::from_secs(3);

/// Which panel(s) may be the source of a change (persisted in `state`).
pub use crate::state::SourceMode;

/// Everything `decide` looks at.
#[derive(Debug, Clone)]
pub struct Input<'a> {
    /// Current state, read with `DESIRED` = snapshot canonicals (or legacy): carries
    /// `config`/`canon`/`fp` per widget.
    pub report: &'a Report,
    pub snapshot: &'a Snapshot,
    pub mode: SourceMode,
    /// Widget id to the time we wrote it.
    pub recently_written: &'a HashMap<u32, Instant>,
    pub now: Instant,
    /// Echo window, normally [`SETTLE`].
    pub settle: Duration,
    /// Take this panel's widget config as desired for every type it has, whatever the snapshot says.
    pub force_source: Option<u32>,
}

/// Where the desired config comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source {
    /// The config of this panel's widget.
    Panel(u32),
    /// Per-key merge of the configs of these changed panels.
    Merged(Vec<u32>),
    /// The snapshot's canonical config is re-asserted (recovery, new or echoing widgets).
    Canonical,
}

/// The writes to perform for one logical widget key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncAction {
    /// What every participant of the type must look like (raw strings of the chosen source).
    pub desired: Config,
    pub source: Source,
    /// Widget ids that need writing.
    pub targets: Vec<u32>,
    /// The panels of `targets` (what the script's `TARGETS` takes).
    pub target_panels: Vec<u32>,
    /// Widget id to fingerprint, for every widget that is written and every source widget
    /// (compare-and-swap guard).
    pub expect: BTreeMap<u32, String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    Nothing,
    /// Normal sync towards `desired`.
    Sync(SyncAction),
    /// First sync of a type without usable snapshot: the preferred panel wins once.
    Bootstrap(SyncAction),
}

/// The canonical config and members to store. For `Action::Nothing` it can be committed
/// right away, for a sync only after the write has been verified.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewSnapshot {
    pub canonical: Config,
    /// Sorted widget ids of all participants.
    pub members: Vec<u32>,
}

/// Why the planner chose its action (for logging and tests).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reason {
    /// Forced by `force_source`.
    Forced,
    /// Primary mode: the primary panel is the source.
    Primary,
    /// Primary mode: the primary panel has no widget of this type.
    PrimaryLacksType,
    /// The snapshot is pending: recovery from the canonical config.
    Recovery,
    /// No snapshot (or no known member): everybody already agreed, state adopted.
    Adopted,
    /// No snapshot (or no known member): the preferred panel wins once.
    Bootstrap,
    /// Nobody changed; deviating widgets (new, returning or echoing) get the canonical config.
    Reassert,
    /// Exactly one panel changed.
    SingleSource,
    /// Several panels changed, all in the same way.
    SameChange,
    /// Several panels changed differently, but not the same key: merged without a loser.
    Merged,
    /// Several panels changed the same key differently: a winner was chosen, see the notice.
    Conflict,
    /// Everything already matches.
    InSync,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TypePlan {
    /// Logical widget key `type#n`.
    pub key: String,
    pub action: Action,
    pub new_snapshot: Option<NewSnapshot>,
    /// German hint for the user about overridden changes.
    pub notice: Option<String>,
    pub reason: Reason,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    /// One plan per logical key found in the report.
    pub types: Vec<TypePlan>,
    /// The snapshot was pending and is being recovered from; the caller clears the flag once
    /// the plan is applied and verified.
    pub pending_recovery: bool,
}

/// One widget of the logical key that takes part in the sync.
struct Part<'a> {
    panel: u32,
    screen: i32,
    widget: u32,
    config: &'a Config,
    canon: Canon,
    fp: String,
}

impl<'a> Part<'a> {
    fn from_result(w: &'a WidgetResult) -> Option<Self> {
        if matches!(w.status, Status::Missing | Status::Error) || w.screen < 0 {
            return None;
        }
        let config = w.config.as_ref()?;
        let canon = config.canon();
        let fp = w.fp.clone().unwrap_or_else(|| canon.fp());
        Some(Part {
            panel: w.panel,
            screen: w.screen,
            widget: w.widget?,
            config,
            canon,
            fp,
        })
    }

    fn order_key(&self) -> (i32, u32) {
        (self.screen, self.panel)
    }
}

struct Ctx<'a> {
    input: &'a Input<'a>,
    primary: Option<u32>,
}

/// Decides what to do for every widget type found in the report.
pub fn decide(input: &Input<'_>) -> Plan {
    let primary = input
        .report
        .primary
        .as_ref()
        .map(|Primary { panel, .. }| *panel);
    let ctx = Ctx { input, primary };
    let mut by_key: BTreeMap<String, Vec<Part<'_>>> = BTreeMap::new();
    for w in &input.report.results {
        if let Some(part) = Part::from_result(w) {
            by_key.entry(w.logical_key()).or_default().push(part);
        }
    }
    let types = by_key
        .into_iter()
        .map(|(key, mut parts)| {
            parts.sort_by_key(Part::order_key);
            plan_type(&ctx, &key, &parts)
        })
        .collect();
    let pending_recovery = input.mode == SourceMode::Any && input.snapshot.pending();
    Plan {
        types,
        pending_recovery,
    }
}

impl Ctx<'_> {
    fn is_recent(&self, widget: u32) -> bool {
        self.input.recently_written.get(&widget).is_some_and(|t| {
            self.input
                .now
                .checked_duration_since(*t)
                .is_none_or(|age| age < self.input.settle)
        })
    }

    /// The primary panel's part if it takes part, else the lowest (screen, panel).
    fn preferred<'p, 'a>(
        &self,
        parts: impl IntoIterator<Item = &'p Part<'a>>,
    ) -> Option<&'p Part<'a>>
    where
        'a: 'p,
    {
        let parts: Vec<&Part<'a>> = parts.into_iter().collect();
        parts
            .iter()
            .find(|p| Some(p.panel) == self.primary)
            .or_else(|| parts.iter().min_by_key(|p| p.order_key()))
            .copied()
    }
}

/// True if writing `want` to `p` would change something the script can actually write.
/// A scalar the target has but `want` lacks cannot be deleted by the script; it is ignored
/// so the app does not retry the same no-op write forever.
fn needs_write(want: &Canon, p: &Part<'_>) -> bool {
    let keys = want.0.keys().chain(p.canon.0.keys());
    keys.into_iter().any(|k| {
        let (w, h) = (want.0.get(k), p.canon.0.get(k));
        if w == h {
            return false;
        }
        let undeletable = w.is_none() && p.config.vals.get(k).is_some_and(|e| !e.list);
        !undeletable
    })
}

/// German name of a widget type for hints and errors.
pub fn display_name(widget_type: &str) -> &str {
    match widget_type {
        "org.kde.plasma.systemmonitor" => "Systemmonitor",
        "org.kde.plasma.icontasks" | "org.kde.plasma.taskmanager" => "Taskleiste",
        "org.kde.plasma.systemtray" => "Systemtray",
        "org.kde.plasma.kickoff" | "org.kde.plasma.kicker" | "org.kde.plasma.kickerdash" => {
            "Starter"
        }
        other => other,
    }
}

/// German name of a logical key for hints and errors: the type's name, numbered from 1 for the
/// instances of a type that can occur several times ("Systemmonitor 2"; the others only from the
/// second instance on).
pub fn key_name(key: &str) -> String {
    let (ty, n) = split_logical_key(key);
    let name = display_name(ty);
    if n > 0 || ty == SYSTEMMONITOR {
        format!("{name} {}", n + 1)
    } else {
        name.to_string()
    }
}

const SYSTEMMONITOR: &str = "org.kde.plasma.systemmonitor";

/// Completes a plan once the desired config is known: selects the targets, the CAS guard
/// and the snapshot update.
#[allow(clippy::too_many_arguments)]
fn finish(
    ctx: &Ctx<'_>,
    key: &str,
    parts: &[Part<'_>],
    desired: Config,
    source: Source,
    source_widgets: &[u32],
    reason: Reason,
    notice: Option<String>,
) -> TypePlan {
    let want = desired.canon();
    let targets: Vec<&Part<'_>> = parts.iter().filter(|p| needs_write(&want, p)).collect();
    let mut members: Vec<u32> = parts.iter().map(|p| p.widget).collect();
    members.sort_unstable();

    let stored = ctx.input.snapshot.entry(key);
    let unchanged = stored.is_some_and(|e| {
        let mut m = e.members.clone();
        m.sort_unstable();
        m == members
            && serde_json::from_value::<Config>(e.canonical.clone())
                .is_ok_and(|c| c.canon() == want)
    });
    let new_snapshot = (!unchanged).then(|| NewSnapshot {
        canonical: desired.clone(),
        members,
    });

    if targets.is_empty() {
        let reason = match reason {
            Reason::Bootstrap => Reason::Adopted,
            _ => Reason::InSync,
        };
        return TypePlan {
            key: key.to_string(),
            action: Action::Nothing,
            new_snapshot,
            notice,
            reason,
        };
    }

    let mut expect: BTreeMap<u32, String> =
        targets.iter().map(|p| (p.widget, p.fp.clone())).collect();
    for p in parts.iter().filter(|p| source_widgets.contains(&p.widget)) {
        expect.insert(p.widget, p.fp.clone());
    }
    let sync = SyncAction {
        desired,
        source,
        targets: targets.iter().map(|p| p.widget).collect(),
        target_panels: targets.iter().map(|p| p.panel).collect(),
        expect,
    };
    let action = if reason == Reason::Bootstrap {
        Action::Bootstrap(sync)
    } else {
        Action::Sync(sync)
    };
    TypePlan {
        key: key.to_string(),
        action,
        new_snapshot,
        notice,
        reason,
    }
}

/// Plans a sync that takes `part`'s config as desired.
fn from_panel(
    ctx: &Ctx<'_>,
    t: &str,
    parts: &[Part<'_>],
    part: &Part<'_>,
    reason: Reason,
) -> TypePlan {
    finish(
        ctx,
        t,
        parts,
        part.config.clone(),
        Source::Panel(part.panel),
        &[part.widget],
        reason,
        None,
    )
}

fn plan_type(ctx: &Ctx<'_>, t: &str, parts: &[Part<'_>]) -> TypePlan {
    if let Some(forced) = ctx.input.force_source
        && let Some(part) = parts.iter().find(|p| p.panel == forced)
    {
        return from_panel(ctx, t, parts, part, Reason::Forced);
    }
    if ctx.input.mode == SourceMode::Primary {
        return match parts.iter().find(|p| Some(p.panel) == ctx.primary) {
            Some(part) => from_panel(ctx, t, parts, part, Reason::Primary),
            None => TypePlan {
                key: t.to_string(),
                action: Action::Nothing,
                new_snapshot: None,
                notice: None,
                reason: Reason::PrimaryLacksType,
            },
        };
    }
    plan_any(ctx, t, parts)
}

/// Mode `Any`: detect which panel changed relative to the snapshot.
fn plan_any(ctx: &Ctx<'_>, t: &str, parts: &[Part<'_>]) -> TypePlan {
    let entry = ctx.input.snapshot.entry(t);
    let base = entry.and_then(|e| serde_json::from_value::<Config>(e.canonical.clone()).ok());
    let (Some(entry), Some(base)) = (entry, base) else {
        return bootstrap(ctx, t, parts);
    };
    if !parts.iter().any(|p| entry.members.contains(&p.widget)) {
        return bootstrap(ctx, t, parts);
    }
    if ctx.input.snapshot.pending() {
        return finish(
            ctx,
            t,
            parts,
            base,
            Source::Canonical,
            &[],
            Reason::Recovery,
            None,
        );
    }

    let base_canon = base.canon();
    let changed: Vec<&Part<'_>> = parts
        .iter()
        .filter(|p| {
            p.canon != base_canon && entry.members.contains(&p.widget) && !ctx.is_recent(p.widget)
        })
        .collect();
    let Some(first) = changed.first() else {
        // Nobody changed: new, returning or echoing widgets get the canonical config.
        return finish(
            ctx,
            t,
            parts,
            base,
            Source::Canonical,
            &[],
            Reason::Reassert,
            None,
        );
    };
    let sources: Vec<u32> = changed.iter().map(|p| p.widget).collect();
    if changed.iter().all(|p| p.canon == first.canon) {
        let reason = if changed.len() == 1 {
            Reason::SingleSource
        } else {
            Reason::SameChange
        };
        if let Some(part) = ctx.preferred(changed.iter().copied()) {
            return finish(
                ctx,
                t,
                parts,
                part.config.clone(),
                Source::Panel(part.panel),
                &sources,
                reason,
                None,
            );
        }
    }
    resolve_conflict(ctx, t, parts, &base, &changed)
}

/// Several panels changed differently: resolve key by key.
fn resolve_conflict(
    ctx: &Ctx<'_>,
    t: &str,
    parts: &[Part<'_>],
    base: &Config,
    changed: &[&Part<'_>],
) -> TypePlan {
    let (desired, conflicts) = merge(ctx, base, changed);
    let reason = if conflicts.is_empty() {
        Reason::Merged
    } else {
        Reason::Conflict
    };
    let panels: Vec<u32> = changed.iter().map(|p| p.panel).collect();
    let sources: Vec<u32> = changed.iter().map(|p| p.widget).collect();
    let notice = conflict_notice(t, &conflicts);
    finish(
        ctx,
        t,
        parts,
        desired,
        Source::Merged(panels),
        &sources,
        reason,
        notice,
    )
}

/// A key that several changed panels set differently.
struct Conflict {
    /// Panels whose value for the key lost.
    losers: Vec<u32>,
    /// The winner is the primary panel (else the lowest screen).
    by_primary: bool,
}

fn values<'c>(canon: &'c Canon, key: &str) -> &'c [String] {
    canon.0.get(key).map_or(&[], Vec::as_slice)
}

/// Per-key resolution of several changed panels against the canonical `base`.
///
/// * set-lists: 3-way merge, `(base + added by any) - removed by any`, never a conflict;
/// * everything else: the one panel that changed the key wins; if several changed it
///   differently the primary panel wins, else the lowest (screen, panel).
///
/// Values are the raw strings of the panel they come from.
fn merge(ctx: &Ctx<'_>, base: &Config, changed: &[&Part<'_>]) -> (Config, Vec<Conflict>) {
    let base_canon = base.canon();
    let mut keys: Vec<String> = base.keys.clone();
    for p in changed {
        for k in p.config.vals.keys().chain(&p.config.keys) {
            if !keys.contains(k) {
                keys.push(k.clone());
            }
        }
    }
    let mut out = Config::default();
    let mut conflicts = Vec::new();
    for key in &keys {
        let base_values = values(&base_canon, key);
        let movers: Vec<&Part<'_>> = changed
            .iter()
            .copied()
            .filter(|p| values(&p.canon, key) != base_values)
            .collect();
        let entry = if movers.is_empty() {
            base.vals.get(key).cloned()
        } else if is_set_key(base, &movers, key) {
            Some(merge_set(base_values, &movers, key))
        } else {
            let Some(winner) = ctx.preferred(movers.iter().copied()) else {
                continue;
            };
            let losers: Vec<u32> = movers
                .iter()
                .filter(|p| values(&p.canon, key) != values(&winner.canon, key))
                .map(|p| p.panel)
                .collect();
            if !losers.is_empty() {
                conflicts.push(Conflict {
                    losers,
                    by_primary: Some(winner.panel) == ctx.primary,
                });
            }
            winner.config.vals.get(key).cloned()
        };
        if let Some(entry) = entry {
            out.keys.push(key.clone());
            out.vals.insert(key.clone(), entry);
        }
    }
    (out, conflicts)
}

fn is_set_key(base: &Config, movers: &[&Part<'_>], key: &str) -> bool {
    let set = |c: &Config| c.vals.get(key).is_some_and(|e| e.list && e.set);
    set(base) || movers.iter().any(|p| set(p.config))
}

fn merge_set(base_values: &[String], movers: &[&Part<'_>], key: &str) -> Entry {
    let base: BTreeSet<&String> = base_values.iter().collect();
    let mut result = base.clone();
    let mut removed: BTreeSet<&String> = BTreeSet::new();
    for p in movers {
        let theirs: BTreeSet<&String> = values(&p.canon, key).iter().collect();
        result.extend(theirs.difference(&base));
        removed.extend(base.difference(&theirs));
    }
    Entry {
        list: true,
        set: true,
        v: Value::List(result.difference(&removed).map(|s| (*s).clone()).collect()),
    }
}

/// "Konflikt bei Taskleiste: Panel 104 überschrieben (Hauptmonitor gewinnt)", one sentence
/// per kind of winner.
fn conflict_notice(key: &str, conflicts: &[Conflict]) -> Option<String> {
    let name = key_name(key);
    let sentence = |by_primary: bool, rule: &str| {
        let panels: BTreeSet<u32> = conflicts
            .iter()
            .filter(|c| c.by_primary == by_primary)
            .flat_map(|c| c.losers.iter().copied())
            .collect();
        (!panels.is_empty()).then(|| {
            let list: Vec<String> = panels.iter().map(u32::to_string).collect();
            format!(
                "Konflikt bei {name}: Panel {} überschrieben ({rule})",
                list.join(", ")
            )
        })
    };
    let parts: Vec<String> = [
        sentence(true, "Hauptmonitor gewinnt"),
        sentence(false, "niedrigster Bildschirm gewinnt"),
    ]
    .into_iter()
    .flatten()
    .collect();
    (!parts.is_empty()).then(|| parts.join("; "))
}

/// No usable snapshot: all agree means adopt, otherwise the preferred panel wins once.
fn bootstrap(ctx: &Ctx<'_>, t: &str, parts: &[Part<'_>]) -> TypePlan {
    match ctx.preferred(parts) {
        Some(part) => from_panel(ctx, t, parts, part, Reason::Bootstrap),
        None => empty_plan(t),
    }
}

/// `parts` is never empty (a type only exists because it has a participant), but avoid a panic.
fn empty_plan(t: &str) -> TypePlan {
    TypePlan {
        key: t.to_string(),
        action: Action::Nothing,
        new_snapshot: None,
        notice: None,
        reason: Reason::InSync,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // logical keys `type#n` (the single instance of these types is #0)
    const TASKS: &str = "org.kde.plasma.icontasks#0";
    const TRAY: &str = "org.kde.plasma.systemtray#0";

    fn ord(items: &[&str]) -> Entry {
        Entry {
            list: true,
            set: false,
            v: Value::List(items.iter().map(|s| s.to_string()).collect()),
        }
    }

    fn set(items: &[&str]) -> Entry {
        Entry {
            list: true,
            set: true,
            v: Value::List(items.iter().map(|s| s.to_string()).collect()),
        }
    }

    fn sc(s: &str) -> Entry {
        Entry {
            list: false,
            set: false,
            v: Value::Scalar(s.to_string()),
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
            ("indicateAudioStreams", sc("false")),
            ("launchers", ord(launchers)),
        ])
    }

    fn tray(extra: &[&str]) -> Config {
        cfg(vec![
            ("extraItems", set(extra)),
            ("hiddenItems", set(&["h"])),
        ])
    }

    /// Widget ids: the task manager of panel `p` is `p + 1000`, its tray `p + 2000`.
    fn tw(panel: u32) -> u32 {
        panel + 1000
    }
    fn yw(panel: u32) -> u32 {
        panel + 2000
    }

    const BASE_L: [&str; 3] = [
        "applications:a.desktop",
        "applications:b.desktop",
        "applications:c.desktop",
    ];
    const BASE_T: [&str; 2] = ["org.kde.plasma.a", "org.kde.plasma.b"];

    /// `key` is a logical key `type#n`.
    fn result(
        panel: u32,
        screen: i32,
        key: &str,
        widget: Option<u32>,
        c: Option<&Config>,
    ) -> WidgetResult {
        let (ty, instance) = split_logical_key(key);
        WidgetResult {
            panel,
            screen,
            widget_type: ty.to_string(),
            widget,
            instance: Some(instance),
            status: if c.is_some() {
                Status::InSync
            } else {
                Status::Missing
            },
            changed_keys: vec![],
            diff_keys: None,
            verified_in_sync: None,
            reorder_only_keys: None,
            unresolved_keys: None,
            repaired_keys: None,
            error: None,
            config: c.cloned(),
            canon: c.map(Config::canon),
            fp: c.map(|c| c.canon().fp()),
            stale: false,
            not_targeted: false,
        }
    }

    /// One panel: (panel, screen, task manager config, tray config).
    type PanelCfg = (u32, i32, Option<Config>, Option<Config>);

    fn report(panels: &[PanelCfg]) -> Report {
        let mut results = Vec::new();
        for (panel, screen, t, y) in panels {
            results.push(result(
                *panel,
                *screen,
                TASKS,
                t.as_ref().map(|_| tw(*panel)),
                t.as_ref(),
            ));
            results.push(result(
                *panel,
                *screen,
                TRAY,
                y.as_ref().map(|_| yw(*panel)),
                y.as_ref(),
            ));
        }
        Report {
            mode: crate::plasma::Mode::Status,
            plasma: "6.8.4".into(),
            master: None,
            primary: Some(Primary {
                panel: 179,
                screen: 0,
            }),
            results,
            skipped: vec![],
            errors: vec![],
            added: vec![],
        }
    }

    /// 179/104/79 on screens 0/1/2 with the given configs; all have a tray.
    fn three(t179: &[&str], t104: &[&str], t79: &[&str]) -> Report {
        report(&[
            (179, 0, Some(tasks(t179)), Some(tray(&BASE_T))),
            (104, 1, Some(tasks(t104)), Some(tray(&BASE_T))),
            (79, 2, Some(tasks(t79)), Some(tray(&BASE_T))),
        ])
    }

    struct Env {
        report: Report,
        snap: Snapshot,
        mode: SourceMode,
        recent: HashMap<u32, Instant>,
        force: Option<u32>,
        t0: Instant,
        later: Duration,
    }

    impl Env {
        fn new(report: Report) -> Env {
            Env {
                report,
                snap: Snapshot::default(),
                mode: SourceMode::Any,
                recent: HashMap::new(),
                force: None,
                t0: Instant::now(),
                later: Duration::from_secs(1),
            }
        }

        /// Snapshot with the agreed configs, members are the given panels' widgets.
        fn agreed(mut self, t: &[&str], y: &[&str], member_panels: &[u32]) -> Env {
            let ids = |f: fn(u32) -> u32| member_panels.iter().map(|p| f(*p)).collect::<Vec<_>>();
            let canon = |c: Config| serde_json::to_value(c).expect("serialises");
            self.snap.set_entry(TASKS, canon(tasks(t)), ids(tw));
            self.snap.set_entry(TRAY, canon(tray(y)), ids(yw));
            self
        }

        fn run(&self) -> Plan {
            decide(&Input {
                report: &self.report,
                snapshot: &self.snap,
                mode: self.mode,
                recently_written: &self.recent,
                now: self.t0 + self.later,
                settle: SETTLE,
                force_source: self.force,
            })
        }
    }

    fn of<'a>(plan: &'a Plan, ty: &str) -> &'a TypePlan {
        plan.types
            .iter()
            .find(|t| t.key == ty)
            .expect("type planned")
    }

    fn sync_of(tp: &TypePlan) -> &SyncAction {
        match &tp.action {
            Action::Sync(s) | Action::Bootstrap(s) => s,
            Action::Nothing => panic!("expected a sync, got nothing ({:?})", tp.reason),
        }
    }

    fn launchers(c: &Config) -> Vec<String> {
        match &c.vals["launchers"].v {
            Value::List(l) => l.clone(),
            Value::Scalar(s) => vec![s.clone()],
        }
    }

    fn with(base: &[&str], extra: &str) -> Vec<String> {
        let mut v: Vec<String> = base.iter().map(|s| s.to_string()).collect();
        v.push(extra.to_string());
        v
    }

    fn strs(v: &[String]) -> Vec<&str> {
        v.iter().map(String::as_str).collect()
    }

    const ALL: [u32; 3] = [179, 104, 79];

    #[test]
    fn all_agree_without_snapshot_adopts() {
        let plan = Env::new(three(&BASE_L, &BASE_L, &BASE_L)).run();
        assert!(!plan.pending_recovery);
        assert_eq!(plan.types.len(), 2);
        for ty in [TASKS, TRAY] {
            let tp = of(&plan, ty);
            assert_eq!(tp.action, Action::Nothing);
            assert_eq!(tp.reason, Reason::Adopted);
            let snap = tp.new_snapshot.as_ref().expect("adopted");
            let f = if ty == TASKS { tw } else { yw };
            assert_eq!(snap.members, vec![f(79), f(104), f(179)]);
        }
        assert_eq!(
            of(&plan, TASKS)
                .new_snapshot
                .as_ref()
                .map(|s| s.canonical.clone()),
            Some(tasks(&BASE_L))
        );
    }

    #[test]
    fn all_disagree_without_snapshot_primary_wins() {
        let plan = Env::new(three(
            &BASE_L,
            &["applications:x.desktop"],
            &["applications:y.desktop"],
        ))
        .run();
        let tp = of(&plan, TASKS);
        assert_eq!(tp.reason, Reason::Bootstrap);
        let Action::Bootstrap(s) = &tp.action else {
            panic!("expected bootstrap, got {:?}", tp.action);
        };
        assert_eq!(s.source, Source::Panel(179));
        assert_eq!(s.desired, tasks(&BASE_L));
        assert_eq!(s.targets, vec![tw(104), tw(79)]);
        assert_eq!(s.target_panels, vec![104, 79]);
        let want: Vec<u32> = vec![tw(79), tw(104), tw(179)];
        assert_eq!(s.expect.keys().copied().collect::<Vec<_>>(), want);
        assert_eq!(s.expect[&tw(179)], tasks(&BASE_L).canon().fp());
        // the tray agrees everywhere
        assert_eq!(of(&plan, TRAY).action, Action::Nothing);
        assert!(tp.new_snapshot.is_some());
        assert_eq!(tp.notice, None);
    }

    #[test]
    fn bootstrap_falls_back_to_lowest_screen_without_primary_widget() {
        let r = report(&[
            (179, 0, Some(tasks(&BASE_L)), None),
            (104, 1, None, Some(tray(&["x"]))),
            (79, 2, None, Some(tray(&["y"]))),
        ]);
        let plan = Env::new(r).run();
        let s = sync_of(of(&plan, TRAY));
        assert_eq!(s.source, Source::Panel(104));
        assert_eq!(s.targets, vec![yw(79)]);
    }

    #[test]
    fn bootstrap_when_no_widget_is_a_member() {
        // snapshot knows only a widget that is gone now
        let plan = Env::new(three(&BASE_L, &["applications:x.desktop"], &BASE_L))
            .agreed(&BASE_L, &BASE_T, &[])
            .run();
        let tp = of(&plan, TASKS);
        assert_eq!(tp.reason, Reason::Bootstrap);
        assert_eq!(sync_of(tp).source, Source::Panel(179));
    }

    #[test]
    fn corrupt_snapshot_value_means_bootstrap() {
        let mut env = Env::new(three(&BASE_L, &BASE_L, &BASE_L));
        env.snap
            .set_entry(TASKS, serde_json::json!("junk"), vec![tw(179)]);
        let plan = env.run();
        assert_eq!(of(&plan, TASKS).reason, Reason::Adopted);
    }

    #[test]
    fn change_on_secondary_is_the_source() {
        let new = with(&BASE_L, "applications:d.desktop");
        let new: Vec<&str> = strs(&new);
        let plan = Env::new(three(&BASE_L, &new, &BASE_L))
            .agreed(&BASE_L, &BASE_T, &ALL)
            .run();
        let tp = of(&plan, TASKS);
        assert_eq!(tp.reason, Reason::SingleSource);
        let s = sync_of(tp);
        assert_eq!(s.source, Source::Panel(104));
        assert_eq!(s.desired, tasks(&new));
        assert_eq!(s.targets, vec![tw(179), tw(79)]);
        assert_eq!(s.target_panels, vec![179, 79]);
        assert_eq!(s.expect.len(), 3, "targets and the source are guarded");
        assert_eq!(tp.notice, None);
        let snap = tp.new_snapshot.as_ref().expect("planned canonical");
        assert_eq!(snap.canonical, tasks(&new));
        assert_eq!(snap.members, vec![tw(79), tw(104), tw(179)]);
        // the tray did not change
        let tray_plan = of(&plan, TRAY);
        assert_eq!(tray_plan.action, Action::Nothing);
        assert_eq!(tray_plan.reason, Reason::InSync);
        assert_eq!(tray_plan.new_snapshot, None);
    }

    #[test]
    fn change_on_primary_is_the_source() {
        let new = with(&BASE_L, "applications:d.desktop");
        let new: Vec<&str> = strs(&new);
        let plan = Env::new(three(&new, &BASE_L, &BASE_L))
            .agreed(&BASE_L, &BASE_T, &ALL)
            .run();
        let s = sync_of(of(&plan, TASKS));
        assert_eq!(s.source, Source::Panel(179));
        assert_eq!(s.targets, vec![tw(104), tw(79)]);
    }

    #[test]
    fn same_change_on_two_panels_is_no_conflict() {
        let new = with(&BASE_L, "applications:d.desktop");
        let new: Vec<&str> = strs(&new);
        let plan = Env::new(three(&BASE_L, &new, &new))
            .agreed(&BASE_L, &BASE_T, &ALL)
            .run();
        let tp = of(&plan, TASKS);
        assert_eq!(tp.reason, Reason::SameChange);
        assert_eq!(tp.notice, None);
        let s = sync_of(tp);
        assert_eq!(s.source, Source::Panel(104));
        assert_eq!(s.targets, vec![tw(179)]);
        assert_eq!(s.expect.len(), 3, "both changed panels are guarded");
    }

    #[test]
    fn different_changes_on_one_key_primary_wins_with_notice() {
        let a = with(&BASE_L, "applications:p.desktop");
        let b = with(&BASE_L, "applications:s.desktop");
        let plan = Env::new(three(&strs(&a), &strs(&b), &BASE_L))
            .agreed(&BASE_L, &BASE_T, &ALL)
            .run();
        let tp = of(&plan, TASKS);
        assert_eq!(tp.reason, Reason::Conflict);
        assert_eq!(
            tp.notice.as_deref(),
            Some("Konflikt bei Taskleiste: Panel 104 überschrieben (Hauptmonitor gewinnt)")
        );
        let s = sync_of(tp);
        assert_eq!(s.source, Source::Merged(vec![179, 104]));
        assert_eq!(launchers(&s.desired), a);
        assert_eq!(s.targets, vec![tw(104), tw(79)]);
    }

    #[test]
    fn different_changes_without_primary_lowest_screen_wins() {
        let a = with(&BASE_L, "applications:s1.desktop");
        let b = with(&BASE_L, "applications:s2.desktop");
        let plan = Env::new(three(&BASE_L, &strs(&a), &strs(&b)))
            .agreed(&BASE_L, &BASE_T, &ALL)
            .run();
        let tp = of(&plan, TASKS);
        assert_eq!(
            tp.notice.as_deref(),
            Some(
                "Konflikt bei Taskleiste: Panel 79 überschrieben (niedrigster Bildschirm gewinnt)"
            )
        );
        let s = sync_of(tp);
        assert_eq!(launchers(&s.desired), a);
        assert_eq!(s.targets, vec![tw(179), tw(79)]);
    }

    #[test]
    fn changes_to_different_keys_merge_without_notice() {
        let a = with(&BASE_L, "applications:d.desktop");
        let mut r = three(&BASE_L, &BASE_L, &BASE_L);
        r.results[2].config = Some(tasks(&strs(&a)));
        let mut other = tasks(&BASE_L);
        other.vals.insert("indicateAudioStreams".into(), sc("true"));
        r.results[4].config = Some(other);
        for w in &mut r.results {
            w.canon = w.config.as_ref().map(Config::canon);
            w.fp = w.canon.as_ref().map(Canon::fp);
        }
        let plan = Env::new(r).agreed(&BASE_L, &BASE_T, &ALL).run();
        let tp = of(&plan, TASKS);
        assert_eq!(tp.reason, Reason::Merged);
        assert_eq!(tp.notice, None);
        let s = sync_of(tp);
        assert_eq!(launchers(&s.desired), a);
        assert_eq!(s.desired.vals["indicateAudioStreams"], sc("true"));
        assert_eq!(s.targets.len(), 3);
    }

    #[test]
    fn new_panel_with_default_config_is_never_a_source() {
        // 79 is not a member and has its own default launchers
        let plan = Env::new(three(&BASE_L, &BASE_L, &["applications:default.desktop"]))
            .agreed(&BASE_L, &BASE_T, &[179, 104])
            .run();
        let tp = of(&plan, TASKS);
        assert_eq!(tp.reason, Reason::Reassert);
        let s = sync_of(tp);
        assert_eq!(s.source, Source::Canonical);
        assert_eq!(s.desired, tasks(&BASE_L));
        assert_eq!(s.targets, vec![tw(79)]);
        assert_eq!(s.expect.keys().copied().collect::<Vec<_>>(), vec![tw(79)]);
        let snap = tp.new_snapshot.as_ref().expect("members change");
        assert_eq!(snap.members, vec![tw(79), tw(104), tw(179)]);
    }

    #[test]
    fn returning_non_member_is_a_target_while_a_member_changed() {
        let new = with(&BASE_L, "applications:d.desktop");
        let plan = Env::new(three(&BASE_L, &strs(&new), &["applications:zzz.desktop"]))
            .agreed(&BASE_L, &BASE_T, &[179, 104])
            .run();
        let s = sync_of(of(&plan, TASKS));
        assert_eq!(s.source, Source::Panel(104));
        assert_eq!(launchers(&s.desired), new);
        assert_eq!(s.targets, vec![tw(179), tw(79)]);
    }

    #[test]
    fn recently_written_deviation_is_reasserted_not_a_source() {
        let new = with(&BASE_L, "applications:d.desktop");
        let mut env = Env::new(three(&BASE_L, &strs(&new), &BASE_L)).agreed(&BASE_L, &BASE_T, &ALL);
        env.recent.insert(tw(104), env.t0);
        let plan = env.run();
        let tp = of(&plan, TASKS);
        assert_eq!(tp.reason, Reason::Reassert);
        let s = sync_of(tp);
        assert_eq!(s.desired, tasks(&BASE_L));
        assert_eq!(s.targets, vec![tw(104)]);
    }

    #[test]
    fn deviation_after_the_settle_window_is_a_change() {
        let new = with(&BASE_L, "applications:d.desktop");
        let mut env = Env::new(three(&BASE_L, &strs(&new), &BASE_L)).agreed(&BASE_L, &BASE_T, &ALL);
        env.recent.insert(tw(104), env.t0);
        env.later = SETTLE + Duration::from_millis(1);
        let plan = env.run();
        assert_eq!(sync_of(of(&plan, TASKS)).source, Source::Panel(104));
    }

    #[test]
    fn pending_snapshot_recovers_the_canonical_config() {
        let new = with(&BASE_L, "applications:d.desktop");
        let mut env = Env::new(three(&BASE_L, &strs(&new), &BASE_L)).agreed(&BASE_L, &BASE_T, &ALL);
        env.snap.set_pending(true);
        let plan = env.run();
        assert!(plan.pending_recovery);
        let tp = of(&plan, TASKS);
        assert_eq!(tp.reason, Reason::Recovery);
        let s = sync_of(tp);
        assert_eq!(s.source, Source::Canonical);
        assert_eq!(s.desired, tasks(&BASE_L));
        assert_eq!(s.targets, vec![tw(104)]);
    }

    #[test]
    fn primary_mode_ignores_the_snapshot() {
        let new = with(&BASE_L, "applications:d.desktop");
        let mut env = Env::new(three(&BASE_L, &strs(&new), &BASE_L)).agreed(&BASE_L, &BASE_T, &ALL);
        env.mode = SourceMode::Primary;
        env.snap.set_pending(true);
        let plan = env.run();
        assert!(!plan.pending_recovery);
        let tp = of(&plan, TASKS);
        assert_eq!(tp.reason, Reason::Primary);
        let s = sync_of(tp);
        assert_eq!(s.source, Source::Panel(179));
        assert_eq!(s.targets, vec![tw(104)]);
        assert!(
            tp.new_snapshot.is_none(),
            "snapshot already holds the primary config"
        );
    }

    #[test]
    fn primary_mode_produces_a_snapshot_when_converged() {
        let mut env = Env::new(three(&BASE_L, &BASE_L, &BASE_L));
        env.mode = SourceMode::Primary;
        let tp = of(&env.run(), TASKS).clone();
        assert_eq!(tp.action, Action::Nothing);
        assert_eq!(tp.reason, Reason::InSync);
        assert_eq!(tp.new_snapshot.map(|s| s.canonical), Some(tasks(&BASE_L)));
    }

    #[test]
    fn primary_mode_without_primary_widget_does_nothing() {
        let r = report(&[
            (179, 0, Some(tasks(&BASE_L)), None),
            (104, 1, None, Some(tray(&["x"]))),
            (79, 2, None, Some(tray(&["y"]))),
        ]);
        let mut env = Env::new(r);
        env.mode = SourceMode::Primary;
        let tp = of(&env.run(), TRAY).clone();
        assert_eq!(tp.action, Action::Nothing);
        assert_eq!(tp.reason, Reason::PrimaryLacksType);
    }

    fn tray_report(t179: &[&str], t104: &[&str], t79: &[&str]) -> Report {
        report(&[
            (179, 0, Some(tasks(&BASE_L)), Some(tray(t179))),
            (104, 1, Some(tasks(&BASE_L)), Some(tray(t104))),
            (79, 2, Some(tasks(&BASE_L)), Some(tray(t79))),
        ])
    }

    #[test]
    fn tray_add_and_remove_on_different_panels_are_both_kept() {
        // 104 adds c, 79 removes a
        let added = ["org.kde.plasma.a", "org.kde.plasma.b", "org.kde.plasma.c"];
        let removed = ["org.kde.plasma.b"];
        let plan = Env::new(tray_report(&BASE_T, &added, &removed))
            .agreed(&BASE_L, &BASE_T, &ALL)
            .run();
        let tp = of(&plan, TRAY);
        assert_eq!(tp.reason, Reason::Merged);
        assert_eq!(tp.notice, None);
        let s = sync_of(tp);
        assert_eq!(s.source, Source::Merged(vec![104, 79]));
        assert_eq!(
            s.desired.vals["extraItems"],
            set(&["org.kde.plasma.b", "org.kde.plasma.c"])
        );
        // everything else stays at the canonical value
        assert_eq!(s.desired.vals["hiddenItems"], set(&["h"]));
        assert_eq!(s.targets, vec![yw(179), yw(104), yw(79)]);
        assert_eq!(s.expect.len(), 3);
        assert_eq!(
            tp.new_snapshot.as_ref().map(|n| n.canonical.clone()),
            Some(s.desired.clone())
        );
    }

    #[test]
    fn tray_same_item_added_twice_and_other_additions_union() {
        let a = ["org.kde.plasma.a", "org.kde.plasma.b", "x", "y"];
        let b = ["org.kde.plasma.a", "org.kde.plasma.b", "x", "z"];
        let plan = Env::new(tray_report(&BASE_T, &a, &b))
            .agreed(&BASE_L, &BASE_T, &ALL)
            .run();
        let tp = of(&plan, TRAY);
        assert_eq!(tp.notice, None);
        let s = sync_of(tp);
        assert_eq!(
            s.desired.vals["extraItems"],
            set(&["org.kde.plasma.a", "org.kde.plasma.b", "x", "y", "z"])
        );
    }

    #[test]
    fn force_source_wins_over_everything() {
        let new = with(&BASE_L, "applications:d.desktop");
        let forced = with(&BASE_L, "applications:forced.desktop");
        let mut env =
            Env::new(three(&BASE_L, &strs(&new), &strs(&forced))).agreed(&BASE_L, &BASE_T, &ALL);
        env.force = Some(79);
        let plan = env.run();
        let tp = of(&plan, TASKS);
        assert_eq!(tp.reason, Reason::Forced);
        let s = sync_of(tp);
        assert_eq!(s.source, Source::Panel(79));
        assert_eq!(launchers(&s.desired), forced);
        assert_eq!(s.targets, vec![tw(179), tw(104)]);
        // 79 has no deviating tray config; its tray config is forced onto the others (equal)
        assert_eq!(of(&plan, TRAY).action, Action::Nothing);
    }

    #[test]
    fn force_source_applies_in_primary_mode_and_skips_types_the_panel_lacks() {
        let r = report(&[
            (179, 0, Some(tasks(&BASE_L)), Some(tray(&["x"]))),
            (104, 1, Some(tasks(&["applications:o.desktop"])), None),
        ]);
        let mut env = Env::new(r);
        env.mode = SourceMode::Primary;
        env.force = Some(104);
        let plan = env.run();
        assert_eq!(sync_of(of(&plan, TASKS)).source, Source::Panel(104));
        // 104 has no tray: the normal primary rule applies
        assert_eq!(of(&plan, TRAY).reason, Reason::InSync);
    }

    #[test]
    fn pure_reorder_on_a_secondary_panel_is_propagated_in_that_order() {
        let reordered = [
            "applications:b.desktop",
            "applications:a.desktop",
            "applications:c.desktop",
        ];
        let plan = Env::new(three(&BASE_L, &reordered, &BASE_L))
            .agreed(&BASE_L, &BASE_T, &ALL)
            .run();
        let tp = of(&plan, TASKS);
        assert_eq!(tp.reason, Reason::SingleSource);
        let s = sync_of(tp);
        assert_eq!(s.source, Source::Panel(104));
        assert_eq!(strs(&launchers(&s.desired)), reordered);
        assert_eq!(s.targets, vec![tw(179), tw(79)]);
    }

    #[test]
    fn desired_carries_the_raw_strings_of_the_source() {
        let raw = [
            "applications:a.desktop",
            "file:///usr/share/applications/b.desktop?iconData=ZZ",
            "applications:c.desktop",
            "applications:d.desktop",
        ];
        let plan = Env::new(three(&BASE_L, &raw, &BASE_L))
            .agreed(&BASE_L, &BASE_T, &ALL)
            .run();
        let s = sync_of(of(&plan, TASKS));
        assert_eq!(strs(&launchers(&s.desired)), raw);
    }

    #[test]
    fn launcher_url_forms_are_not_a_change() {
        let alt = [
            "applications:a.desktop",
            "file:///usr/share/applications/b.desktop?iconData=ZZ",
            "applications:c.desktop",
        ];
        let plan = Env::new(three(&BASE_L, &alt, &BASE_L))
            .agreed(&BASE_L, &BASE_T, &ALL)
            .run();
        assert_eq!(of(&plan, TASKS).action, Action::Nothing);
    }

    #[test]
    fn everything_in_sync_plans_nothing_and_no_snapshot_change() {
        let plan = Env::new(three(&BASE_L, &BASE_L, &BASE_L))
            .agreed(&BASE_L, &BASE_T, &ALL)
            .run();
        for tp in &plan.types {
            assert_eq!(tp.action, Action::Nothing);
            assert_eq!(tp.reason, Reason::InSync);
            assert_eq!(tp.new_snapshot, None);
        }
    }

    #[test]
    fn matching_new_widget_only_updates_the_members() {
        let plan = Env::new(three(&BASE_L, &BASE_L, &BASE_L))
            .agreed(&BASE_L, &BASE_T, &[179, 104])
            .run();
        let tp = of(&plan, TASKS);
        assert_eq!(tp.action, Action::Nothing);
        let snap = tp.new_snapshot.as_ref().expect("members changed");
        assert_eq!(snap.members, vec![tw(79), tw(104), tw(179)]);
    }

    #[test]
    fn scalar_the_target_has_and_desired_lacks_does_not_loop() {
        let new = with(&BASE_L, "applications:d.desktop");
        let mut r = three(&BASE_L, &BASE_L, &BASE_L);
        // 104 changed the launchers and dropped the scalar, 79 still has it
        let mut changed = tasks(&strs(&new));
        changed.keys.retain(|k| k != "indicateAudioStreams");
        changed.vals.remove("indicateAudioStreams");
        r.results[2].config = Some(changed);
        for w in &mut r.results {
            w.canon = w.config.as_ref().map(Config::canon);
            w.fp = w.canon.as_ref().map(Canon::fp);
        }
        let plan = Env::new(r).agreed(&BASE_L, &BASE_T, &ALL).run();
        let s = sync_of(of(&plan, TASKS));
        // 179/79 get the new launchers, the scalar cannot be deleted
        assert_eq!(s.source, Source::Panel(104));
        assert_eq!(s.targets, vec![tw(179), tw(79)]);

        // when only the scalar is left over, nothing is written
        let mut r = three(&BASE_L, &BASE_L, &BASE_L);
        let mut plain = tasks(&BASE_L);
        plain.keys.retain(|k| k != "indicateAudioStreams");
        plain.vals.remove("indicateAudioStreams");
        r.results[0].config = Some(plain.clone());
        r.results[2].config = Some(plain);
        for w in &mut r.results {
            w.canon = w.config.as_ref().map(Config::canon);
            w.fp = w.canon.as_ref().map(Canon::fp);
        }
        let mut env = Env::new(r);
        env.snap.set_entry(
            TASKS,
            serde_json::to_value(tasks(&BASE_L).clone()).expect("serialises"),
            vec![],
        );
        // bootstrap: primary lacks the scalar, 104 keeps it and is not targeted
        let tp = of(&env.run(), TASKS).clone();
        assert_eq!(tp.action, Action::Nothing);
        assert_eq!(tp.reason, Reason::Adopted);
    }

    #[test]
    fn missing_error_and_negative_screen_widgets_do_not_take_part() {
        let mut r = three(&BASE_L, &["applications:x.desktop"], &BASE_L);
        r.results[2].status = Status::Error;
        let mut env = Env::new(r);
        let tp = of(&env.run(), TASKS).clone();
        assert_eq!(tp.action, Action::Nothing);
        assert_eq!(tp.reason, Reason::Adopted);
        assert_eq!(
            tp.new_snapshot.map(|s| s.members),
            Some(vec![tw(79), tw(179)])
        );
        env.report = report(&[
            (179, 0, Some(tasks(&BASE_L)), None),
            (50, -1, Some(tasks(&["applications:x.desktop"])), None),
        ]);
        let tp = of(&env.run(), TASKS).clone();
        assert_eq!(tp.reason, Reason::Adopted);
        assert_eq!(tp.new_snapshot.map(|s| s.members), Some(vec![tw(179)]));
    }

    #[test]
    fn live_fixture_only_has_undeletable_scalars_left() {
        // 104 and 79 differ from the primary only in scalar keys the primary lacks; the
        // script cannot delete those, so there is nothing to write (and nothing to retry).
        let json = include_str!("../tests/fixtures/status_v2_live.json");
        let report = Report::parse(json).expect("fixture parses");
        let snap = Snapshot::default();
        let recent = HashMap::new();
        let plan = decide(&Input {
            report: &report,
            snapshot: &snap,
            mode: SourceMode::Primary,
            recently_written: &recent,
            now: Instant::now(),
            settle: SETTLE,
            force_source: None,
        });
        let tp = of(&plan, TASKS);
        assert_eq!(tp.action, Action::Nothing);
        assert_eq!(tp.reason, Reason::InSync);
        let members = tp.new_snapshot.as_ref().map(|n| n.members.clone());
        assert_eq!(members, Some(vec![82, 107, 182]));
        // only the primary has a tray in the fixture
        assert_eq!(of(&plan, TRAY).action, Action::Nothing);
    }

    const KICK: &str = "org.kde.plasma.kickoff#0";

    fn kickoff(icon: &str, flag: bool) -> Config {
        let mut entries = vec![
            ("icon", sc(icon)),
            ("systemFavorites", ord(&["suspend", "reboot"])),
        ];
        if flag {
            entries.push(("favoritesPortedToKAstats", sc("true")));
        }
        cfg(entries)
    }

    /// Kickoff widget ids are `panel + 3000`.
    fn with_kickoff(mut r: Report, icons: &[(u32, i32, &str, bool)]) -> Report {
        for (panel, screen, icon, flag) in icons {
            let c = kickoff(icon, *flag);
            r.results
                .push(result(*panel, *screen, KICK, Some(panel + 3000), Some(&c)));
        }
        r
    }

    #[test]
    fn a_launcher_icon_change_on_a_secondary_panel_becomes_the_source() {
        let r = with_kickoff(
            three(&BASE_L, &BASE_L, &BASE_L),
            &[
                (179, 0, "start", true),
                (104, 1, "steam", false),
                (79, 2, "start", true),
            ],
        );
        let mut env = Env::new(r).agreed(&BASE_L, &BASE_T, &[179, 104, 79]);
        env.snap.set_entry(
            KICK,
            serde_json::to_value(kickoff("start", true)).expect("serialises"),
            vec![3179, 3104, 3079],
        );
        let plan = env.run();
        let tp = of(&plan, KICK);
        assert_eq!(tp.reason, Reason::SingleSource);
        assert_eq!(sync_of(tp).source, Source::Panel(104));
        let sync = sync_of(tp);
        assert_eq!(sync.targets, vec![3179, 3079]);
        assert_eq!(sync.desired.canon(), kickoff("steam", false).canon());
        assert_eq!(key_name(KICK), "Starter");
        // the other types did not change
        assert_eq!(of(&plan, TASKS).action, Action::Nothing);
    }

    #[test]
    fn the_launcher_migration_flag_alone_is_no_change() {
        let r = with_kickoff(
            three(&BASE_L, &BASE_L, &BASE_L),
            &[
                (179, 0, "start", true),
                (104, 1, "start", false),
                (79, 2, "start", false),
            ],
        );
        let mut env = Env::new(r).agreed(&BASE_L, &BASE_T, &[179, 104, 79]);
        env.snap.set_entry(
            KICK,
            serde_json::to_value(kickoff("start", true)).expect("serialises"),
            vec![3179, 3104, 3079],
        );
        let tp = of(&env.run(), KICK).clone();
        assert_eq!(tp.action, Action::Nothing);
        assert_eq!(tp.reason, Reason::InSync);
    }

    // ---- several instances of one type (systemmonitor) ----

    const SM: &str = "org.kde.plasma.systemmonitor";

    fn sm_key(n: u32) -> String {
        format!("{SM}#{n}")
    }

    fn sm_cfg(title: &str) -> Config {
        cfg(vec![("Appearance|title", sc(title))])
    }

    /// Widget id of instance `n` of the systemmonitor on `panel`.
    fn smw(panel: u32, n: u32) -> u32 {
        4000 + panel * 10 + n
    }

    /// The three systemmonitor widgets (CPU, GPU, RAM) of every panel; `titles` is (panel,
    /// screen, titles of instance 0, 1, 2); `None` leaves the instance out.
    fn sm_report(panels: &[(u32, i32, [Option<&str>; 3])]) -> Report {
        let mut results = Vec::new();
        for (panel, screen, titles) in panels {
            for (n, title) in (0u32..).zip(titles) {
                if let Some(title) = title {
                    results.push(result(
                        *panel,
                        *screen,
                        &sm_key(n),
                        Some(smw(*panel, n)),
                        Some(&sm_cfg(title)),
                    ));
                }
            }
        }
        let mut r = report(&[]);
        r.results = results;
        r
    }

    const CPU_GPU_RAM: [Option<&str>; 3] = [Some("CPU"), Some("GPU"), Some("RAM")];

    fn sm_snapshot(env: &mut Env, titles: [&str; 3], panels: &[u32]) {
        for (n, title) in (0u32..).zip(titles) {
            let members = panels.iter().map(|p| smw(*p, n)).collect();
            env.snap.set_entry(
                &sm_key(n),
                serde_json::to_value(sm_cfg(title)).expect("serialises"),
                members,
            );
        }
    }

    #[test]
    fn instances_of_a_type_are_planned_per_ordinal_and_never_forced_equal() {
        let r = sm_report(&[
            (179, 0, CPU_GPU_RAM),
            (104, 1, CPU_GPU_RAM),
            (79, 2, CPU_GPU_RAM),
        ]);
        let mut env = Env::new(r);
        sm_snapshot(&mut env, ["CPU", "GPU", "RAM"], &ALL);
        let plan = env.run();
        assert_eq!(plan.types.len(), 3);
        for n in 0..3 {
            let tp = of(&plan, &sm_key(n));
            assert_eq!(tp.action, Action::Nothing);
            assert_eq!(tp.reason, Reason::InSync);
            assert!(tp.new_snapshot.is_none(), "instance {n}: nothing to store");
        }
    }

    #[test]
    fn first_start_adopts_each_instance_on_its_own() {
        // no snapshot: the three master instances differ, the others match them by ordinal
        let r = sm_report(&[
            (179, 0, CPU_GPU_RAM),
            (104, 1, CPU_GPU_RAM),
            (79, 2, CPU_GPU_RAM),
        ]);
        let plan = Env::new(r).run();
        for (n, title) in (0u32..).zip(["CPU", "GPU", "RAM"]) {
            let tp = of(&plan, &sm_key(n));
            assert_eq!(tp.action, Action::Nothing);
            assert_eq!(tp.reason, Reason::Adopted);
            let snap = tp.new_snapshot.as_ref().expect("adopted");
            assert_eq!(snap.canonical.canon(), sm_cfg(title).canon());
            assert_eq!(snap.members, vec![smw(79, n), smw(104, n), smw(179, n)]);
        }
    }

    #[test]
    fn first_start_with_differing_panels_lets_the_primary_win_per_instance() {
        let r = sm_report(&[
            (179, 0, CPU_GPU_RAM),
            (104, 1, [Some("a"), Some("GPU"), Some("c")]),
        ]);
        let plan = Env::new(r).run();
        for (n, title, writes) in [(0, "CPU", true), (1, "GPU", false), (2, "RAM", true)] {
            let tp = of(&plan, &sm_key(n));
            assert_eq!(
                tp.reason,
                if writes {
                    Reason::Bootstrap
                } else {
                    Reason::Adopted
                }
            );
            if writes {
                let sync = sync_of(tp);
                assert_eq!(sync.source, Source::Panel(179));
                assert_eq!(
                    sync.targets,
                    vec![smw(104, n)],
                    "only the same ordinal is written"
                );
                assert_eq!(sync.desired.canon(), sm_cfg(title).canon());
            }
        }
    }

    #[test]
    fn a_change_on_instance_1_of_one_panel_reaches_only_instance_1_elsewhere() {
        let r = sm_report(&[
            (179, 0, CPU_GPU_RAM),
            (104, 1, [Some("CPU"), Some("GPU 2"), Some("RAM")]),
            (79, 2, CPU_GPU_RAM),
        ]);
        let mut env = Env::new(r);
        sm_snapshot(&mut env, ["CPU", "GPU", "RAM"], &ALL);
        let plan = env.run();
        let tp = of(&plan, &sm_key(1));
        assert_eq!(tp.reason, Reason::SingleSource);
        let sync = sync_of(tp);
        assert_eq!(sync.source, Source::Panel(104));
        assert_eq!(sync.targets, vec![smw(179, 1), smw(79, 1)]);
        assert_eq!(sync.target_panels, vec![179, 79]);
        assert_eq!(sync.desired.canon(), sm_cfg("GPU 2").canon());
        // the CAS guard covers the source and the targets of this instance only
        let guarded: Vec<u32> = sync.expect.keys().copied().collect();
        assert_eq!(guarded, vec![smw(79, 1), smw(104, 1), smw(179, 1)]);
        for n in [0, 2] {
            assert_eq!(of(&plan, &sm_key(n)).action, Action::Nothing);
        }
    }

    #[test]
    fn changes_on_different_instances_of_different_panels_both_survive() {
        let r = sm_report(&[
            (179, 0, [Some("CPU 2"), Some("GPU"), Some("RAM")]),
            (104, 1, [Some("CPU"), Some("GPU"), Some("RAM 2")]),
            (79, 2, CPU_GPU_RAM),
        ]);
        let mut env = Env::new(r);
        sm_snapshot(&mut env, ["CPU", "GPU", "RAM"], &ALL);
        let plan = env.run();
        assert_eq!(sync_of(of(&plan, &sm_key(0))).source, Source::Panel(179));
        assert_eq!(sync_of(of(&plan, &sm_key(2))).source, Source::Panel(104));
        assert_eq!(of(&plan, &sm_key(1)).action, Action::Nothing);
    }

    #[test]
    fn a_key_on_only_one_panel_is_adopted_and_writes_nothing() {
        // the other panels lack the instances (adding widgets is a later task)
        let r = sm_report(&[
            (179, 0, CPU_GPU_RAM),
            (104, 1, [None, None, None]),
            (79, 2, [None, None, None]),
        ]);
        let plan = Env::new(r.clone()).run();
        assert_eq!(plan.types.len(), 3);
        for n in 0..3 {
            let tp = of(&plan, &sm_key(n));
            assert_eq!(tp.action, Action::Nothing);
            assert_eq!(
                tp.new_snapshot.as_ref().expect("adopted").members,
                vec![smw(179, n)]
            );
        }
        // and with the instances stored, a later run changes nothing
        let mut env = Env::new(r);
        sm_snapshot(&mut env, ["CPU", "GPU", "RAM"], &[179]);
        let plan = env.run();
        assert!(
            plan.types
                .iter()
                .all(|t| t.action == Action::Nothing && t.new_snapshot.is_none())
        );
    }

    #[test]
    fn a_missing_instance_does_not_take_part() {
        let mut r = sm_report(&[
            (179, 0, CPU_GPU_RAM),
            (104, 1, [Some("CPU"), Some("GPU"), None]),
        ]);
        r.results.push(result(104, 1, &sm_key(2), None, None));
        let mut env = Env::new(r);
        sm_snapshot(&mut env, ["CPU", "GPU", "RAM"], &[179, 104]);
        let plan = env.run();
        assert!(plan.types.iter().all(|t| t.action == Action::Nothing));
        assert_eq!(
            of(&plan, &sm_key(2))
                .new_snapshot
                .as_ref()
                .expect("members")
                .members,
            vec![smw(179, 2)]
        );
    }

    #[test]
    fn key_names_number_the_instances() {
        assert_eq!(key_name(&sm_key(0)), "Systemmonitor 1");
        assert_eq!(key_name(&sm_key(2)), "Systemmonitor 3");
        assert_eq!(key_name(TASKS), "Taskleiste");
        assert_eq!(key_name("org.kde.plasma.icontasks#1"), "Taskleiste 2");
        assert_eq!(key_name("org.kde.plasma.systemtray"), "Systemtray");
    }
}
