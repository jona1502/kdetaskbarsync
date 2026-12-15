#!/usr/bin/env node
// Dev helper: runs src/sync.js against a mocked Plasma scripting API (no plasmashell needed).
//   node scripts/mock_eval.js <scenario.json> <prelude>... [--dump]
// <prelude> are literal JS lines prepended to the script, e.g. 'var MODE = "status";'.
// Scenario: { "version": "6.8.4", "panels": [ { "id": 1, "screen": 0, "widgets": [ { "id": 2, "type": "...", "config": { "key": "string" | ["list"] } } ] } ] }
// Optional "index" per widget = layout position (w.index); defaults to the position in "widgets", so widgets() order (by id) can differ from layout order.
// Nested config (systemmonitor): widgets may also carry "rootKeys" and "groups" (tree of { keys, groups }); General is the "config" map.
// panel.addWidget(type) creates a widget (new id above all existing ones, index -1 = not in the layout yet; systemmonitor starts with
// CurrentPreset and Appearance|chartFace = piechart like in Plasma). Setting w.index inserts the widget into its panel's layout at that
// position (others shift) or moves it there. A panel with "failAdd": "<message>" throws that message from addWidget.
// w.remove() takes the widget out of its panel: widgets() no longer lists it and the layout closes the gap (the widgets behind it move up).
// Plasma is lazier (docs/systemmonitor-findings.md: AppletOrder still lists a removed widget for < 1 s): a panel with "ghostRemove": true
// simulates that, widgets() keeps listing the removed widget (with its old index, nothing shifts) and it is only flagged removed.
// A panel with "failRemove": "<message>" throws that message from remove().
// Prints the script's single JSON line; --dump also prints each widget's final config to stderr.
// SYNC_JS=<file> runs another version of the script (e.g. `git show origin/main:src/sync.js`).
// Also usable as a module: run(scenario, prelude) -> { result, store, trees, writes, layouts, added, removed }  (see mock_selftest.js);
// layouts: panel id -> widget ids in layout order (removed widgets excluded), added: ids created by addWidget, removed: ids removed by
// w.remove() (in call order), final: the end state as a scenario (feed it to run() again).
"use strict";
const fs = require("fs"), path = require("path"), vm = require("vm");

