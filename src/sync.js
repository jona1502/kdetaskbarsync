// kdetaskbarsync: status / sync of widget [General] config from the panel on screen 0 to all other panels.
// Embedded via include_str! by the Rust app; the caller prepends exactly one line:  var MODE = "status";  or  "sync";  or  "prepare_reorder";
// "prepare_reorder" (step 1 of the reorder workaround): for ordered lists that differ from master only in order, write master's
// list minus the entries whose index differs (nothing else is touched); the caller waits, then runs "sync" to write the full list.
// Prints exactly one JSON object.  Wrapped in an IIFE so nothing leaks into plasmashell's global scope.
(function () {
    var mode = (typeof MODE === "undefined") ? "status" : MODE;
    if (mode !== "status" && mode !== "sync" && mode !== "prepare_reorder") throw new Error("MODE must be 'status', 'sync' or 'prepare_reorder', got " + mode);
    var WATCHED = ["org.kde.plasma.icontasks", "org.kde.plasma.taskmanager", "org.kde.plasma.systemtray"];
    // Keys that are StringList in the applets' main.xml (cannot be read from disk here: schemas are compiled in).
    // Tray lists are sets (order irrelevant), launchers/blacklists keep their order.
    var ORDERED_LISTS = ["launchers", "groupingAppIdBlacklist", "groupingLauncherUrlBlacklist"];
    var SET_LISTS = ["extraItems", "hiddenItems", "shownItems", "knownItems", "disabledStatusNotifiers"];
    // Scalar keys that master lacks but target has cannot be deleted (no delete API) and writing "" to a
    // typed scalar is of unknown in-memory effect; they are reported, not written, unless this is true.
    var WRITE_EMPTY_FOR_MISSING_SCALARS = false;

    function copyList(v) { var r = []; if (v === null || v === undefined) return r; for (var i = 0; i < v.length; i++) r.push(String(v[i])); return r; }
    function inArr(a, x) { return a.indexOf(x) >= 0; }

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
            if (me) {
                var tcmp = te;
                if (!te) tcmp = { list: me.list, set: me.set, v: me.list ? [] : "" };   // missing target == empty
                if (te && te.list !== me.list) {   // type heuristic disagreement (e.g. single-element list)
                    var asList = me.list || inArr(SET_LISTS, k) || inArr(ORDERED_LISTS, k);
                    tcmp = asList ? { list: true, set: me.set, v: te.v === "" ? [] : (te.list ? te.v : [te.v]) } : te;
                }
                if (norm(me) !== norm(tcmp)) {
                    var ro = false;   // same members, different order (the taskmanager does not apply pure reorders live)
                    if (me.list && tcmp.list && !me.set && me.v.length === tcmp.v.length)
                        ro = JSON.stringify(me.v.slice().sort()) === JSON.stringify(tcmp.v.slice().sort());
                    out.push({ key: k, action: "write", list: me.list, value: me.v, reorderOnly: ro, old: tcmp.v });
                }
            } else if (te && !isEmpty(te)) {
                // master lacks the key, target has a non-empty value
                if (te.list) out.push({ key: k, action: "write", list: true, value: [] });
                else if (WRITE_EMPTY_FOR_MISSING_SCALARS) out.push({ key: k, action: "write", list: false, value: "" });
                else out.push({ key: k, action: "unresolved", list: false, value: "" });
            }
        }
        return out;
    }

    var result = { mode: mode, plasma: applicationVersion, master: null, results: [], skipped: [], errors: [] };
    var ps = panels();

    // master panel: screen 0 (prefer one that contains a watched widget)
    var masterPanel = null, cands = [];
    for (var pi = 0; pi < ps.length; pi++) if (ps[pi].screen === 0) cands.push(ps[pi]);
    function hasWatched(p) { var ws = p.widgets(); for (var i = 0; i < ws.length; i++) if (inArr(WATCHED, ws[i].type)) return true; return false; }
    for (var ci = 0; ci < cands.length && !masterPanel; ci++) if (hasWatched(cands[ci])) masterPanel = cands[ci];
    if (!masterPanel && cands.length) masterPanel = cands[0];
    if (!masterPanel) throw new Error("no panel on screen 0 (primary)");
    result.master = { panel: masterPanel.id, screen: 0, candidates: cands.length };

    // master widgets by type (first widget of each type)
    var masters = {};
    var mws = masterPanel.widgets();
    for (var wi = 0; wi < mws.length; wi++) {
        var mw = mws[wi];
        if (inArr(WATCHED, mw.type) && !masters[mw.type]) masters[mw.type] = { id: mw.id, general: readGeneral(mw) };
    }
    var mtypes = Object.keys(masters);
    for (var ti = 0; ti < mtypes.length; ti++)
        result.results.push({ panel: masterPanel.id, screen: 0, type: mtypes[ti], widget: masters[mtypes[ti]].id, status: "master", changedKeys: [] });

    var sorted = [];
    for (pi = 0; pi < ps.length; pi++) sorted.push(ps[pi]);
    sorted.sort(function (a, b) { return a.screen - b.screen || a.id - b.id; });

    for (pi = 0; pi < sorted.length; pi++) {
        var p = sorted[pi];
        if (p.id === masterPanel.id) continue;
        if (p.screen < 0) { result.skipped.push({ panel: p.id, screen: p.screen, reason: "screen -1 (not on a screen)" }); continue; }
        if (p.screen === 0) { result.skipped.push({ panel: p.id, screen: 0, reason: "additional panel on master screen" }); continue; }
        var ws = p.widgets();
        for (ti = 0; ti < mtypes.length; ti++) {
            var type = mtypes[ti], m = masters[type], found = 0;
            for (wi = 0; wi < ws.length; wi++) {
                var w = ws[wi];
                if (w.type !== type) continue;
                found++;
                var r = { panel: p.id, screen: p.screen, type: type, widget: w.id, status: "in_sync", changedKeys: [] };
                try {
                    var t = readGeneral(w);
                    var d = diff(m.general, t);
                    var unresolved = [];
                    if (d.length) {
                        r.status = "differs";
                        r.diffKeys = [];
                        for (var di = 0; di < d.length; di++) r.diffKeys.push(d[di].key);
                    }
                    if (mode === "prepare_reorder") {
                        w.currentConfigGroup = ["General"];
                        for (di = 0; di < d.length; di++) {
                            if (!d[di].reorderOnly) continue;
                            var keep = [];   // master entries that already sit at their master index
                            for (var ki = 0; ki < d[di].value.length; ki++) if (d[di].old[ki] === d[di].value[ki]) keep.push(d[di].value[ki]);
                            w.writeConfig(d[di].key, keep);
                            r.changedKeys.push(d[di].key);
                            if (!r.reorderOnlyKeys) r.reorderOnlyKeys = [];
                            r.reorderOnlyKeys.push(d[di].key);
                        }
                    }
                    if (mode === "sync" && d.length) {
                        w.currentConfigGroup = ["General"];
                        for (di = 0; di < d.length; di++) {
                            if (d[di].action === "unresolved") { unresolved.push(d[di].key); continue; }
                            // lists are written as real JS arrays; scalars as strings
                            w.writeConfig(d[di].key, d[di].list ? d[di].value.slice() : d[di].value);
                            r.changedKeys.push(d[di].key);
                            if (d[di].reorderOnly) { if (!r.reorderOnlyKeys) r.reorderOnlyKeys = []; r.reorderOnlyKeys.push(d[di].key); }
                        }
                        // verify
                        var after = diff(m.general, readGeneral(w));
                        r.verifiedInSync = true;
                        for (di = 0; di < after.length; di++) if (after[di].action === "write") r.verifiedInSync = false;
                    }
                    if (d.length) {
                        for (di = 0; di < d.length; di++) if (d[di].action === "unresolved" && unresolved.indexOf(d[di].key) < 0) unresolved.push(d[di].key);
                        if (unresolved.length) r.unresolvedKeys = unresolved;
                    }
                    w.currentConfigGroup = [];
                } catch (e) {
                    r.status = "error"; r.error = String(e);
                    result.errors.push("panel " + p.id + " widget " + w.id + ": " + e);
                }
                result.results.push(r);
            }
            if (!found) result.results.push({ panel: p.id, screen: p.screen, type: type, widget: null, status: "missing", changedKeys: [] });
        }
    }
    print(JSON.stringify(result));
})();
