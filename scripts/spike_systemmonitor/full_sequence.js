// WRITES: the recommended write sequence in ONE evaluateScript call (add -> position -> config -> verify/repair).
// For each source id (systemmonitor widgets on the master panel, read only) a copy is created on panel PANEL,
// placed right behind the icontasks widget of PANEL in the order of SOURCES, and gets the source's nested config.
// Expects: var PANEL = 79;  var SOURCES = [245, 244, 243];
// Prints the new ids even on error (so the caller can clean up).
(function () {
    var t0 = Date.now();
    var SKIP_GROUPS = ["ConfigDialog"];
    var SKIP_KEYS_TOP = ["popupWidth", "popupHeight", "CurrentPreset"];
    function copyList(v) { var r = []; if (v === null || v === undefined) return r; for (var i = 0; i < v.length; i++) r.push(String(v[i])); return r; }
    function find(id, panelId) {
        var ps = panels();
        for (var i = 0; i < ps.length; i++) {
            if (panelId !== undefined && ps[i].id !== panelId) continue;
            var ws = ps[i].widgets();
            for (var j = 0; j < ws.length; j++) if (ws[j].id === id) return ws[j];
        }
        return null;
    }
    function snap(w, path) {
        w.currentConfigGroup = path;
        var keys = copyList(w.configKeys), subs = copyList(w.configGroups), vals = [];
        for (var i = 0; i < keys.length; i++) vals.push([keys[i], String(w.readConfig(keys[i]))]);   // never readConfig(k, [])
        var kids = [];
        for (var g = 0; g < subs.length; g++) kids.push([subs[g], snap(w, path.concat([subs[g]]))]);
        return { vals: vals, kids: kids };
    }
    function write(w, path, node, top) {
        w.currentConfigGroup = path;
        for (var i = 0; i < node.vals.length; i++) {
            if (top && SKIP_KEYS_TOP.indexOf(node.vals[i][0]) >= 0) continue;
            w.writeConfig(node.vals[i][0], node.vals[i][1]);
        }
        var kids = node.kids.slice();
        kids.sort(function (a, b) { return (b[0] === "Appearance" ? 1 : 0) - (a[0] === "Appearance" ? 1 : 0); });
        for (var g = 0; g < kids.length; g++) {
            if (SKIP_GROUPS.indexOf(kids[g][0]) >= 0) continue;
            write(w, path.concat([kids[g][0]]), kids[g][1], false);
        }
        w.currentConfigGroup = path;
    }
    function repair(w, path, node, top, fixed) {
        for (var i = 0; i < node.vals.length; i++) {
            var k = node.vals[i][0];
            if (top && SKIP_KEYS_TOP.indexOf(k) >= 0) continue;
            w.currentConfigGroup = path;
            if (String(w.readConfig(k)) !== node.vals[i][1]) { w.writeConfig(k, node.vals[i][1]); fixed.push(path.join("/") + ":" + k); }
        }
        for (var g = 0; g < node.kids.length; g++) {
            if (SKIP_GROUPS.indexOf(node.kids[g][0]) >= 0) continue;
            repair(w, path.concat([node.kids[g][0]]), node.kids[g][1], false, fixed);
        }
        w.currentConfigGroup = path;
    }

    var created = [], err = null, log = [], p = panelById(PANEL);
    if (!p) throw new Error("no such panel " + PANEL);
    p.currentConfigGroup = ["General"];
    var before = String(p.readConfig("AppletOrder"));
    try {
        var trees = [];
        for (var s = 0; s < SOURCES.length; s++) {
            var src = find(SOURCES[s]);
            if (!src) throw new Error("source " + SOURCES[s] + " not found");
            trees.push(snap(src, [])); src.currentConfigGroup = [];
        }
        var anchor = null, ws = p.widgets();
        for (var j = 0; j < ws.length; j++) if (ws[j].type === "org.kde.plasma.icontasks") anchor = ws[j];
        if (!anchor) throw new Error("no icontasks on panel " + PANEL);
        for (var i = 0; i < SOURCES.length; i++) {
            var w = p.addWidget("org.kde.plasma.systemmonitor");   // index is -1 right after the add
            created.push(w.id);
            w.index = anchor.index + 1 + i;                         // relative to the neighbour; reorders live
            write(w, [], trees[i], true);
            var rounds = [];
            for (var r = 0; r < 3; r++) { var fixed = []; repair(w, [], trees[i], true, fixed); if (!fixed.length) break; rounds.push(fixed); }
            w.currentConfigGroup = [];
            log.push({ id: w.id, src: SOURCES[i], index: w.index, repairRounds: rounds });
        }
    } catch (e) { err = String(e); }
    p.currentConfigGroup = ["General"];
    print(JSON.stringify({ panel: PANEL, created: created, before: before, after: String(p.readConfig("AppletOrder")), log: log, ms: Date.now() - t0, error: err }));
})();