function run(scenario, prelude) {
    const src = fs.readFileSync(process.env.SYNC_JS || path.join(__dirname, "..", "src", "sync.js"), "utf8");
    const store = {};   // widget id -> General keys { key: string | array } (what legacy code paths read and write)
    const trees = {};   // widget id -> config tree { keys, groups }; the "General" group shares its keys object with `store`
    const writes = [];  // every writeConfig call in order: { id, key, value }, plus `group` ("A/B") unless the group is [General]
    // Scenario widget: { id, type, config: {General keys}, rootKeys: {keys of the root group}, groups: { Name: { keys: {..}, groups: {..} } } }
    function mkNode(n) {
        const node = { keys: JSON.parse(JSON.stringify((n && n.keys) || {})), groups: {} };
        for (const g of Object.keys((n && n.groups) || {})) node.groups[g] = mkNode(n.groups[g]);
        return node;
    }
    const added = [];   // ids created by addWidget
    const removed = []; // ids removed by w.remove(), in call order
    // `siblings` is the panel's widget array (shared, so setting an index can reorder the layout); `pd` is the panel's scenario entry
    function mkWidget(wd, defaultIndex, siblings, pd) {
        const root = mkNode({ keys: wd.rootKeys, groups: wd.groups });
        root.groups.General = { keys: JSON.parse(JSON.stringify(wd.config || {})), groups: {} };
        store[wd.id] = root.groups.General.keys;
        trees[wd.id] = root;
        let index = wd.index === undefined ? defaultIndex : wd.index;
        const w = {
            id: wd.id, type: wd.type, currentConfigGroup: [],
            get index() { return index; },
            set index(i) {   // insert into / move within the layout of the panel; the others shift
                const inLayout = siblings.filter(x => x !== w && x.index >= 0).sort((a, b) => a.index - b.index);
                inLayout.splice(Math.max(0, Math.min(Number(i), inLayout.length)), 0, w);
                inLayout.forEach((x, n) => x.setIndex(n));
            },
            setIndex(i) { index = i; },
            removed: false,
            remove() {
                if (pd.failRemove) throw new Error(pd.failRemove);
                if (w.removed) throw new Error("widget " + wd.id + " is already removed");
                w.removed = true; removed.push(wd.id);
                if (pd.ghostRemove) return;   // still listed, nothing shifts
                siblings.splice(siblings.indexOf(w), 1);
                siblings.filter(x => x.index >= 0).sort((a, b) => a.index - b.index).forEach((x, n) => x.setIndex(n));   // the gap closes
            },
            node(create) {   // the node of currentConfigGroup (null if it does not exist and create is false)
                let n = root;
                for (const g of w.currentConfigGroup) {
                    if (!n.groups[g]) { if (!create) return null; n.groups[g] = { keys: {}, groups: {} }; }
                    n = n.groups[g];
                }
                return n;
            },
            get configKeys() { const n = w.node(false); return n ? Object.keys(n.keys) : []; },
            get configGroups() { const n = w.node(false); return n ? Object.keys(n.groups) : []; },
            readConfig(k, def) {
                const n = w.node(false), v = n ? n.keys[k] : undefined;
                if (Array.isArray(def)) return v === undefined ? def : Array.isArray(v) ? v.slice() : v === "" ? [] : v.split(",");
                if (v === undefined) return def === undefined ? "" : def;
                return Array.isArray(v) ? v.join(",") : v;
            },
            writeConfig(k, v) {
                const path = w.currentConfigGroup.slice(), val = Array.isArray(v) ? v.slice() : v;
                const rec = { id: wd.id, key: k, value: val };
                if (path.length !== 1 || path[0] !== "General") rec.group = path.join("/");
                writes.push(rec);
                w.node(true).keys[k] = Array.isArray(val) ? val.slice() : val;
                // plasma quirk (docs/systemmonitor-findings.md): writing chartFace of a nested Appearance group also overwrites the top-level one
                if (k === "chartFace" && path.length > 1 && path[path.length - 1] === "Appearance") {
                    if (!root.groups.Appearance) root.groups.Appearance = { keys: {}, groups: {} };
                    root.groups.Appearance.keys.chartFace = val;
                }
            },
        };
        return w;
    }
    let nextId = 1 + Math.max(0, ...scenario.panels.flatMap(pd => pd.widgets.map(wd => wd.id)));
    const panelObjs = scenario.panels.map(pd => {
        const ws = [];
        pd.widgets.forEach((wd, i) => ws.push(mkWidget(wd, i, ws, pd)));   // layout position defaults to the position in the scenario
        return {
            id: pd.id, screen: pd.screen, widgets: () => ws.slice(),
            addWidget(type) {
                if (pd.failAdd) throw new Error(pd.failAdd);
                const wd = { id: nextId++, type, index: -1 };
                if (type === "org.kde.plasma.systemmonitor") { wd.rootKeys = { CurrentPreset: type }; wd.groups = { Appearance: { keys: { chartFace: "org.kde.ksysguard.piechart" } } }; }
                const w = mkWidget(wd, -1, ws, pd);
                ws.push(w); added.push(w.id);
                return w;
            },
        };
    });
    let out = null;
    const sandbox = { panels: () => panelObjs, applicationVersion: scenario.version || "mock", print: s => { out = s; } };
    vm.runInNewContext(prelude + "\n" + src, sandbox);
    const layouts = {};
    for (const p of panelObjs) layouts[p.id] = p.widgets().filter(w => w.index >= 0 && !w.removed).sort((a, b) => a.index - b.index).map(w => w.id);
    const final = { version: scenario.version || "mock", panels: panelObjs.map(p => ({ id: p.id, screen: p.screen, widgets: p.widgets().filter(w => !w.removed).sort((a, b) => (a.index < 0) - (b.index < 0) || a.index - b.index || a.id - b.id).map(w => {
        const groups = Object.assign({}, trees[w.id].groups); delete groups.General;
        return JSON.parse(JSON.stringify({ id: w.id, type: w.type, index: w.index, config: store[w.id], rootKeys: trees[w.id].keys, groups }));
    }) })) };
    return { result: JSON.parse(out), raw: out, store: JSON.parse(JSON.stringify(store)), trees: JSON.parse(JSON.stringify(trees)), writes: JSON.parse(JSON.stringify(writes)), layouts, added, removed, final };   // cloned: arrays written by the script live in another realm
}
module.exports = { run };

if (require.main === module) {
    const args = process.argv.slice(2);
    const dump = args.includes("--dump");
    const rest = args.filter(a => a !== "--dump");
    const { raw, store } = run(JSON.parse(fs.readFileSync(rest[0], "utf8")), rest.slice(1).join("\n"));
    console.log(raw);
    if (dump) console.error(JSON.stringify(store, null, 1));
}
