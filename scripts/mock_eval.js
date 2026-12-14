#!/usr/bin/env node
// Dev helper: runs src/sync.js against a mocked Plasma scripting API (no plasmashell needed).
//   node scripts/mock_eval.js <scenario.json> <prelude>... [--dump]
// <prelude> are literal JS lines prepended to the script, e.g. 'var MODE = "status";'.
// Scenario: { "version": "6.8.4", "panels": [ { "id": 1, "screen": 0, "widgets": [ { "id": 2, "type": "...", "config": { "key": "string" | ["list"] } } ] } ] }
// Optional "index" per widget = layout position (w.index); defaults to the position in "widgets", so widgets() order (by id) can differ from layout order.
// Nested config (systemmonitor): widgets may also carry "rootKeys" and "groups" (tree of { keys, groups }); General is the "config" map.
// Prints the script's single JSON line; --dump also prints each widget's final config to stderr.
// SYNC_JS=<file> runs another version of the script (e.g. `git show origin/main:src/sync.js`).
// Also usable as a module: run(scenario, prelude) -> { result, store, trees, writes }  (see mock_selftest.js).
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
    function mkWidget(wd, defaultIndex) {
        const root = mkNode({ keys: wd.rootKeys, groups: wd.groups });
        root.groups.General = { keys: JSON.parse(JSON.stringify(wd.config || {})), groups: {} };
        store[wd.id] = root.groups.General.keys;
        trees[wd.id] = root;
        const w = {
            id: wd.id, type: wd.type, index: wd.index === undefined ? defaultIndex : wd.index, currentConfigGroup: [],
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
    const panelObjs = scenario.panels.map(pd => {
        const ws = pd.widgets.map((wd, i) => mkWidget(wd, i));   // layout position defaults to the position in the scenario
        return { id: pd.id, screen: pd.screen, widgets: () => ws };
    });
    let out = null;
    const sandbox = { panels: () => panelObjs, applicationVersion: scenario.version || "mock", print: s => { out = s; } };
    vm.runInNewContext(prelude + "\n" + src, sandbox);
    return { result: JSON.parse(out), raw: out, store: JSON.parse(JSON.stringify(store)), trees: JSON.parse(JSON.stringify(trees)), writes: JSON.parse(JSON.stringify(writes)) };   // cloned: arrays written by the script live in another realm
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
