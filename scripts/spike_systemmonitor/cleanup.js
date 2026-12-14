// WRITES: removes exactly the widgets listed in IDS from the panels listed in PANELS (only the spike's own widgets).
// Refuses to touch anything else: ids on the master panel or ids that are not systemmonitor widgets are skipped.
// Expects: var IDS = [..];  var PANELS = [104, 79];
(function () {
    var removed = [], skipped = [];
    for (var pi = 0; pi < PANELS.length; pi++) {
        var p = panelById(PANELS[pi]);
        if (!p) continue;
        var ws = p.widgets();
        for (var j = 0; j < ws.length; j++) {
            var w = ws[j];
            if (IDS.indexOf(w.id) < 0) continue;
            if (w.type !== "org.kde.plasma.systemmonitor") { skipped.push(w.id); continue; }
            removed.push(w.id);
            w.remove();
        }
    }
    var after = {};
    for (var q = 0; q < PANELS.length; q++) {
        var pp = panelById(PANELS[q]);
        if (pp) { pp.currentConfigGroup = ["General"]; after[PANELS[q]] = String(pp.readConfig("AppletOrder")); }
    }
    print(JSON.stringify({ removed: removed, skipped: skipped, after: after }));
})();
