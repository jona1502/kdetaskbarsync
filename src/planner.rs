//! Pure sync planner: decides, per logical widget key `type#n` (widget plugin id plus instance
//! ordinal on its panel), what every participant should look like and which widgets must be written.
//! Instances of one type are matched by ordinal across panels and never compared with each other. No I/O; the caller reads the status, runs the plan through
//! `sync.js` and commits the snapshot afterwards. See `docs/multi-source.md`.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::time::{Duration, Instant};

use crate::config::{Canon, Config, Entry, Value};
use crate::plasma::{Primary, Report, Status, TASKBAR_TYPES, WidgetResult, split_logical_key};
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
    /// Logical key to widget id of the widgets the primary panel had at the last completed
    /// check (`Plan::primary_seen` of that check). The proof that a widget of the primary panel
    /// was deleted rather than never there; see [`plan_removals`].
    pub primary_seen: &'a BTreeMap<String, u32>,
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

/// Widget types that are created on panels that lack them (nothing else is ever added).
pub const ADD_TYPES: [&str; 1] = [SYSTEMMONITOR];

/// What a missing instance of a logical key must look like and where its position is modelled.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AddModel {
    /// The config the new widget gets (the desired config of the key).
    pub desired: Config,
    /// The panel whose layout is the model: the planner's source panel if the key has one,
    /// else the primary panel, else the lowest (screen, panel) that has the instance.
    pub reference: u32,
}

/// One widget to create: logical key `key` is missing on `panel`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Add {
    pub panel: u32,
    /// Logical key `type#instance`.
    pub key: String,
    pub widget_type: String,
    pub instance: u32,
    pub reference: u32,
    pub desired: Config,
}

/// A widget the sync created that has to go: its counterpart on the primary panel was deleted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Remove {
    pub panel: u32,
    pub widget: u32,
    /// Logical key `type#instance` the widget has on its panel now.
    pub key: String,
}

/// A copy that stays although its counterpart on the primary panel was deleted: the sync did
/// not create it, so it is the user's.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Kept {
    pub panel: u32,
    pub widget: u32,
    pub key: String,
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
    /// Set for the keys of [`ADD_TYPES`]: how a missing instance of the key is created.
    pub model: Option<AddModel>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    /// One plan per logical key found in the report.
    pub types: Vec<TypePlan>,
    /// Widgets to create, ordered by (screen, panel, type, instance): ascending instances per
    /// panel and type, without gaps. Only panels with a task manager on a screen other than
    /// the primary panel get widgets; only the types of [`ADD_TYPES`] are ever listed.
    pub adds: Vec<Add>,
    /// Copies the sync created that follow a deletion on the primary panel, ordered by
    /// (panel, instance). See [`plan_removals`] for the rules; only the types of [`ADD_TYPES`].
    pub removes: Vec<Remove>,
    /// Copies of such a deletion that are not removed because the sync did not create them.
    pub kept: Vec<Kept>,
    /// What the primary panel looks like after this check, to be passed as
    /// [`Input::primary_seen`] to the next one (the caller adopts it when it has acted on this
    /// plan). While removals are planned the proof is kept as it is.
    pub primary_seen: BTreeMap<String, u32>,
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
    /// Keys whose desired config is the primary panel's: the types that lost an instance there
    /// (see [`plan_removals`]), because the instances behind the deleted one moved up.
    primary_wins: BTreeSet<String>,
}

/// Decides what to do for every widget type found in the report.
pub fn decide(input: &Input<'_>) -> Plan {
    let primary = input
        .report
        .primary
        .as_ref()
        .map(|Primary { panel, .. }| *panel);
    let mut ctx = Ctx {
        input,
        primary,
        primary_wins: BTreeSet::new(),
    };
    let removal = plan_removals(&ctx);
    ctx.primary_wins = removal.primary_wins;
    let mut by_key: BTreeMap<String, Vec<Part<'_>>> = BTreeMap::new();
    for w in &input.report.results {
        if let Some(part) = Part::from_result(w) {
            by_key.entry(w.logical_key()).or_default().push(part);
        }
    }
    let types: Vec<TypePlan> = by_key
        .into_iter()
        .map(|(key, mut parts)| {
            parts.sort_by_key(Part::order_key);
            plan_type(&ctx, &key, &parts)
        })
        .collect();
    let pending_recovery = input.mode == SourceMode::Any && input.snapshot.pending();
    let mut adds = plan_adds(&ctx, &types);
    // never create and remove widgets of one type in the same cycle: the ordinals are in motion
    adds.retain(|a| {
        !removal
            .removes
            .iter()
            .any(|r| split_logical_key(&r.key).0 == a.widget_type)
    });
    Plan {
        types,
        adds,
        removes: removal.removes,
        kept: removal.kept,
        primary_seen: removal.primary_seen,
        pending_recovery,
    }
}

