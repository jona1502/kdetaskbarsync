// kdetaskbarsync: status / sync of widget [General] config from the panel on screen 0 to all other panels.
// Embedded via include_str! by the Rust app; the caller prepends exactly one line:  var MODE = "status";  or  "sync";  or  "prepare_reorder";
// "prepare_reorder" (step 1 of the reorder workaround): for ordered lists that differ from master only in order, write master's
// list minus the entries whose index differs (nothing else is touched); the caller waits, then runs "sync" to write the full list.
// Every widget result also carries "config" (typed [General] map), "canon" (canonical comparison form) and "fp" (fingerprint of canon).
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

    // List keys whose elements are launcher URLs; they are normalised for comparison (never for writing).
    var LAUNCHER_LISTS = ["launchers", "groupingLauncherUrlBlacklist"];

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
    // Canonical value of one entry as an array of strings (empty array == empty/missing).
    // A scalar and a one-element list are equal; set-lists are sorted; ordered lists keep their order.
    function canonValue(k, e) {
        var a;
        if (e.list) a = copyList(e.v);
        else a = (e.v === "" || e.v === null || e.v === undefined) ? [] : [String(e.v)];
        if (inArr(LAUNCHER_LISTS, k)) for (var i = 0; i < a.length; i++) a[i] = normLauncher(a[i]);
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
    function fingerprint(w) { return describe(readGeneral(w)); }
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

    var result = { mode: mode, plasma: applicationVersion, master: null, primary: null, results: [], skipped: [], errors: [] };
    var ps = panels();
    // plasmashell may answer before its panels exist: the caller treats this error as "not ready yet"
    if (ps.length === 0) throw new Error("no panels (plasmashell not ready)");

    // master panel: screen 0 (prefer one that contains a watched widget)
    var masterPanel = null, cands = [];
    for (var pi = 0; pi < ps.length; pi++) if (ps[pi].screen === 0) cands.push(ps[pi]);
    function hasWatched(p) { var ws = p.widgets(); for (var i = 0; i < ws.length; i++) if (inArr(WATCHED, ws[i].type)) return true; return false; }
    for (var ci = 0; ci < cands.length && !masterPanel; ci++) if (hasWatched(cands[ci])) masterPanel = cands[ci];
    if (masterPanel) result.primary = { panel: masterPanel.id, screen: 0 };
    if (!masterPanel && cands.length) masterPanel = cands[0];   // legacy "master": falls back to a panel without watched widgets
    // no panel on screen 0: primary and master stay null, nothing is compared or written
    if (masterPanel) result.master = { panel: masterPanel.id, screen: 0, candidates: cands.length };

    // master widgets by type (first widget of each type)
    var masters = {};
    var mws = masterPanel ? masterPanel.widgets() : [];
    for (var wi = 0; wi < mws.length; wi++) {
        var mw = mws[wi];
        if (inArr(WATCHED, mw.type) && !masters[mw.type]) masters[mw.type] = { id: mw.id, general: readGeneral(mw) };
    }
    var mtypes = Object.keys(masters);
    for (var ti = 0; ti < mtypes.length; ti++) {
        var mr = { panel: masterPanel.id, screen: 0, type: mtypes[ti], widget: masters[mtypes[ti]].id, status: "master", changedKeys: [] };
        annotate(mr, masters[mtypes[ti]].general);
        result.results.push(mr);
    }

    var sorted = [];
    for (pi = 0; pi < ps.length; pi++) sorted.push(ps[pi]);
    sorted.sort(function (a, b) { return a.screen - b.screen || a.id - b.id; });

    for (pi = 0; pi < sorted.length; pi++) {
        var p = sorted[pi];
        if (!masterPanel || p.id === masterPanel.id) continue;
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
                    annotate(r, (mode === "status" || !d.length) ? t : readGeneral(w));   // state after this run's writes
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
