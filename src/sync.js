// kdetaskbarsync: status / sync of widget [General] config between Plasma panels.
// Embedded via include_str! by the Rust app; the caller prepends literal lines (all but MODE optional):
//   var MODE = "status";  or  "sync";  or  "fp";   ("fp": lean read-only mode, only the fingerprint of every participant widget, for polling)
//   var DESIRED = { "<widget plugin id>#<n>": { keys: [..], vals: { k: { list, set, v } } }, ... };   what every participant must look like
//     Keys are logical keys "type#n" (n = instance ordinal of the widget among those of its type on a panel, see instanceOrdinals): a widget
//     is compared with DESIRED["type#<its ordinal>"]. Only for backward compatibility a bare "type" key is the fallback for every instance
//     of the type that has no "type#n" entry of its own (callers that know the ordinals never rely on it).
//   var EXPECT  = { "<widget id>": "<fp>" };   compare-and-swap: a widget whose current fp differs is not written, result has stale: true
//   var TARGETS = [ <panel id>, ... ];         writes are restricted to these panels (others are only read)
//   var WATCH_NESTED = true;                   also watch the NESTED_TYPES (default false: they are neither read nor compared nor written)
//   var ADD = [ { panel, type, instance, key, from } ];   MODE "sync" only: create these widgets BEFORE the normal per-widget writes (see addWidgets).
//     key = "type#instance" must be in DESIRED (the new widget gets that config); type must be one of ADD_TYPES; panel must be on a screen >= 0, have
//     a task manager and (if TARGETS is given) be targeted; instance must equal the number of widgets of the type the panel has (ordinals stay
//     consecutive, so the caller lists the instances of a panel in ascending order). `from` is the panel whose layout is the model: the widget
//     directly before the instance there (type + instance) is looked up on the target and the new widget is put right behind it.
//     Result: "added": [ { panel, key, widget, index, positioned, repairedKeys?, verifiedInSync, error? } ] (one per entry, in order).
//   var REMOVE = [ { panel, widget, key } ];   MODE "sync" only: remove these widgets FIRST (before ADD and before the per-widget writes, so that
//     nothing is created or written next to a widget that is about to vanish; the removed widgets are then left out of the rest of the run, even
//     if plasmashell still lists them). key = "type#instance" names the widget's logical key: the widget must be on that panel, be of that type
//     (one of ADD_TYPES, nothing else is ever removed) and have exactly that instance ordinal (ordinals are read once before the first removal).
//     The panel must be on a screen > 0 (a panel on screen 0 is the primary: never touched, whatever the caller says) and, if TARGETS is given,
//     targeted. Result: "removed": [ { panel, widget, key, error? } ] (one per entry, in order). The layout is NOT verified here: right after
//     remove() AppletOrder is stale (docs/systemmonitor-findings.md), the caller looks again in a later call.
// Without DESIRED (legacy): the first screen-0 panel with a watched widget is the master; only panels on screens > 0 are compared/written.
// Legacy compares per type (the first widget of a type is the baseline of all of them), which would equalise several instances, so the
// NESTED_TYPES are skipped in legacy mode even with WATCH_NESTED.
// With DESIRED: statuses are relative to DESIRED (widgets without an entry: "no_baseline"); every widget of the watched types on every panel
// with screen >= 0 (including screen 0) is a participant and is written when its canonical form (see canonOf) differs. A logical key of DESIRED
// that has no widget with that ordinal on a panel is reported there as "missing" (with its "instance"); nothing is written for it.
// Pure reorders of "launchers" (same entries, other order) are applied live in "sync" (see liveReorder).
// NESTED_TYPES (systemmonitor) keep their config in nested groups. They are read recursively from the applet's root group into flat keys
// "Group/Subgroup|key" (root keys: "|key"); values are always plain strings (see readNested). Written per group, see writeNested.
// Every widget result carries "instance" (ordinal among the widgets of its type on its panel, by layout position, see instanceOrdinals),
// "config" (typed [General] map), "canon" (canonical comparison form) and "fp" (fingerprint of canon).
// Prints exactly one JSON object.  Wrapped in an IIFE so nothing leaks into plasmashell's global scope.
(function () {
    var mode = (typeof MODE === "undefined") ? "status" : MODE;
    if (mode !== "status" && mode !== "sync" && mode !== "fp") throw new Error("MODE must be 'status', 'sync' or 'fp', got " + mode);
    var desired = (typeof DESIRED === "undefined") ? null : DESIRED;
    var expect = (typeof EXPECT === "undefined") ? null : EXPECT;
    var targets = (typeof TARGETS === "undefined") ? null : TARGETS;
    var adds = (typeof ADD === "undefined") ? null : ADD;
    var removes = (typeof REMOVE === "undefined") ? null : REMOVE;
    if (desired !== null && (typeof desired !== "object" || Array.isArray(desired))) throw new Error("DESIRED must be an object");
    if (expect !== null && (typeof expect !== "object" || Array.isArray(expect))) throw new Error("EXPECT must be an object");
    if (targets !== null && !Array.isArray(targets)) throw new Error("TARGETS must be an array");
    if (adds !== null && !Array.isArray(adds)) throw new Error("ADD must be an array");
    if (removes !== null && !Array.isArray(removes)) throw new Error("REMOVE must be an array");
    // Launcher (start menu button) flavours are separate types like icontasks/taskmanager: only same-type widgets are compared.
    var LAUNCHER_TYPES = ["org.kde.plasma.kickoff", "org.kde.plasma.kicker", "org.kde.plasma.kickerdash"];
    // Types whose "launchers" reorder can be applied live (see liveReorder); everything else is written plainly.
    var TASK_TYPES = ["org.kde.plasma.icontasks", "org.kde.plasma.taskmanager"];
    // Types whose config lives in nested groups (see readNested). Watched only with WATCH_NESTED: syncing them needs per-instance keys.
    var NESTED_TYPES = ["org.kde.plasma.systemmonitor"];
    // The only types that are ever created (never a type that merely has a baseline).
    var ADD_TYPES = ["org.kde.plasma.systemmonitor"];
    var watchNested = (typeof WATCH_NESTED !== "undefined") && WATCH_NESTED === true;
    var WATCHED = ["org.kde.plasma.icontasks", "org.kde.plasma.taskmanager", "org.kde.plasma.systemtray"].concat(LAUNCHER_TYPES, watchNested ? NESTED_TYPES : []);
    // Nested types: groups (at any level) and root keys that are neither compared nor written (dialog state, geometry cache, preset marker).
    var NESTED_SKIP_GROUPS = ["ConfigDialog"];
    var NESTED_SKIP_ROOT_KEYS = ["popupWidth", "popupHeight", "CurrentPreset"];
    // Nested writes are verified and repaired (writing FaceGrid/Appearance|chartFace also overwrites Appearance|chartFace).
    var NESTED_REPAIR_ROUNDS = 3;
    // Keys that are StringList in the applets' main.xml (cannot be read from disk here: schemas are compiled in).
    // Tray lists are sets (order irrelevant), launchers/blacklists keep their order.
    // systemFavorites (launcher) is the order of the power buttons.
    var ORDERED_LISTS = ["launchers", "groupingAppIdBlacklist", "groupingLauncherUrlBlacklist", "systemFavorites"];
    var SET_LISTS = ["extraItems", "hiddenItems", "shownItems", "knownItems", "disabledStatusNotifiers"];
    // Scalar keys that master lacks but target has cannot be deleted (no delete API) and writing "" to a
    // typed scalar is of unknown in-memory effect; they are reported, not written, unless this is true.
    var WRITE_EMPTY_FOR_MISSING_SCALARS = false;

    // Internal flags that are neither compared nor written (kickoff's one-time favorites migration marker).
    // Matched by key name only, like DEFAULTS: no other widget uses these keys.
    var IGNORED_KEYS = ["favoritesPortedToKAstats"];

    // List keys whose elements are launcher URLs; they are normalised for comparison (never for writing).
    var LAUNCHER_LISTS = ["launchers", "groupingLauncherUrlBlacklist"];

    // Taskmanager scalars whose default equals "key missing" (matching main.xml / what icontasks forces): a target that carries the
    // default explicitly is not different from a baseline that lacks the key. The live reorder also leaves showOnlyMinimized behind.
    var DEFAULTS = { showOnlyMinimized: "false", separateLaunchers: "true", sortingStrategy: "1" };

    function copyList(v) { var r = []; if (v === null || v === undefined) return r; for (var i = 0; i < v.length; i++) r.push(String(v[i])); return r; }
    function inArr(a, x) { return a.indexOf(x) >= 0; }
    // Flat key of a nested type ("Group/Sub|key"); no [General] key of the other types contains "|".
    // The key tables below (lists, defaults, ignored keys, launcher lists) only apply to keys that are not nested.
    function isNestedKey(k) { return k.indexOf("|") >= 0; }
    // Reader problems (e.g. unusable group names), reported once per message in the result's errors.
    var readErrors = {};
    // Ids of the widgets removed by REMOVE in this run: plasmashell may keep listing them for a moment, so every later step skips them.
    var removedIds = {};
    // The widgets of a panel without the ones this run has removed.
    function widgetsOf(p) {
        var all = p.widgets(), out = [];
        for (var i = 0; i < all.length; i++) if (!hasOwn(removedIds, String(all[i].id))) out.push(all[i]);
        return out;
    }

    // Read [General] of a widget as { keys: [..], vals: {k: {list: bool, set: bool, v: string|array}} }
    function readGeneral(w) {
        w.currentConfigGroup = ["General"];
        var keys = copyList(w.configKeys);   // lazy wrapper: copy immediately
        var res = { keys: keys, vals: {} };
        for (var i = 0; i < keys.length; i++) {
            var k = keys[i];
            var isSet = inArr(SET_LISTS, k), isOrd = inArr(ORDERED_LISTS, k);
            var s = String(w.readConfig(k));
            // heuristic for unknown keys: a comma-joined string is a list
            var isList = isSet || isOrd || s.indexOf(",") >= 0;
            if (isList) res.vals[k] = { list: true, set: isSet, v: copyList(w.readConfig(k, [])) };
            else res.vals[k] = { list: false, set: false, v: s };
        }
        return res;
    }
    // Read a nested type: the whole config tree below the applet's root group as flat keys "Group/Sub|key" (the group path joined with "/",
    // then "|", then the key name; key names may contain "/" and "|", group names neither). Values are ALWAYS plain strings
    // (String(readConfig(k)), never the list heuristic or readConfig(k, [])): the applets store JSON strings such as highPrioritySensorIds,
    // and only an untouched string round-trips bit-identically. Skipped: NESTED_SKIP_GROUPS, NESTED_SKIP_ROOT_KEYS.
    function readNested(w) {
        var res = { keys: [], vals: {} };
        function walk(path) {
            w.currentConfigGroup = path;
            var keys = copyList(w.configKeys), subs = copyList(w.configGroups), prefix = path.join("/"), i;   // lazy wrappers: copy immediately
            for (i = 0; i < keys.length; i++) {
                if (path.length === 0 && inArr(NESTED_SKIP_ROOT_KEYS, keys[i])) continue;
                var flat = prefix + "|" + keys[i];
                res.keys.push(flat);
                res.vals[flat] = { list: false, set: false, v: String(w.readConfig(keys[i])) };
            }
            for (i = 0; i < subs.length; i++) {   // the keys above are read before descending: currentConfigGroup changes
                if (inArr(NESTED_SKIP_GROUPS, subs[i])) continue;
                if (subs[i].indexOf("/") >= 0 || subs[i].indexOf("|") >= 0) {
                    readErrors["widget " + w.id + ": group name not supported, skipped: " + (prefix ? prefix + "/" : "") + subs[i]] = 1;
                    continue;
                }
                walk(path.concat([subs[i]]));
            }
        }
        walk([]);
        w.currentConfigGroup = [];
        return res;
    }
    // Reads the config of a widget the way its type needs it.
    function readWidget(w) { return inArr(NESTED_TYPES, w.type) ? readNested(w) : readGeneral(w); }

    // Canonical form of one launcher entry, used only for comparison:
    //  1. an optional activity prefix "[uuid,uuid]\n" stays, with the uuids sorted;
    //  2. a "iconData" query parameter is dropped (other parameters stay);
    //  3. file:///.../applications/.../X.desktop becomes applications:X.desktop;
    //  4. everything else (preferred://..., applications:..., ...) is kept verbatim.
    function normLauncher(s) {
        var prefix = "", body = s, m = /^\[([^\]]*)\]\n/.exec(s);
        if (m) {
            var ids = m[1] === "" ? [] : m[1].split(",");
            for (var i = 0; i < ids.length; i++) ids[i] = ids[i].replace(/^\s+|\s+$/g, "");
            ids.sort();
            prefix = "[" + ids.join(",") + "]\n";
            body = s.slice(m[0].length);
        }
        var q = body.indexOf("?");
        if (q >= 0) {
            var kept = [], parts = body.slice(q + 1).split("&");
            for (var j = 0; j < parts.length; j++) if (parts[j] !== "iconData" && parts[j].indexOf("iconData=") !== 0) kept.push(parts[j]);
            body = body.slice(0, q) + (kept.length ? "?" + kept.join("&") : "");
        }
        var f = /^file:\/\/\/(?:[\s\S]*\/)?applications\/(?:[\s\S]*\/)?([^\/]+\.desktop)$/.exec(body);
        if (f) body = "applications:" + f[1];
        return prefix + body;
    }
    // True if the entry holds exactly the known default of its key (a scalar or a one-element list).
    function isDefault(k, e) {
        if (isNestedKey(k) || !hasOwn(DEFAULTS, k)) return false;
        var a = e.list ? copyList(e.v) : [String(e.v)];
        return a.length === 1 && a[0] === DEFAULTS[k];
    }
    // Canonical value of one entry as an array of strings (empty array == empty/missing).
    // A scalar and a one-element list are equal; set-lists are sorted; ordered lists keep their order.
    function canonValue(k, e) {
        var a;
        var nested = isNestedKey(k);
        if ((!nested && inArr(IGNORED_KEYS, k)) || isDefault(k, e)) return [];
        if (e.list) a = copyList(e.v);
        else a = (e.v === "" || e.v === null || e.v === undefined) ? [] : [String(e.v)];
        if (!nested && inArr(LAUNCHER_LISTS, k)) for (var i = 0; i < a.length; i++) a[i] = normLauncher(a[i]);
        if (e.list && e.set) a.sort();
        return a;
    }
    // Canonical comparison form of a typed config: { key: [strings] }, keys sorted, empty values omitted.
    function canonOf(config) {
        var names = copyList(config.keys).sort(), out = {};
        for (var i = 0; i < names.length; i++) {
            var e = config.vals[names[i]];
            if (!e) continue;
            var a = canonValue(names[i], e);
            if (a.length) out[names[i]] = a;
        }
        return out;
    }
    // Deterministic string of a canon (keys sorted explicitly, independent of engine key ordering).
    function fpOf(canon) {
        var names = Object.keys(canon).sort(), parts = [];
        for (var i = 0; i < names.length; i++) parts.push(JSON.stringify(names[i]) + ":" + JSON.stringify(canon[names[i]]));
        return "{" + parts.join(",") + "}";
    }
    // Reads a widget and returns { config, canon, fp }.
    function fingerprint(w) { return describe(readWidget(w)); }
    function describe(config) { var c = canonOf(config); return { config: config, canon: c, fp: fpOf(c) }; }
    function annotate(r, config) { var d = describe(config); r.config = d.config; r.canon = d.canon; r.fp = d.fp; }

    function norm(e) {  // canonical string for comparison
        if (e.list) { var a = e.v.slice(); if (e.set) a.sort(); return "L:" + JSON.stringify(a); }
        return "S:" + e.v;
    }
    function isEmpty(e) { return e.list ? e.v.length === 0 : e.v === ""; }

    // Compare master vs target; returns [{key, action: "write"|"unresolved", value, list}]
    function diff(m, t) {
        var all = {}, i, out = [];
        for (i = 0; i < m.keys.length; i++) all[m.keys[i]] = 1;
        for (i = 0; i < t.keys.length; i++) all[t.keys[i]] = 1;
        var names = Object.keys(all).sort();
        for (i = 0; i < names.length; i++) {
            var k = names[i], me = m.vals[k], te = t.vals[k];
            if (!isNestedKey(k) && inArr(IGNORED_KEYS, k)) continue;
            if (me && isDefault(k, me)) me = undefined;   // a known default equals a missing key
            if (te && isDefault(k, te)) te = undefined;
            if (me) {
                var tcmp = te;
                if (!te) tcmp = { list: me.list, set: me.set, v: me.list ? [] : "" };   // missing target == empty
                if (te && te.list !== me.list) {   // type heuristic disagreement (e.g. single-element list)
                    var asList = me.list || (!isNestedKey(k) && (inArr(SET_LISTS, k) || inArr(ORDERED_LISTS, k)));
                    tcmp = asList ? { list: true, set: me.set, v: te.v === "" ? [] : (te.list ? te.v : [te.v]) } : te;
                }
                if (norm(me) !== norm(tcmp)) {
                    var ro = false;   // same members, different order (written via liveReorder, a plain write is not shown by the taskmanager)
                    if (me.list && tcmp.list && !me.set && me.v.length === tcmp.v.length)
                        ro = JSON.stringify(me.v.slice().sort()) === JSON.stringify(tcmp.v.slice().sort());
                    out.push({ key: k, action: "write", list: me.list, value: me.v, reorderOnly: ro });
                }
            } else if (te && !isEmpty(te)) {
                // master lacks the key, target has a non-empty value
                if (te.list) out.push({ key: k, action: "write", list: true, value: [] });
                else if (!isNestedKey(k) && hasOwn(DEFAULTS, k)) out.push({ key: k, action: "write", list: false, value: DEFAULTS[k] });   // back to the default
                else if (WRITE_EMPTY_FOR_MISSING_SCALARS && !isNestedKey(k)) out.push({ key: k, action: "write", list: false, value: "" });
                else out.push({ key: k, action: "unresolved", list: false, value: "" });
            }
        }
        return out;
    }

    // Like diff(), but decides by canonical form: an equivalent spelling (see canonValue) is not a difference.
    // Writes still carry the baseline's raw value.
    function diffCanon(m, t) {
        var all = {}, i, out = [];
        for (i = 0; i < m.keys.length; i++) all[m.keys[i]] = 1;
        for (i = 0; i < t.keys.length; i++) all[t.keys[i]] = 1;
        var names = Object.keys(all).sort();
        for (i = 0; i < names.length; i++) {
            var k = names[i], me = m.vals[k], te = t.vals[k];
            var mc = me ? canonValue(k, me) : [], tc = te ? canonValue(k, te) : [];
            if (JSON.stringify(mc) === JSON.stringify(tc)) continue;
            if (me) {
                var ro = me.list && !me.set && mc.length === tc.length && JSON.stringify(mc.slice().sort()) === JSON.stringify(tc.slice().sort());
                out.push({ key: k, action: "write", list: me.list, value: me.list ? copyList(me.v) : String(me.v), reorderOnly: ro });
            } else if (te.list) out.push({ key: k, action: "write", list: true, value: [] });   // baseline lacks the key, target has a list
            else if (!isNestedKey(k) && hasOwn(DEFAULTS, k)) out.push({ key: k, action: "write", list: false, value: DEFAULTS[k] });   // back to the default
            else out.push({ key: k, action: "unresolved", list: false, value: "" });            // scalars cannot be deleted (nested keys never get "")
        }
        return out;
    }
    function flushReadErrors(into) { for (var m in readErrors) if (hasOwn(readErrors, m)) into.push(m); }
    function hasOwn(o, k) { return Object.prototype.hasOwnProperty.call(o, k); }

    // Splits a flat nested key "A/B|key" into { path: ["A", "B"], key: "key" } (the first "|" separates: group names contain none).
    function splitNestedKey(flat) {
        var i = flat.indexOf("|"), head = flat.slice(0, i);
        return { path: head === "" ? [] : head.split("/"), key: flat.slice(i + 1) };
    }
    // Write order of nested keys: depth first like the spike (keys of a group, then its subgroups, "Appearance" before the other
    // subgroups on every level), so that chartFace is in place before the groups that depend on it.
    function nestedBefore(a, b) {
        var pa = a.path, pb = b.path, i = 0;
        while (i < pa.length && i < pb.length && pa[i] === pb[i]) i++;
        if (i === pa.length && i === pb.length) return a.key < b.key ? -1 : a.key > b.key ? 1 : 0;
        if (i === pa.length) return -1;   // a is a key of the group that b is nested in
        if (i === pb.length) return 1;
        if ((pa[i] === "Appearance") !== (pb[i] === "Appearance")) return pa[i] === "Appearance" ? -1 : 1;
        return pa[i] < pb[i] ? -1 : 1;
    }
    function writeNestedKeys(w, items) {
        var sorted = [], i;
        for (i = 0; i < items.length; i++) { var sp = splitNestedKey(items[i].key); sorted.push({ flat: items[i].key, path: sp.path, key: sp.key, value: String(items[i].value) }); }
        sorted.sort(nestedBefore);
        for (i = 0; i < sorted.length; i++) {
            w.currentConfigGroup = sorted[i].path;
            w.writeConfig(sorted[i].key, sorted[i].value);   // always the plain string, never an array and never ""
        }
        return sorted;
    }
    // Writes the nested differences of d (keys that are only on the target cannot be deleted: they stay "unresolved") and repairs:
    // writing a nested Appearance|chartFace (FaceGrid/Appearance) also overwrites the top-level Appearance|chartFace, so the widget is re-read
    // and every key that still differs from the baseline is rewritten, up to NESTED_REPAIR_ROUNDS times. Returns the repaired flat keys.
    function writeNested(w, d, base, unresolved, r) {
        var items = [], i;
        for (i = 0; i < d.length; i++) {
            if (d[i].action === "unresolved") { unresolved.push(d[i].key); continue; }
            items.push(d[i]);
            r.changedKeys.push(d[i].key);
        }
        writeNestedKeys(w, items);
        var repaired = [];
        for (var round = 0; round < NESTED_REPAIR_ROUNDS; round++) {
            var again = [], left = differ(base, readNested(w));
            for (i = 0; i < left.length; i++) if (left[i].action === "write") again.push(left[i]);
            if (!again.length) break;
            writeNestedKeys(w, again);
            for (i = 0; i < again.length; i++) if (!inArr(repaired, again[i].key)) repaired.push(again[i].key);
        }
        if (repaired.length) r.repairedKeys = repaired;
    }

    // Applies a pure reorder of "launchers" live. A plain write changes the config but not the bar: the view order comes from
    // TasksModel's manual sort map, which is only re-sorted when launchers are inserted or removed, and forceResort() is not
    // reachable from scripting. So: remove all launcher rows and re-insert them in the new order (same event-loop turn, no frame
    // is painted in between), then flip a filter property so the sort proxy re-places all rows. Never toggle sortingStrategy.
    function liveReorder(w, value) {
        w.currentConfigGroup = ["General"];
        var cur = String(w.readConfig("showOnlyMinimized", false)) === "true";   // flip and restore, whatever the user has
        w.writeConfig("launchers", []);
        w.writeConfig("launchers", value.slice());
        w.writeConfig("showOnlyMinimized", !cur);
        w.writeConfig("showOnlyMinimized", cur);
    }

    var result = { mode: mode, plasma: applicationVersion, baseline: desired === null ? "master" : "desired", master: null, primary: null, results: [], skipped: [], errors: [] };
    var ps = panels();
    // plasmashell may answer before its panels exist: the caller treats this error as "not ready yet"
    if (ps.length === 0) throw new Error("no panels (plasmashell not ready)");

    // Instance ordinal of every widget of a panel: 0-based position among the widgets of the same type, ordered by layout position
    // (w.index; p.widgets() is ordered by id instead). Widgets without a valid index (-1, just added) come after the others, by id.
    // Layout position of a widget, -1 if it has none (just added) or it cannot be read.
    function layoutIndex(w) {
        var idx = -1;
        try { idx = Number(w.index); } catch (e) { idx = -1; }
        return idx >= 0 ? idx : -1;
    }
    function instanceOrdinals(p) {
        var all = widgetsOf(p), byType = {}, out = {}, i;
        for (i = 0; i < all.length; i++) {
            var idx = layoutIndex(all[i]);
            var t = all[i].type;
            if (!hasOwn(byType, t)) byType[t] = [];
            byType[t].push({ id: all[i].id, index: idx });
        }
        for (var t2 in byType) if (hasOwn(byType, t2)) {
            byType[t2].sort(function (a, b) {
                if ((a.index >= 0) !== (b.index >= 0)) return a.index >= 0 ? -1 : 1;
                return (a.index - b.index) || (a.id - b.id);
            });
            for (i = 0; i < byType[t2].length; i++) out[String(byType[t2][i].id)] = i;
        }
        return out;
    }

    // Lean read-only mode for polling: {panel, screen, type, widget, fp} of every participant widget (screen >= 0, watched types).
    // fp comes from the same fingerprint() as the "fp" of a status result, so the values are directly comparable.
    if (mode === "fp") {
        var fpOut = { mode: "fp", plasma: applicationVersion, results: [], errors: [] };
        for (var fpi = 0; fpi < ps.length; fpi++) {
            var fpp = ps[fpi];
            if (fpp.screen < 0) continue;
            var fws = fpp.widgets(), fpInst = instanceOrdinals(fpp);
            for (var fwi = 0; fwi < fws.length; fwi++) {
                var fw = fws[fwi];
                if (!inArr(WATCHED, fw.type)) continue;
                try {
                    fpOut.results.push({ panel: fpp.id, screen: fpp.screen, type: fw.type, widget: fw.id, instance: fpInst[String(fw.id)], fp: fingerprint(fw).fp });
                    fw.currentConfigGroup = [];
                } catch (e) { fpOut.errors.push("panel " + fpp.id + " widget " + fw.id + ": " + e); }
            }
        }
        flushReadErrors(fpOut.errors);
        print(JSON.stringify(fpOut));
        return;
    }

    // primary / master panel: screen 0 (prefer one that contains a watched widget)
    var masterPanel = null, cands = [];
    for (var pi = 0; pi < ps.length; pi++) if (ps[pi].screen === 0) cands.push(ps[pi]);
    // legacy mode never looks at the nested types (see the header), so they do not make a panel the master either
    var masterTypes = [];
    for (var mti = 0; mti < WATCHED.length; mti++) if (desired !== null || !inArr(NESTED_TYPES, WATCHED[mti])) masterTypes.push(WATCHED[mti]);
    function hasWatched(p) { var ws = widgetsOf(p); for (var i = 0; i < ws.length; i++) if (inArr(masterTypes, ws[i].type)) return true; return false; }
    for (var ci = 0; ci < cands.length && !masterPanel; ci++) if (hasWatched(cands[ci])) masterPanel = cands[ci];
    if (masterPanel) result.primary = { panel: masterPanel.id, screen: 0 };
    if (!masterPanel && cands.length) masterPanel = cands[0];   // legacy "master": falls back to a panel without watched widgets
    // no panel on screen 0: primary and master stay null, nothing is compared or written (legacy mode)
    if (masterPanel) result.master = { panel: masterPanel.id, screen: 0, candidates: cands.length };

    // baselines: what widgets are compared against. Desired mode: keyed like DESIRED ("type#n", or the bare type as fallback);
    // legacy: keyed by the bare type (the first widget of the type on the master panel).
    // A logical key "type#n" as { type, instance }; a bare type gives instance null.
    function parseKey(k) {
        var m = /^(.*)#(\d+)$/.exec(k);
        return m ? { type: m[1], instance: Number(m[2]) } : { type: k, instance: null };
    }
    var baselines = {}, btypes = [], ti;
    if (desired !== null) {
        for (var dk in desired) {
            if (!hasOwn(desired, dk) || !inArr(WATCHED, parseKey(dk).type)) continue;
            var de = desired[dk];
            if (!de || !Array.isArray(de.keys) || !de.vals || typeof de.vals !== "object") throw new Error("DESIRED[" + dk + "] needs keys and vals");
            baselines[dk] = de;
        }
    } else {
        // legacy: first widget of each type on the master panel; the master widgets are reported as "master"
        var mws = masterPanel ? masterPanel.widgets() : [], minst = masterPanel ? instanceOrdinals(masterPanel) : {};
        for (var wi = 0; wi < mws.length; wi++) {
            var mw = mws[wi];
            if (inArr(masterTypes, mw.type) && !baselines[mw.type]) {
                baselines[mw.type] = readWidget(mw); btypes.push(mw.type);
                var mr = { panel: masterPanel.id, screen: 0, type: mw.type, widget: mw.id, instance: minst[String(mw.id)], status: "master", changedKeys: [] };
                annotate(mr, baselines[mw.type]);
                result.results.push(mr);
            }
        }
    }
    // The baseline of the widget with ordinal n of a type, or null.
    function baseFor(type, n) {
        if (desired === null) return baselines[type] || null;
        var k = type + "#" + n;
        if (hasOwn(baselines, k)) return baselines[k];
        return hasOwn(baselines, type) ? baselines[type] : null;
    }
    // Logical keys of the baselines for a type that name an ordinal (sorted by ordinal).
    function ordinalsOf(type) {
        var out = [];
        for (var k in baselines) if (hasOwn(baselines, k)) { var pk = parseKey(k); if (pk.type === type && pk.instance !== null) out.push(pk.instance); }
        return out.sort(function (a, b) { return a - b; });
    }
    var differ = desired !== null ? diffCanon : diff;

    // Compares one widget with its baseline and (in sync, if allowed) writes the differences.
    function handleWidget(p, w, type, base, canWrite) {
        var r = { panel: p.id, screen: p.screen, type: type, widget: w.id, instance: inst[String(w.id)], status: "in_sync", changedKeys: [] };
        try {
            var t = readWidget(w);
            var d = differ(base, t), di;
            var unresolved = [];
            if (d.length) {
                r.status = "differs";
                r.diffKeys = [];
                for (di = 0; di < d.length; di++) r.diffKeys.push(d[di].key);
            }
            var writes = false;   // would this run write anything to the widget?
            for (di = 0; di < d.length; di++) if (d[di].action === "write" && mode === "sync") writes = true;
            if (writes && !canWrite) { r.notTargeted = true; writes = false; }
            if (writes && expect !== null && hasOwn(expect, String(w.id)) && expect[String(w.id)] !== fpOf(canonOf(t))) {
                r.stale = true;   // changed since the caller looked: leave it alone, the caller re-reads and re-plans
                writes = false;
            }
            if (mode === "sync" && d.length && canWrite && !r.stale && inArr(NESTED_TYPES, type)) {
                writeNested(w, d, base, unresolved, r);
                var nafter = differ(base, readNested(w));
                r.verifiedInSync = true;
                for (di = 0; di < nafter.length; di++) if (nafter[di].action === "write") r.verifiedInSync = false;
            } else if (mode === "sync" && d.length && canWrite && !r.stale) {
                w.currentConfigGroup = ["General"];
                for (di = 0; di < d.length; di++) {
                    if (d[di].action === "unresolved") { unresolved.push(d[di].key); continue; }
                    if (d[di].reorderOnly && d[di].key === "launchers" && inArr(TASK_TYPES, type)) {
                        liveReorder(w, d[di].value);
                        w.currentConfigGroup = ["General"];
                    } else {
                        // lists are written as real JS arrays; scalars as strings
                        w.writeConfig(d[di].key, d[di].list ? d[di].value.slice() : d[di].value);
                    }
                    r.changedKeys.push(d[di].key);
                    if (d[di].reorderOnly) { if (!r.reorderOnlyKeys) r.reorderOnlyKeys = []; r.reorderOnlyKeys.push(d[di].key); }
                }
                // verify
                var after = differ(base, readWidget(w));
                r.verifiedInSync = true;
                for (di = 0; di < after.length; di++) if (after[di].action === "write") r.verifiedInSync = false;
            }
            for (di = 0; di < d.length; di++) if (d[di].action === "unresolved" && unresolved.indexOf(d[di].key) < 0) unresolved.push(d[di].key);
            if (unresolved.length) r.unresolvedKeys = unresolved;
            w.currentConfigGroup = [];
            annotate(r, r.changedKeys.length ? readWidget(w) : t);   // state after this run's writes
            w.currentConfigGroup = [];
        } catch (e) {
            r.status = "error"; r.error = String(e);
            result.errors.push("panel " + p.id + " widget " + w.id + ": " + e);
        }
        return r;
    }

    // Reads a widget that has no baseline (desired mode) and reports its state.
    function handleNoBaseline(p, w, type) {
        var r = { panel: p.id, screen: p.screen, type: type, widget: w.id, instance: inst[String(w.id)], status: "no_baseline", changedKeys: [] };
        try { annotate(r, readWidget(w)); w.currentConfigGroup = []; } catch (e) {
            r.status = "error"; r.error = String(e);
            result.errors.push("panel " + p.id + " widget " + w.id + ": " + e);
        }
        return r;
    }


    // Widgets of a panel that have a layout position, in layout order.
    function layoutOf(p) {
        var all = widgetsOf(p), out = [];
        for (var i = 0; i < all.length; i++) { var idx = layoutIndex(all[i]); if (idx >= 0) out.push({ w: all[i], index: idx }); }
        out.sort(function (a, b) { return (a.index - b.index) || (a.w.id - b.w.id); });
        return out;
    }
    // The widget directly before instance `instance` of `type` in the layout of panel `p`, as { type, instance }; null if there is none.
    function predecessorOf(p, type, instance) {
        var lay = layoutOf(p), ord = instanceOrdinals(p);
        for (var i = 0; i < lay.length; i++) {
            if (lay[i].w.type !== type || ord[String(lay[i].w.id)] !== instance) continue;
            if (i === 0) return null;
            return { type: lay[i - 1].w.type, instance: ord[String(lay[i - 1].w.id)] };
        }
        return null;
    }
    // The widget of panel `p` that is instance `anchor.instance` of `anchor.type` (null if there is none).
    function findInstance(p, anchor) {
        var lay = layoutOf(p), ord = instanceOrdinals(p);
        for (var i = 0; i < lay.length; i++) if (lay[i].w.type === anchor.type && ord[String(lay[i].w.id)] === anchor.instance) return lay[i].w;
        return null;
    }
    function firstTaskManager(p) {
        var lay = layoutOf(p);
        for (var i = 0; i < lay.length; i++) if (inArr(TASK_TYPES, lay[i].w.type)) return lay[i].w;
        return null;
    }
    function findPanel(id) {
        for (var i = 0; i < ps.length; i++) if (ps[i].id === id) return ps[i];
        return null;
    }
    function countOfType(p, type) {
        var all = widgetsOf(p), n = 0;
        for (var i = 0; i < all.length; i++) if (all[i].type === type) n++;
        return n;
    }
    // Why an ADD entry must not be executed, or null. Nothing is created for a refused entry.
    function refuseAdd(a, p) {
        if (!a || typeof a.panel !== "number" || typeof a.type !== "string" || typeof a.key !== "string" || typeof a.instance !== "number") return "malformed entry";
        if (!inArr(ADD_TYPES, a.type)) return "type is not allowed to be added: " + a.type;
        if (a.key !== a.type + "#" + a.instance) return "key does not match type and instance";
        if (!p) return "no such panel";
        if (p.screen < 0) return "panel is not on a screen";
        if (targets !== null && !inArr(targets, p.id)) return "panel is not targeted";
        if (!firstTaskManager(p)) return "panel has no task manager";
        if (!hasOwn(baselines, a.key)) return "no desired config for " + a.key;
        var have = countOfType(p, a.type);
        if (have !== a.instance) return "instance ordinal mismatch: the panel has " + have + " widget(s) of the type";
        return null;
    }
    // Creates the widgets of ADD (MODE "sync"). Per entry: add -> position -> config -> verify and repair, like the spike's full_sequence.js:
    //  * the new widget has w.index -1 until it is placed, so the index is set AFTER the add, relative to a neighbour (never absolute, AppletOrder
    //    is never written): behind the widget that precedes the instance on the model panel `from`, found here by type + instance; else
    //    behind the first task manager ("taskmanager"); else it stays at the end ("end", the caller reports it);
    //  * the config is written with writeNested (Appearance first, verify and repair, never arrays);
    //  * the id of a created widget is reported even if a later step failed, so that nothing is orphaned silently.
    function addWidgets() {
        var done = [];
        for (var ai = 0; ai < adds.length; ai++) {
            var a = adds[ai], rec = { panel: a && a.panel, key: a && a.key, widget: null, index: null, positioned: null };
            done.push(rec);
            var p = a ? findPanel(a.panel) : null, why = refuseAdd(a, p);
            if (why) { rec.error = why; continue; }
            var model = null;
            try {
                var from = findPanel(a.from);
                if (from && from.screen >= 0) model = predecessorOf(from, a.type, a.instance);
            } catch (e) { model = null; }
            var w;
            try { w = p.addWidget(a.type); } catch (e) { rec.error = "addWidget failed: " + e; continue; }
            rec.widget = w.id;
            try {
                var anchor = model ? findInstance(p, model) : null;
                if (anchor && anchor.id === w.id) anchor = null;
                rec.positioned = anchor ? "anchor" : "taskmanager";
                if (!anchor) anchor = firstTaskManager(p);
                if (anchor) {
                    var want = layoutIndex(anchor) + 1;
                    w.index = want;
                    rec.index = layoutIndex(w);
                    if (rec.index !== want) rec.positioned = "end";
                } else rec.positioned = "end";
                if (rec.positioned === "end") rec.index = layoutIndex(w);
                var base = baselines[a.key], unresolved = [], sink = { changedKeys: [] };
                writeNested(w, differ(base, readNested(w)), base, unresolved, sink);
                if (sink.repairedKeys) rec.repairedKeys = sink.repairedKeys;
                var left = differ(base, readNested(w));
                rec.verifiedInSync = true;
                for (var li = 0; li < left.length; li++) if (left[li].action === "write") rec.verifiedInSync = false;
                if (!rec.verifiedInSync) rec.error = "config differs after writing";
            } catch (e) { rec.error = String(e); }
            try { w.currentConfigGroup = []; } catch (e) { /* the widget may be unusable */ }
        }
        result.added = done;
    }

    // Why a REMOVE entry must not be executed, or null. `ord` is the widget's instance ordinal as read before the first removal.
    function refuseRemove(r, p, w, ord) {
        if (!r || typeof r.panel !== "number" || typeof r.widget !== "number" || typeof r.key !== "string") return "malformed entry";
        var pk = parseKey(r.key);
        if (pk.instance === null) return "key has no instance ordinal";
        if (!inArr(ADD_TYPES, pk.type)) return "type is not allowed to be removed: " + pk.type;
        if (!p) return "no such panel";
        if (p.screen === 0) return "panel is on screen 0 (the primary panel is never touched)";
        if (p.screen < 0) return "panel is not on a screen";
        if (targets !== null && !inArr(targets, p.id)) return "panel is not targeted";
        if (!w) return "no such widget on the panel";
        if (hasOwn(removedIds, String(w.id))) return "widget was already removed in this run";
        if (w.type !== pk.type) return "widget has another type: " + w.type;
        if (ord !== pk.instance) return "instance ordinal mismatch: the widget is instance " + ord;
        return null;
    }
    // Removes the widgets of REMOVE (MODE "sync"). The ordinals of all involved panels are read first: a removal must not change what the
    // next entry is compared with. The id of a removed widget goes to removedIds; the layout is not read back (see the header).
    function removeWidgets() {
        var done = [], ords = {}, ri;
        for (ri = 0; ri < removes.length; ri++) {
            var q = removes[ri], qp = q ? findPanel(q.panel) : null;
            if (qp && !hasOwn(ords, String(qp.id))) ords[String(qp.id)] = instanceOrdinals(qp);
        }
        for (ri = 0; ri < removes.length; ri++) {
            var r = removes[ri], rec = { panel: r && r.panel, widget: r && r.widget, key: r && r.key };
            done.push(rec);
            var rp = r ? findPanel(r.panel) : null, rw = null;
            if (rp) {
                var all = rp.widgets();
                for (var wi2 = 0; wi2 < all.length; wi2++) if (all[wi2].id === r.widget) { rw = all[wi2]; break; }
            }
            var why = refuseRemove(r, rp, rw, rw ? ords[String(rp.id)][String(rw.id)] : null);
            if (why) { rec.error = why; continue; }
            try { rw.remove(); removedIds[String(rw.id)] = true; } catch (e) { rec.error = "remove failed: " + e; }
        }
        result.removed = done;
    }

    if (mode === "sync" && removes !== null && removes.length) removeWidgets();
    if (mode === "sync" && adds !== null && adds.length) addWidgets();

    var inst = {};   // widget id -> instance ordinal of the panel being processed
    var sorted = [];
    for (pi = 0; pi < ps.length; pi++) sorted.push(ps[pi]);
    sorted.sort(function (a, b) { return a.screen - b.screen || a.id - b.id; });

    for (pi = 0; pi < sorted.length; pi++) {
        var p = sorted[pi];
        if (desired === null && (!masterPanel || p.id === masterPanel.id)) continue;
        if (p.screen < 0) { result.skipped.push({ panel: p.id, screen: p.screen, reason: "screen -1 (not on a screen)" }); continue; }
        if (desired === null && p.screen === 0) { result.skipped.push({ panel: p.id, screen: 0, reason: "additional panel on master screen" }); continue; }
        var canWrite = targets === null || inArr(targets, p.id);
        var ws = widgetsOf(p);
        inst = instanceOrdinals(p);
        var types = desired === null ? btypes : WATCHED;
        for (ti = 0; ti < types.length; ti++) {
            var type = types[ti], found = 0, present = {};
            for (wi = 0; wi < ws.length; wi++) {
                var w = ws[wi];
                if (w.type !== type) continue;
                found++;
                var ord = inst[String(w.id)], base = baseFor(type, ord);
                present[ord] = 1;
                result.results.push(base ? handleWidget(p, w, type, base, canWrite) : handleNoBaseline(p, w, type));
            }
            if (desired === null) {
                if (!found) result.results.push({ panel: p.id, screen: p.screen, type: type, widget: null, status: "missing", changedKeys: [] });
                continue;
            }
            var wanted = ordinalsOf(type);
            for (var oi = 0; oi < wanted.length; oi++)
                if (!hasOwn(present, wanted[oi])) result.results.push({ panel: p.id, screen: p.screen, type: type, widget: null, instance: wanted[oi], status: "missing", changedKeys: [] });
            // bare-type fallback baseline and no widget of the type at all (and no "type#0" entry that already reported it)
            if (!found && hasOwn(baselines, type) && !hasOwn(baselines, type + "#0"))
                result.results.push({ panel: p.id, screen: p.screen, type: type, widget: null, instance: 0, status: "missing", changedKeys: [] });
        }
    }
    flushReadErrors(result.errors);
    print(JSON.stringify(result));
})();