/// What the primary panel looks like in `report`: logical key to widget id of every widget on
/// it that was read.
pub fn primary_widgets(report: &Report) -> BTreeMap<String, u32> {
    let Some(Primary { panel, .. }) = &report.primary else {
        return BTreeMap::new();
    };
    report
        .results
        .iter()
        .filter(|w| w.panel == *panel && w.screen >= 0 && w.status != Status::Error)
        .filter_map(|w| Some((w.logical_key(), w.widget?)))
        .collect()
}

/// True if nothing in `report` says that `panel` could not be read completely: no widget result
/// with an error and no script error that names the panel.
fn panel_readable(report: &Report, panel: u32) -> bool {
    let named = format!("panel {panel} ");
    !report
        .results
        .iter()
        .any(|w| w.panel == panel && w.status == Status::Error)
        && !report.errors.iter().any(|e| e.starts_with(&named))
}

/// What [`plan_removals`] found.
#[derive(Default)]
struct Removal {
    removes: Vec<Remove>,
    kept: Vec<Kept>,
    primary_wins: BTreeSet<String>,
    primary_seen: BTreeMap<String, u32>,
}

/// The copies that follow a deletion on the primary panel, for the types of [`ADD_TYPES`].
///
/// Evidence of a deletion: [`Input::primary_seen`] says the primary panel had `M` instances of
/// the type (keys `type#0..M-1`, one widget id each); now it has `N` (1 <= N < M); exactly `M - N`
/// of those widget ids are gone from the whole report and the other `N` are still on the
/// primary panel (so nothing new was added there). Then on every other panel the instances
/// `N..M-1` of the type are removed, but only those whose widget id is in `created` of their
/// key in the snapshot (the sync made them); the others are returned as `kept`.
///
/// Guards, all of which must hold, else nothing is removed and the proof is kept as it is:
///  * the report has a primary panel and it was read without errors (no widget result with an
///    error, no script error naming it);
///  * the primary panel is otherwise intact: every widget of a type that is not in
///    [`ADD_TYPES`] that [`Input::primary_seen`] knew is still there, and there was at least
///    one. A primary that lost its task manager or tray too (plasmashell restarting, a panel
///    that is not loaded completely) is not trusted to say anything about the systemmonitors;
///  * `N >= 1`: a primary without any instance of the type is indistinguishable from one that
///    has not loaded its widgets yet, so the last instance is never followed;
///  * the other panel is on a screen, is not the primary, and was read without errors.
///
/// While removals are planned the type's proof (`primary_seen`) stays as it was, so a removal
/// that fails can be planned again; the types that lost an instance take the primary's config
/// for the instances that moved up (`primary_wins`).
fn plan_removals(ctx: &Ctx<'_>) -> Removal {
    let input = ctx.input;
    let prev = input.primary_seen;
    let Some(primary) = ctx.primary else {
        return Removal {
            primary_seen: prev.clone(),
            ..Removal::default()
        };
    };
    let report = input.report;
    let now = primary_widgets(report);
    let readable = panel_readable(report, primary);
    let on_primary: BTreeSet<u32> = now.values().copied().collect();
    let evidence = prev
        .iter()
        .filter(|(k, _)| !ADD_TYPES.contains(&split_logical_key(k).0))
        .map(|(_, id)| on_primary.contains(id))
        .collect::<Vec<_>>();
    let intact = readable && !evidence.is_empty() && evidence.iter().all(|present| *present);
    let anywhere: BTreeSet<u32> = report.results.iter().filter_map(|w| w.widget).collect();

    let mut out = Removal::default();
    let mut frozen: BTreeSet<String> = BTreeSet::new();
    if intact {
        for ty in ADD_TYPES {
            let proofs: BTreeMap<u32, u32> = prev
                .iter()
                .filter(|(k, _)| split_logical_key(k).0 == ty)
                .map(|(k, id)| (split_logical_key(k).1, *id))
                .collect();
            let had = u32::try_from(proofs.len()).unwrap_or(u32::MAX);
            let ids: BTreeSet<u32> = proofs.values().copied().collect();
            let have = now.keys().filter(|k| split_logical_key(k).0 == ty).count();
            let have = u32::try_from(have).unwrap_or(u32::MAX);
            let gone = proofs.values().filter(|id| !anywhere.contains(id)).count();
            let moved = proofs
                .values()
                .any(|id| anywhere.contains(id) && !on_primary.contains(id));
            let consistent = proofs.keys().copied().eq(0..had)
                && ids.len() == proofs.len()
                && !moved
                && have >= 1
                && gone >= 1
                && usize::try_from(had)
                    .is_ok_and(|h| h == usize::try_from(have).unwrap_or(0) + gone);
            if !consistent {
                continue;
            }
            // the instances that moved up follow the primary, the ones behind them are copies to remove
            out.primary_wins
                .extend((0..have).map(|n| format!("{ty}#{n}")));
            let mut found = Vec::new();
            for w in &report.results {
                let (Some(widget), Some(n)) = (w.widget, w.instance) else {
                    continue;
                };
                if w.widget_type != ty
                    || w.screen < 0
                    || Some(w.panel) == ctx.primary
                    || !(have..had).contains(&n)
                    || !panel_readable(report, w.panel)
                {
                    continue;
                }
                let key = format!("{ty}#{n}");
                let created = input
                    .snapshot
                    .entry(&key)
                    .is_some_and(|e| e.created.contains(&widget));
                found.push((w.panel, n, widget, key, created));
            }
            found.sort();
            for (panel, _, widget, key, created) in found {
                if created {
                    out.removes.push(Remove { panel, widget, key });
                } else {
                    out.kept.push(Kept { panel, widget, key });
                }
            }
            if out
                .removes
                .iter()
                .any(|r| split_logical_key(&r.key).0 == ty)
            {
                frozen.extend((0..had).map(|n| format!("{ty}#{n}")));
            }
        }
    }

    // The proof for the next check: what is there now; the ADD_TYPES entries that are not there
    // stay while the primary could not be read or looks broken (they may just be loading), and
    // while their removal is planned.
    let mut next = now.clone();
    for (key, id) in prev {
        let keep = !readable || (!intact && ADD_TYPES.contains(&split_logical_key(key).0));
        if !next.contains_key(key) && keep {
            next.insert(key.clone(), *id);
        }
    }
    for key in &frozen {
        if let Some(id) = prev.get(key) {
            next.insert(key.clone(), *id);
        }
    }
    out.primary_seen = next;
    out
}

