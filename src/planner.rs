//! Pure sync planner: decides, per widget type, what every participant should look like and
//! which widgets must be written. No I/O; the caller reads the status, runs the plan through
//! `sync.js` and commits the snapshot afterwards. See `docs/multi-source.md`.

// Not covered by tests yet; remove once the logic is complete.
#![cfg_attr(test, allow(dead_code))]

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::time::{Duration, Instant};

use crate::config::{Canon, Config, Entry, Value};
use crate::plasma::{Primary, Report, Status, WidgetResult};
use crate::snapshot::Snapshot;

/// How long after our own write a widget is not trusted as a source (echo of the write).
pub const SETTLE: Duration = Duration::from_secs(3);

/// Which panel(s) may be the source of a change.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceMode {
    /// A change on any panel is propagated (last change wins, see the snapshot).
    Any,
    /// Only the primary panel is the source (legacy behaviour).
    Primary,
}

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

/// The writes to perform for one widget type.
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
    pub widget_type: String,
    pub action: Action,
    pub new_snapshot: Option<NewSnapshot>,
    /// German hint for the user about overridden changes.
    pub notice: Option<String>,
    pub reason: Reason,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    pub types: Vec<TypePlan>,
    /// The snapshot was pending and is being recovered from; the caller clears the flag once
    /// the plan is applied and verified.
    pub pending_recovery: bool,
}

/// One widget of the type that takes part in the sync.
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
    let mut by_type: BTreeMap<&str, Vec<Part<'_>>> = BTreeMap::new();
    for w in &input.report.results {
        if let Some(part) = Part::from_result(w) {
            by_type
                .entry(w.widget_type.as_str())
                .or_default()
                .push(part);
        }
    }
    let types = by_type
        .into_iter()
        .map(|(t, mut parts)| {
            parts.sort_by_key(Part::order_key);
            plan_type(&ctx, t, &parts)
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

fn display_name(widget_type: &str) -> &str {
    match widget_type {
        "org.kde.plasma.icontasks" | "org.kde.plasma.taskmanager" => "Taskleiste",
        "org.kde.plasma.systemtray" => "Systemtray",
        other => other,
    }
}

/// Completes a plan once the desired config is known: selects the targets, the CAS guard
/// and the snapshot update.
#[allow(clippy::too_many_arguments)]
fn finish(
    ctx: &Ctx<'_>,
    widget_type: &str,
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

    let stored = ctx.input.snapshot.type_entry(widget_type);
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
            widget_type: widget_type.to_string(),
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
        widget_type: widget_type.to_string(),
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
                widget_type: t.to_string(),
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
    let entry = ctx.input.snapshot.type_entry(t);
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
fn conflict_notice(widget_type: &str, conflicts: &[Conflict]) -> Option<String> {
    let name = display_name(widget_type);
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
        None => unreachable_empty(t),
    }
}

/// `parts` is never empty (a type only exists because it has a participant), but avoid a panic.
fn unreachable_empty(t: &str) -> TypePlan {
    TypePlan {
        widget_type: t.to_string(),
        action: Action::Nothing,
        new_snapshot: None,
        notice: None,
        reason: Reason::InSync,
    }
}
