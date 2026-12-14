// WRITES to the panel PANEL (never use on the master panel): adds one systemmonitor widget per entry of ORDER
// and places them right behind the icontasks widget of that panel, relative to it (not by absolute index).
// Expects: var PANEL = 104;  var N = 3;
// Prints the new ids immediately (also on error) so that the caller can clean up.
(function () {
    var created = [], err = null, log = [];
    var p = panelById(PANEL);
    if (!p) throw new Error("no such panel " + PANEL);
    p.currentConfigGroup = ["General"];
    var before = String(p.readConfig("AppletOrder"));
    try {
        for (var i = 0; i < N; i++) {
            var w = p.addWidget("org.kde.plasma.systemmonitor");
            created.push(w.id);
            log.push({ added: w.id, indexAfterAdd: w.index });
        }
        // Anchor = icontasks of this panel; its index is re-read every time (indexes shift while reordering).
        var anchor = null, ws = p.widgets();
        for (var j = 0; j < ws.length; j++) if (ws[j].type === "org.kde.plasma.icontasks") anchor = ws[j];
        if (!anchor) throw new Error("no icontasks on panel " + PANEL);
        var pos = anchor.index;
        for (var k = 0; k < created.length; k++) {
            var cw = null, all = p.widgets();
            for (var m = 0; m < all.length; m++) if (all[m].id === created[k]) cw = all[m];
            pos = anchor.index + 1 + k;
            cw.index = pos;
            log.push({ moved: cw.id, wanted: pos, indexNow: cw.index });
        }
    } catch (e) { err = String(e); }
    p.currentConfigGroup = ["General"];
    var result = { panel: PANEL, created: created, before: before, after: String(p.readConfig("AppletOrder")), log: log, error: err };
    print(JSON.stringify(result));
})();