/// The widgets to create: every logical key of [`ADD_TYPES`] that the report lists as missing
/// on a participating panel. Participating: on a screen, has a task manager, is not the
/// primary panel (a widget the user removed there is not brought back from a copy). Per panel
/// and type the ordinals must continue the widgets already there, so a gap stops the list.
fn plan_adds(ctx: &Ctx<'_>, types: &[TypePlan]) -> Vec<Add> {
    let results = &ctx.input.report.results;
    let has_taskbar: BTreeSet<u32> = results
        .iter()
        .filter(|w| w.screen >= 0 && w.widget.is_some())
        .filter(|w| TASKBAR_TYPES.contains(&w.widget_type.as_str()))
        .map(|w| w.panel)
        .collect();
    let mut missing: BTreeMap<(i32, u32, &str), BTreeSet<u32>> = BTreeMap::new();
    for w in results.iter().filter(|w| {
        w.status == Status::Missing
            && w.widget.is_none()
            && w.screen >= 0
            && Some(w.panel) != ctx.primary
            && has_taskbar.contains(&w.panel)
            && ADD_TYPES.contains(&w.widget_type.as_str())
    }) {
        if let Some(n) = w.instance {
            missing
                .entry((w.screen, w.panel, w.widget_type.as_str()))
                .or_default()
                .insert(n);
        }
    }
    let mut adds = Vec::new();
    for ((_, panel, ty), ordinals) in missing {
        let have = results
            .iter()
            .filter(|w| w.panel == panel && w.widget_type == ty && w.widget.is_some())
            .count();
        let have = u32::try_from(have).unwrap_or(u32::MAX);
        for (n, next) in ordinals.into_iter().zip(have..) {
            let key = format!("{ty}#{n}");
            let model = types
                .iter()
                .find(|tp| tp.key == key)
                .and_then(|tp| tp.model.as_ref());
            let (true, Some(model)) = (n == next, model) else {
                break;
            };
            adds.push(Add {
                panel,
                key,
                widget_type: ty.to_string(),
                instance: n,
                reference: model.reference,
                desired: model.desired.clone(),
            });
        }
    }
    adds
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
    let model = add_model(ctx, key, parts, &desired, &source);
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
            model,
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
        model,
    }
}

