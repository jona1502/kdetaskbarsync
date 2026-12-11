#!/usr/bin/env node
// Dev helper: runs src/sync.js against a mocked Plasma scripting API (no plasmashell needed).
//   node scripts/mock_eval.js <scenario.json> <prelude>... [--dump]
// <prelude> are literal JS lines prepended to the script, e.g. 'var MODE = "status";'.
// Scenario: { "version": "6.8.4", "panels": [ { "id": 1, "screen": 0, "widgets": [ { "id": 2, "type": "...", "config": { "key": "string" | ["list"] } } ] } ] }
// Prints the script's single JSON line; --dump also prints each widget's final config to stderr.
"use strict";
const fs = require("fs"), path = require("path"), vm = require("vm");
const args = process.argv.slice(2);
const dump = args.includes("--dump");
const rest = args.filter(a => a !== "--dump");
const scenario = JSON.parse(fs.readFileSync(rest[0], "utf8"));
const prelude = rest.slice(1).join("\n");
const src = fs.readFileSync(path.join(__dirname, "..", "src", "sync.js"), "utf8");

const store = {};   // widget id -> { key: string | array }
function mkWidget(wd) {
    store[wd.id] = JSON.parse(JSON.stringify(wd.config || {}));
    const w = {
        id: wd.id, type: wd.type, currentConfigGroup: [],
        get configKeys() { return Object.keys(store[wd.id]); },
        readConfig(k, def) {
            const v = store[wd.id][k];
            if (Array.isArray(def)) return v === undefined ? def : Array.isArray(v) ? v.slice() : v === "" ? [] : v.split(",");
            if (v === undefined) return def === undefined ? "" : def;
            return Array.isArray(v) ? v.join(",") : v;
        },
        writeConfig(k, v) { store[wd.id][k] = Array.isArray(v) ? v.slice() : v; },
    };
    return w;
}
const panelObjs = scenario.panels.map(pd => {
    const ws = pd.widgets.map(mkWidget);
    return { id: pd.id, screen: pd.screen, widgets: () => ws };
});
let out = null;
const sandbox = { panels: () => panelObjs, applicationVersion: scenario.version || "mock", print: s => { out = s; } };
vm.runInNewContext(prelude + "\n" + src, sandbox);
console.log(out);
if (dump) console.error(JSON.stringify(store, null, 1));
