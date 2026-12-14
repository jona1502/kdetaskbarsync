// Read-only: AppletOrder and applet list of every panel, plus the screen mapping.
(function () {
    var out = [];
    var ps = panels();
    for (var i = 0; i < ps.length; i++) {
        var p = ps[i];
        p.currentConfigGroup = ["General"];
        var ws = p.widgets(), list = [];
        for (var j = 0; j < ws.length; j++) list.push({ id: ws[j].id, type: ws[j].type, index: ws[j].index });
        out.push({ panel: p.id, screen: p.screen, order: String(p.readConfig("AppletOrder")), widgets: list });
    }
    print(JSON.stringify(out));
})();