/// The model for creating missing instances of `key`, for the types of [`ADD_TYPES`].
fn add_model(
    ctx: &Ctx<'_>,
    key: &str,
    parts: &[Part<'_>],
    desired: &Config,
    source: &Source,
) -> Option<AddModel> {
    if !ADD_TYPES.contains(&split_logical_key(key).0) {
        return None;
    }
    let from_source = match source {
        Source::Panel(panel) => parts.iter().find(|p| p.panel == *panel),
        Source::Merged(_) | Source::Canonical => None,
    };
    let reference = from_source.or_else(|| ctx.preferred(parts))?.panel;
    Some(AddModel {
        desired: desired.clone(),
        reference,
    })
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
    if ctx.primary_wins.contains(t)
        && let Some(part) = parts.iter().find(|p| Some(p.panel) == ctx.primary)
    {
        return from_panel(ctx, t, parts, part, Reason::Primary);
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
                model: None,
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
        model: None,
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
            removed: vec![],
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
        /// `Input::primary_seen`: what the primary panel looked like at the last check.
        seen: BTreeMap<String, u32>,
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
                seen: BTreeMap::new(),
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
                primary_seen: &self.seen,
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
            primary_seen: &BTreeMap::new(),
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

    // ---- creating missing widgets (Action::Add) ----

    /// The systemmonitor world plus a task manager on the given panels; `sm` is the report of
    /// the monitors, `bars` are (panel, screen) with a task manager.
    fn with_bars(mut r: Report, bars: &[(u32, i32)]) -> Report {
        for (panel, screen) in bars {
            r.results.push(result(
                *panel,
                *screen,
                TASKS,
                Some(tw(*panel)),
                Some(&tasks(&BASE_L)),
            ));
        }
        r
    }

    fn missing(r: &mut Report, panel: u32, screen: i32, key: &str) {
        r.results.push(result(panel, screen, key, None, None));
    }

    /// Master with CPU/GPU/RAM, panels 104 (screen 1) and 79 (screen 2) with a task manager and
    /// no monitor; the report lists the three keys as missing there.
    fn add_world() -> Env {
        let mut r = sm_report(&[(179, 0, CPU_GPU_RAM)]);
        for (panel, screen) in [(104, 1), (79, 2)] {
            for n in 0..3 {
                missing(&mut r, panel, screen, &sm_key(n));
            }
        }
        let mut env = Env::new(with_bars(r, &[(179, 0), (104, 1), (79, 2)]));
        sm_snapshot(&mut env, ["CPU", "GPU", "RAM"], &[179]);
        env
    }

    fn add_keys(plan: &Plan) -> Vec<(u32, String)> {
        plan.adds.iter().map(|a| (a.panel, a.key.clone())).collect()
    }

    #[test]
    fn missing_whitelisted_keys_are_added_on_participating_panels_in_ascending_order() {
        let plan = add_world().run();
        let expected: Vec<(u32, String)> = [104, 79]
            .into_iter()
            .flat_map(|p| (0..3).map(move |n| (p, sm_key(n))))
            .collect();
        assert_eq!(add_keys(&plan), expected);
        for (add, n) in plan.adds.iter().zip((0..3).cycle()) {
            assert_eq!(add.instance, n);
            assert_eq!(add.widget_type, SM);
            assert_eq!(add.reference, 179, "the primary panel is the model");
            assert_eq!(
                add.desired.canon(),
                sm_cfg(["CPU", "GPU", "RAM"][n as usize]).canon()
            );
        }
        // nothing to write to existing widgets: the plans themselves stay no-ops
        assert!(plan.types.iter().all(|t| t.action == Action::Nothing));
    }

    #[test]
    fn nothing_is_added_to_panels_without_a_task_manager_or_a_screen_or_to_the_primary() {
        let mut r = sm_report(&[(104, 1, CPU_GPU_RAM)]);
        // 179: primary, lacks the monitors (the user removed them there); 90: no task manager;
        // 91: not on a screen; 79: a plain taskmanager widget (the other flavour) is enough
        for (panel, screen) in [(179, 0), (90, 3), (91, -1), (79, 2)] {
            for n in 0..3 {
                missing(&mut r, panel, screen, &sm_key(n));
            }
        }
        r.results
            .push(result(90, 3, TRAY, Some(yw(90)), Some(&tray(&BASE_T))));
        let mut r = with_bars(r, &[(179, 0), (104, 1), (91, -1)]);
        let mut other = result(79, 2, TASKS, Some(tw(79)), Some(&tasks(&BASE_L)));
        other.widget_type = "org.kde.plasma.taskmanager".into();
        r.results.push(other);
        let mut env = Env::new(r);
        sm_snapshot(&mut env, ["CPU", "GPU", "RAM"], &[104]);
        let plan = env.run();
        assert_eq!(
            add_keys(&plan),
            (0..3).map(|n| (79, sm_key(n))).collect::<Vec<_>>()
        );
        assert_eq!(plan.adds[0].reference, 104, "the primary has no instance");
    }

    #[test]
    fn types_outside_the_whitelist_are_never_added() {
        let mut r = with_kickoff(three(&BASE_L, &BASE_L, &BASE_L), &[(179, 0, "start", true)]);
        missing(&mut r, 104, 1, KICK);
        missing(&mut r, 79, 2, KICK);
        missing(&mut r, 104, 1, "org.kde.plasma.icontasks#1");
        let mut env = Env::new(r).agreed(&BASE_L, &BASE_T, &[179, 104, 79]);
        env.snap.set_entry(
            KICK,
            serde_json::to_value(kickoff("start", true)).expect("serialises"),
            vec![3179],
        );
        let plan = env.run();
        assert!(plan.adds.is_empty(), "{:?}", plan.adds);
        assert!(of(&plan, KICK).model.is_none());
        assert!(of(&plan, TASKS).model.is_none());
    }

    #[test]
    fn ordinals_continue_the_widgets_already_there_without_gaps() {
        // 104 has the CPU already: GPU and RAM are added; 79 has CPU and RAM but misses a
        // widget in between, which cannot be reached by appending: nothing is added there
        let mut r = sm_report(&[
            (179, 0, CPU_GPU_RAM),
            (104, 1, [Some("CPU"), None, None]),
            (79, 2, [Some("CPU"), None, None]),
        ]);
        for n in 1..3 {
            missing(&mut r, 104, 1, &sm_key(n));
        }
        missing(&mut r, 79, 2, &sm_key(2));
        let mut env = Env::new(with_bars(r, &[(179, 0), (104, 1), (79, 2)]));
        sm_snapshot(&mut env, ["CPU", "GPU", "RAM"], &[179, 104, 79]);
        let plan = env.run();
        assert_eq!(
            add_keys(&plan),
            vec![(104, sm_key(1)), (104, sm_key(2))],
            "79 would get the ordinal 1 for the key #2"
        );
    }

    #[test]
    fn keys_without_a_plan_or_in_primary_mode_without_the_primary_are_not_added() {
        // the key has no widget anywhere: no plan, no desired config, no add
        let mut r = sm_report(&[(179, 0, [Some("CPU"), None, None])]);
        for n in 0..3 {
            missing(&mut r, 104, 1, &sm_key(n));
        }
        let mut env = Env::new(with_bars(r, &[(179, 0), (104, 1)]));
        sm_snapshot(&mut env, ["CPU", "GPU", "RAM"], &[179]);
        assert_eq!(add_keys(&env.run()), vec![(104, sm_key(0))]);
        // primary mode: a key the primary lacks has no plan either
        let mut r = sm_report(&[(104, 1, CPU_GPU_RAM)]);
        for n in 0..3 {
            missing(&mut r, 79, 2, &sm_key(n));
        }
        let mut env = Env::new(with_bars(r, &[(179, 0), (104, 1), (79, 2)]));
        env.mode = SourceMode::Primary;
        assert!(env.run().adds.is_empty());
    }

    #[test]
    fn a_changed_source_gives_the_new_widgets_its_config_and_position_model() {
        // the user edited the CPU on 104; 79 lacks all three: the new CPU gets the edited
        // config and is positioned like on 104 (the source), the others like on the primary
        let mut r = sm_report(&[
            (179, 0, CPU_GPU_RAM),
            (104, 1, [Some("CPU!"), Some("GPU"), Some("RAM")]),
        ]);
        for n in 0..3 {
            missing(&mut r, 79, 2, &sm_key(n));
        }
        let mut env = Env::new(with_bars(r, &[(179, 0), (104, 1), (79, 2)]));
        sm_snapshot(&mut env, ["CPU", "GPU", "RAM"], &[179, 104]);
        let plan = env.run();
        assert_eq!(plan.adds.len(), 3);
        let cpu = &plan.adds[0];
        assert_eq!(cpu.desired.canon(), sm_cfg("CPU!").canon());
        assert_eq!(cpu.reference, 104);
        assert_eq!(plan.adds[1].reference, 179);
        assert!(matches!(
            of(&plan, &sm_key(0)).action,
            Action::Sync(ref s) if s.source == Source::Panel(104)
        ));
    }

    // ---- removing copies that follow a deletion on the primary panel ----

    /// The monitors of a panel as (widget id, title) in layout order.
    type Mons<'a> = &'a [(u32, &'a str)];

    fn mon_report(panels: &[(u32, i32, Mons<'_>)]) -> Report {
        let mut r = report(&[]);
        for (panel, screen, mons) in panels {
            for (n, (id, title)) in (0u32..).zip(*mons) {
                let c = sm_cfg(title);
                r.results
                    .push(result(*panel, *screen, &sm_key(n), Some(*id), Some(&c)));
            }
        }
        let bars: Vec<(u32, i32)> = panels.iter().map(|(p, s, _)| (*p, *s)).collect();
        with_bars(r, &bars)
    }

    const COPIES_104: Mons<'static> = &[(20, "CPU"), (21, "GPU"), (22, "RAM")];
    const COPIES_79: Mons<'static> = &[(30, "CPU"), (31, "GPU"), (32, "RAM")];
    const PRIMARY_NOW: Mons<'static> = &[(10, "CPU"), (12, "RAM")];
    const ALL_COPIES: [u32; 6] = [20, 21, 22, 30, 31, 32];

    /// The world the user deleted the GPU (11) from: the snapshot knows CPU/GPU/RAM on the
    /// primary (10, 11, 12) and the copies 20..22 on 104 and 30..32 on 79, of which `created`
    /// were made by the sync; the proof says the primary had all three; `now` is what the
    /// primary has now.
    fn rm_env(now: Mons<'_>, c104: Mons<'_>, c79: Mons<'_>, created: &[u32]) -> Env {
        let mut env = Env::new(mon_report(&[(179, 0, now), (104, 1, c104), (79, 2, c79)]));
        let old = [
            ("CPU", [10, 20, 30]),
            ("GPU", [11, 21, 31]),
            ("RAM", [12, 22, 32]),
        ];
        for (n, (title, members)) in (0u32..).zip(old) {
            let key = sm_key(n);
            let value = serde_json::to_value(sm_cfg(title)).expect("serialises");
            env.snap.set_entry(&key, value, members.to_vec());
            let made: Vec<u32> = members
                .into_iter()
                .filter(|id| created.contains(id))
                .collect();
            assert!(env.snap.record_created(&key, &made));
        }
        env.seen = BTreeMap::from([
            (sm_key(0), 10),
            (sm_key(1), 11),
            (sm_key(2), 12),
            (TASKS.to_string(), tw(179)),
        ]);
        env
    }

    fn removed(plan: &Plan) -> Vec<(u32, u32, String)> {
        plan.removes
            .iter()
            .map(|r| (r.panel, r.widget, r.key.clone()))
            .collect()
    }

    #[test]
    fn deleting_a_widget_on_the_primary_removes_the_created_copies_behind_the_new_end() {
        // GPU (11) deleted: RAM (12) is the primary's instance 1 now
        for mode in [SourceMode::Any, SourceMode::Primary] {
            let mut env = rm_env(PRIMARY_NOW, COPIES_104, COPIES_79, &ALL_COPIES);
            env.mode = mode;
            let plan = env.run();
            assert_eq!(
                removed(&plan),
                vec![(79, 32, sm_key(2)), (104, 22, sm_key(2))],
                "{mode:?}: instance 2 on both panels"
            );
            assert!(plan.kept.is_empty());
            // the instance that moved up takes the primary's config, not the other way round
            let tp = of(&plan, &sm_key(1));
            assert_eq!(tp.reason, Reason::Primary);
            let sync = sync_of(tp);
            assert_eq!(sync.source, Source::Panel(179));
            assert_eq!(sync.targets, vec![21, 31]);
            assert_eq!(sync.desired.canon(), sm_cfg("RAM").canon());
            assert_eq!(of(&plan, &sm_key(0)).action, Action::Nothing);
            // the proof stays as it was until the removal is verified
            assert_eq!(plan.primary_seen, env.seen);
            assert!(plan.adds.is_empty());
        }
    }

    #[test]
    fn deleting_the_last_of_three_removes_only_the_third_instance() {
        let mut env = rm_env(
            &[(10, "CPU"), (11, "GPU")],
            COPIES_104,
            COPIES_79,
            &ALL_COPIES,
        );
        let plan = env.run();
        assert_eq!(
            removed(&plan),
            vec![(79, 32, sm_key(2)), (104, 22, sm_key(2))]
        );
        // nothing moved: no instance changes its config
        assert_eq!(of(&plan, &sm_key(1)).action, Action::Nothing);
        env.report.results.retain(|w| w.panel != 79);
        assert_eq!(removed(&env.run()), vec![(104, 22, sm_key(2))]);
    }

    #[test]
    fn two_deletions_remove_two_instances_per_panel() {
        let plan = rm_env(&[(10, "CPU")], COPIES_104, COPIES_79, &ALL_COPIES).run();
        assert_eq!(
            removed(&plan),
            vec![
                (79, 31, sm_key(1)),
                (79, 32, sm_key(2)),
                (104, 21, sm_key(1)),
                (104, 22, sm_key(2)),
            ]
        );
    }

    #[test]
    fn only_widgets_the_sync_created_are_removed_the_rest_is_kept() {
        // 32 is the user's own widget on 79: it stays and is reported
        let created = [20, 21, 22, 30, 31];
        let plan = rm_env(PRIMARY_NOW, COPIES_104, COPIES_79, &created).run();
        assert_eq!(removed(&plan), vec![(104, 22, sm_key(2))]);
        let kept: Vec<(u32, u32, String)> = plan
            .kept
            .iter()
            .map(|k| (k.panel, k.widget, k.key.clone()))
            .collect();
        assert_eq!(kept, vec![(79, 32, sm_key(2))]);
        // a widget that is created for another key does not count for this one
        let plan = rm_env(PRIMARY_NOW, COPIES_104, COPIES_79, &[20, 21, 31, 30, 32]).run();
        assert_eq!(removed(&plan), vec![(79, 32, sm_key(2))]);
        assert_eq!(plan.kept.len(), 1);
        // nothing created at all: nothing removed, both reported, and the proof is used up
        let plan = rm_env(PRIMARY_NOW, COPIES_104, COPIES_79, &[]).run();
        assert!(plan.removes.is_empty());
        assert_eq!(plan.kept.len(), 2);
        assert_eq!(
            plan.primary_seen.get(&sm_key(1)),
            Some(&12),
            "the primary's own view replaces the proof"
        );
        assert_eq!(plan.primary_seen.get(&sm_key(2)), None);
        // the instance that moved up still follows the primary
        assert_eq!(of(&plan, &sm_key(1)).reason, Reason::Primary);
    }

    #[test]
    fn a_deletion_on_a_secondary_panel_removes_nothing_elsewhere() {
        // 104 lost its RAM (22), the primary still has all three
        let mut env = rm_env(
            &[(10, "CPU"), (11, "GPU"), (12, "RAM")],
            &COPIES_104[..2],
            COPIES_79,
            &ALL_COPIES,
        );
        missing(&mut env.report, 104, 1, &sm_key(2));
        let plan = env.run();
        assert!(plan.removes.is_empty() && plan.kept.is_empty());
        assert_eq!(
            add_keys(&plan),
            vec![(104, sm_key(2))],
            "the existing re-add is unchanged"
        );
        assert_eq!(of(&plan, &sm_key(2)).reason, Reason::InSync);
    }

    #[test]
    fn nothing_is_removed_when_the_primary_looks_empty_or_broken() {
        type Spoil = fn(&mut Env);
        let broken: [(&str, Spoil); 6] = [
            // no monitor at all: the same as a panel that has not loaded yet
            ("zero instances", |e| {
                e.report
                    .results
                    .retain(|w| !(w.panel == 179 && w.widget_type == SM));
            }),
            // the task manager is gone too
            ("no taskbar", |e| {
                e.report
                    .results
                    .retain(|w| !(w.panel == 179 && w.widget_type.ends_with("icontasks")));
            }),
            ("widget error", |e| {
                if let Some(w) = e.report.results.iter_mut().find(|w| w.widget == Some(12)) {
                    w.status = Status::Error;
                }
            }),
            ("script error", |e| {
                e.report.errors.push("panel 179 widget 12: boom".into());
            }),
            ("no primary", |e| e.report.primary = None),
            ("no proof", |e| e.seen.clear()),
        ];
        for (what, spoil) in broken {
            let mut env = rm_env(PRIMARY_NOW, COPIES_104, COPIES_79, &ALL_COPIES);
            spoil(&mut env);
            let plan = env.run();
            assert!(plan.removes.is_empty(), "{what}: {:?}", plan.removes);
            assert!(plan.kept.is_empty(), "{what}");
            if what != "no proof" {
                // the proof of the monitors survives a look at a panel that cannot be trusted
                let kept_proof = plan.primary_seen.get(&sm_key(2)) == Some(&12);
                assert_eq!(kept_proof, what != "zero instances", "{what}");
            }
        }
    }

    #[test]
    fn a_panel_with_errors_is_left_alone_while_the_others_follow() {
        let mut env = rm_env(PRIMARY_NOW, COPIES_104, COPIES_79, &ALL_COPIES);
        env.report.errors.push("panel 79 widget 31: boom".into());
        assert_eq!(removed(&env.run()), vec![(104, 22, sm_key(2))]);
        let mut env = rm_env(PRIMARY_NOW, COPIES_104, COPIES_79, &ALL_COPIES);
        if let Some(w) = env.report.results.iter_mut().find(|w| w.widget == Some(21)) {
            w.status = Status::Error;
        }
        assert_eq!(removed(&env.run()), vec![(79, 32, sm_key(2))]);
    }

    #[test]
    fn a_new_widget_on_the_primary_or_an_id_that_moved_is_no_deletion() {
        // GPU deleted and another monitor added in the meantime: the counts do not add up
        let plan = rm_env(
            &[(10, "CPU"), (12, "RAM"), (13, "NEW")],
            COPIES_104,
            COPIES_79,
            &ALL_COPIES,
        )
        .run();
        assert!(plan.removes.is_empty());
        assert_eq!(
            plan.primary_seen.get(&sm_key(2)),
            Some(&13),
            "the proof follows the primary again"
        );
        // a proof id that is on another panel now is not a deletion either
        let mut env = rm_env(PRIMARY_NOW, COPIES_104, COPIES_79, &ALL_COPIES);
        env.seen.insert(sm_key(1), 21);
        assert!(env.run().removes.is_empty());
        // a proof with a gap in the ordinals is not trusted
        let mut env = rm_env(PRIMARY_NOW, COPIES_104, COPIES_79, &ALL_COPIES);
        env.seen.remove(&sm_key(1));
        assert!(env.run().removes.is_empty());
    }

    #[test]
    fn only_the_whitelisted_types_are_followed() {
        // the same deletion for the task manager: nothing is removed
        let mut env = rm_env(PRIMARY_NOW, COPIES_104, COPIES_79, &ALL_COPIES);
        env.seen.insert("org.kde.plasma.icontasks#1".into(), 999);
        env.snap.set_entry(
            "org.kde.plasma.icontasks#1",
            serde_json::json!({}),
            vec![999],
        );
        let plan = env.run();
        assert!(
            plan.removes
                .iter()
                .all(|r| split_logical_key(&r.key).0 == SM)
        );
    }

    #[test]
    fn removes_and_adds_never_share_a_cycle() {
        let with_empty_panel = |env: &mut Env| {
            for n in 0..3 {
                missing(&mut env.report, 91, 3, &sm_key(n));
            }
            env.report
                .results
                .push(result(91, 3, TASKS, Some(tw(91)), Some(&tasks(&BASE_L))));
        };
        let mut env = rm_env(
            &[(10, "CPU"), (11, "GPU"), (12, "RAM")],
            COPIES_104,
            COPIES_79,
            &ALL_COPIES,
        );
        with_empty_panel(&mut env);
        let plan = env.run();
        assert_eq!(
            plan.adds.len(),
            3,
            "without a deletion the new panel gets its widgets"
        );
        let mut env = rm_env(PRIMARY_NOW, COPIES_104, COPIES_79, &ALL_COPIES);
        with_empty_panel(&mut env);
        let plan = env.run();
        assert!(!plan.removes.is_empty());
        assert!(plan.adds.is_empty(), "{:?}", plan.adds);
    }

    #[test]
    fn the_cycle_after_a_verified_removal_is_a_no_op() {
        // after: 2 monitors everywhere, the snapshot forgot the key #2 and stores RAM as #1
        let mut r = mon_report(&[
            (179, 0, PRIMARY_NOW),
            (104, 1, &[(20, "CPU"), (21, "RAM")]),
            (79, 2, &[(30, "CPU"), (31, "RAM")]),
        ]);
        r.primary = Some(Primary {
            panel: 179,
            screen: 0,
        });
        let mut env = Env::new(r);
        for (n, (title, members)) in (0u32..).zip([("CPU", [10, 20, 30]), ("RAM", [12, 21, 31])]) {
            let value = serde_json::to_value(sm_cfg(title)).expect("serialises");
            env.snap.set_entry(&sm_key(n), value, members.to_vec());
            assert!(env.snap.record_created(&sm_key(n), &members[1..]));
        }
        env.seen = primary_widgets(&env.report);
        let plan = env.run();
        assert!(plan.removes.is_empty() && plan.kept.is_empty() && plan.adds.is_empty());
        for n in 0..2 {
            let tp = of(&plan, &sm_key(n));
            assert_eq!(tp.action, Action::Nothing);
            assert!(tp.new_snapshot.is_none(), "key {n}");
        }
        assert_eq!(plan.primary_seen, env.seen);
    }

    #[test]
    fn the_primary_view_lists_readable_widgets_by_key() {
        let mut env = rm_env(PRIMARY_NOW, COPIES_104, COPIES_79, &ALL_COPIES);
        assert_eq!(
            primary_widgets(&env.report),
            BTreeMap::from([
                (sm_key(0), 10),
                (sm_key(1), 12),
                (TASKS.to_string(), tw(179))
            ])
        );
        env.report.primary = None;
        assert!(primary_widgets(&env.report).is_empty());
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
