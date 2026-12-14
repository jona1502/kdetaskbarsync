// WRITES: copies the nested config of source widgets (read-only, may live on the master panel) onto freshly created widgets.
// Expects: var MAP = { "<dst id>": <src id>, ... };   (dst widgets must exist on a non-master panel)
// Rules learned in the spike: values are read as String(readConfig(k)) and written back verbatim as strings (never arrays);
// Appearance (chartFace) is written before the face-specific groups; ConfigDialog, popupWidth, popupHeight, CurrentPreset are skipped.
// Gotcha: writing <FaceGrid>/Appearance/chartFace synchronously overwrites the top-level Appearance/chartFace as well.
// Hence a verify-and-repair pass after the write: every key is read back, rewritten if it differs (up to 3 rounds), repairs are reported.
(function () {
    var SKIP_GROUPS = ["ConfigDialog"];
    var SKIP_KEYS_TOP = ["popupWidth", "popupHeight", "CurrentPreset"];
    function copyList(v) { var r = []; if (v === null || v === undefined) return r; for (var i = 0; i < v.length; i++) r.push(String(v[i])); return r; }
    function find(id) {
        var ps = panels();
        for (var i = 0; i < ps.length; i++) { var ws = ps[i].widgets(); for (var j = 0; j < ws.length; j++) if (ws[j].id === id) return ws[j]; }
        return null;
    }
    // Snapshot the source tree first (pure reads), then write; avoids interleaving reads and writes.
    function snap(w, path) {
        w.currentConfigGroup = path;
        var keys = copyList(w.configKeys), subs = copyList(w.configGroups), vals = [];
        for (var i = 0; i < keys.length; i++) vals.push([keys[i], String(w.readConfig(keys[i]))]);
        var kids = [];
        for (var g = 0; g < subs.length; g++) kids.push([subs[g], snap(w, path.concat([subs[g]]))]);
        return { vals: vals, kids: kids };
    }
    function write(w, path, node, top, count) {
        w.currentConfigGroup = path;
        for (var i = 0; i < node.vals.length; i++) {
            if (top && SKIP_KEYS_TOP.indexOf(node.vals[i][0]) >= 0) continue;
            w.writeConfig(node.vals[i][0], node.vals[i][1]);
            count.n++;
        }
        var kids = node.kids.slice();
        kids.sort(function (a, b) { return (b[0] === "Appearance" ? 1 : 0) - (a[0] === "Appearance" ? 1 : 0); });   // Appearance first
        for (var g = 0; g < kids.length; g++) {
            if (SKIP_GROUPS.indexOf(kids[g][0]) >= 0) continue;
            write(w, path.concat([kids[g][0]]), kids[g][1], false, count);
        }
        w.currentConfigGroup = path;
    }
    // Compares dst against the snapshot, rewrites differing keys; returns the list of repaired "group/path:key".
    function repair(w, path, node, top, fixed) {
        w.currentConfigGroup = path;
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
    var res = {};
    for (var dstId in MAP) {
        var src = find(MAP[dstId]), dst = find(Number(dstId));
        if (!src || !dst) { res[dstId] = "missing widget"; continue; }
        var tree = snap(src, []);
        src.currentConfigGroup = [];
        var count = { n: 0 };
        write(dst, [], tree, true, count);
        var repairs = [];
        for (var round = 0; round < 3; round++) {
            var fixed = [];
            repair(dst, [], tree, true, fixed);
            if (fixed.length === 0) break;
            repairs.push(fixed);
        }
        dst.currentConfigGroup = [];
        res[dstId] = { written: count.n, repairRounds: repairs };
    }
    print(JSON.stringify(res));
})();
