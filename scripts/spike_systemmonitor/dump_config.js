// Read-only: recursive dump of the nested config (groups, keys, string values) of the widgets listed in IDS.
// Expects: var IDS = [243, 244, 245];
(function () {
    function copyList(v) { var r = []; if (v === null || v === undefined) return r; for (var i = 0; i < v.length; i++) r.push(String(v[i])); return r; }
    // Recursive: groupPath is the nested group path, e.g. ["FaceGrid","Sensors"].
    function dump(w, groupPath) {
        w.currentConfigGroup = groupPath;
        var keys = copyList(w.configKeys), subs = copyList(w.configGroups);
        var vals = {};
        for (var i = 0; i < keys.length; i++) vals[keys[i]] = String(w.readConfig(keys[i]));   // never readConfig(k, []) here
        var node = { keys: keys, vals: vals, groups: {} };
        for (var g = 0; g < subs.length; g++) node.groups[subs[g]] = dump(w, groupPath.concat([subs[g]]));
        w.currentConfigGroup = groupPath;   // restore (children moved it)
        return node;
    }
    var res = {};
    var ps = panels();
    for (var p = 0; p < ps.length; p++) {
        var ws = ps[p].widgets();
        for (var j = 0; j < ws.length; j++) {
            var w = ws[j];
            if (IDS.indexOf(w.id) < 0) continue;
            res[w.id] = { panel: ps[p].id, type: w.type, index: w.index, config: dump(w, []) };
            w.currentConfigGroup = [];
        }
    }
    print(JSON.stringify(res));
})();
