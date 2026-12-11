#!/usr/bin/env node
// Self-test of src/sync.js (DESIRED / EXPECT / TARGETS, legacy path) against the mocked scripting API.  Run: node scripts/mock_selftest.js
"use strict";
const assert = require("assert"), fs = require("fs"), path = require("path");
const { run } = require("./mock_eval.js");
const scenario = () => JSON.parse(fs.readFileSync(path.join(__dirname, "..", "tests", "fixtures", "mock_scenario.json"), "utf8"));
const MODE = m => 'var MODE = "' + m + '";';
const ICON = "org.kde.plasma.icontasks", TRAY = "org.kde.plasma.systemtray";
const find = (r, panel, type) => r.results.find(x => x.panel === panel && x.type === type);

// DESIRED = what the primary (panel 10) looks like
const primary = run(scenario(), MODE("status")).result;
const desired = {};
for (const x of primary.results) if (x.status === "master") desired[x.type] = x.config;
const D = "var DESIRED = " + JSON.stringify(desired) + ";";

// status relative to DESIRED: equivalent launcher spelling on panel 20 is in sync, the primary itself too
let r = run(scenario(), MODE("status") + "\n" + D).result;
assert.strictEqual(r.baseline, "desired");
assert.strictEqual(find(r, 10, ICON).status, "in_sync");
assert.strictEqual(find(r, 20, ICON).status, "in_sync");
assert.strictEqual(find(r, 20, ICON).fp, find(r, 10, ICON).fp);
assert.strictEqual(find(r, 20, TRAY).status, "differs");
assert.strictEqual(find(r, 30, ICON).status, "differs");
assert.strictEqual(find(r, 30, TRAY).status, "missing");
assert.ok(!r.results.some(x => x.status === "master"));

// only the icontasks in DESIRED: the tray widgets have no baseline
const onlyIcon = "var DESIRED = " + JSON.stringify({ [ICON]: desired[ICON] }) + ";";
r = run(scenario(), MODE("status") + "\n" + onlyIcon).result;
assert.strictEqual(find(r, 10, TRAY).status, "no_baseline");
assert.ok(find(r, 10, TRAY).fp);
assert.strictEqual(find(r, 30, TRAY), undefined);

// sync writes participants whose canon differs, also on screen 0, never an equivalent spelling
let s = run(scenario(), MODE("sync") + "\n" + D);
assert.deepStrictEqual(find(s.result, 20, ICON).changedKeys, []);
assert.deepStrictEqual(s.store[21].launchers, scenario().panels[1].widgets[0].config.launchers, "equivalent spelling untouched");
assert.strictEqual(find(s.result, 20, TRAY).verifiedInSync, true);
assert.deepStrictEqual(find(s.result, 30, ICON).changedKeys.sort(), ["launchers", "maxStripes", "sortingStrategy"]);
assert.deepStrictEqual(s.store[31].launchers, scenario().panels[0].widgets[0].config.launchers, "raw baseline strings are written");
assert.strictEqual(find(s.result, 30, ICON).verifiedInSync, true);

// a second participant on screen 0 is written too (desired mode only)
const sc = scenario();
sc.panels.push({ id: 50, screen: 0, widgets: [{ id: 51, type: ICON, config: { launchers: ["applications:other.desktop"] } }] });
s = run(sc, MODE("sync") + "\n" + D);
assert.ok(find(s.result, 50, ICON).changedKeys.includes("launchers"));
assert.deepStrictEqual(s.store[51].launchers, sc.panels[0].widgets[0].config.launchers);
s = run(sc, MODE("sync"));   // legacy: skipped
assert.ok(s.result.skipped.some(x => x.panel === 50));
assert.deepStrictEqual(s.store[51].launchers, ["applications:other.desktop"]);

// TARGETS restrict the writes, other panels are only read
s = run(scenario(), MODE("sync") + "\n" + D + "\nvar TARGETS = [30];");
assert.deepStrictEqual(find(s.result, 20, TRAY).changedKeys, []);
assert.strictEqual(find(s.result, 20, TRAY).notTargeted, true);
assert.strictEqual(find(s.result, 20, TRAY).status, "differs");
assert.ok(find(s.result, 30, ICON).changedKeys.length);
s = run(scenario(), MODE("sync") + "\n" + D + "\nvar TARGETS = [];");
assert.ok(s.result.results.every(x => x.changedKeys.length === 0));

// EXPECT: matching fp writes, a wrong fp skips the widget and reports stale
const fp31 = find(primary, 30, ICON).fp;
s = run(scenario(), MODE("sync") + "\n" + D + '\nvar EXPECT = {"31": ' + JSON.stringify(fp31) + "};");
assert.ok(find(s.result, 30, ICON).changedKeys.length);
assert.strictEqual(find(s.result, 30, ICON).stale, undefined);
s = run(scenario(), MODE("sync") + "\n" + D + '\nvar EXPECT = {"31": "{}"};');
assert.strictEqual(find(s.result, 30, ICON).stale, true);
assert.deepStrictEqual(find(s.result, 30, ICON).changedKeys, []);
assert.deepStrictEqual(s.store[31], scenario().panels[2].widgets[0].config, "stale widget untouched");
assert.ok(find(s.result, 20, TRAY).changedKeys.length, "widgets without an EXPECT entry are written");

// reorder: a pure reorder of launchers is applied live (remove all, re-insert, flip showOnlyMinimized); nothing else is written
const re = scenario();
re.panels[1].widgets[0].config.launchers = ["applications:firefox.desktop", "applications:org.kde.konsole.desktop", "preferred://filemanager",
    "[a-uuid,b-uuid]\napplications:kate.desktop", "applications:x.desktop?foo=1&bar=2"];
const baseL = scenario().panels[0].widgets[0].config.launchers;
let p = run(re, MODE("sync") + "\n" + D);
assert.deepStrictEqual(find(p.result, 20, ICON).reorderOnlyKeys, ["launchers"]);
assert.deepStrictEqual(find(p.result, 20, ICON).changedKeys, ["launchers"]);
assert.deepStrictEqual(p.writes.filter(x => x.id === 21), [
    { id: 21, key: "launchers", value: [] },
    { id: 21, key: "launchers", value: baseL },
    { id: 21, key: "showOnlyMinimized", value: true },
    { id: 21, key: "showOnlyMinimized", value: false },
], "remove all, re-insert the baseline list, flip the filter and flip it back");
assert.deepStrictEqual(p.store[21].launchers, baseL, "the full baseline list is written (raw strings)");
assert.strictEqual(find(p.result, 20, ICON).verifiedInSync, true);
p = run(re, MODE("sync") + "\n" + D + "\nvar TARGETS = [30];");
assert.ok(!p.writes.some(x => x.id === 21), "an untargeted reorder is not applied");
// the user's showOnlyMinimized is restored, not forced to false
const keep = JSON.parse(JSON.stringify(re));
keep.panels[1].widgets[0].config.showOnlyMinimized = "true";
p = run(keep, MODE("sync") + "\n" + D);
assert.deepStrictEqual(p.writes.filter(x => x.id === 21 && x.key === "showOnlyMinimized").map(x => x.value), [false, true]);
// a non-reorder change (other entries) is a plain write, no flip; the same holds for the legacy path
p = run(scenario(), MODE("sync") + "\n" + D);
assert.deepStrictEqual(p.writes.filter(x => x.id === 31 && x.key === "launchers").length, 1);
assert.ok(!p.writes.some(x => x.key === "showOnlyMinimized"));
// legacy path (no DESIRED) applies a pure reorder live too
const leg = scenario();
leg.panels[1].widgets[0].config.launchers = baseL.slice().reverse();   // raw strings: the legacy diff compares them as they are
p = run(leg, MODE("sync"));
assert.deepStrictEqual(p.writes.filter(x => x.id === 21).map(x => x.key), ["launchers", "launchers", "showOnlyMinimized", "showOnlyMinimized"]);
assert.deepStrictEqual(p.store[21].launchers, baseL);
// status never writes; the old prepare_reorder mode is gone
p = run(re, MODE("status") + "\n" + D);
assert.strictEqual(p.writes.length, 0, "status writes nothing");
assert.ok(!find(p.result, 20, ICON).reorderOnlyKeys);
assert.throws(() => run(re, MODE("prepare_reorder") + "\n" + D), /MODE must be/);

// legacy callers: no DESIRED, no changes in behaviour
r = run(scenario(), MODE("status")).result;
assert.strictEqual(r.baseline, "master");
assert.strictEqual(find(r, 10, ICON).status, "master");
assert.deepStrictEqual(r.primary, { panel: 10, screen: 0 });

// no screen-0 panel: primary and master are null and nothing is written; no panels at all: the script throws
const none = scenario();
none.panels = none.panels.filter(x => x.screen !== 0);
s = run(none, MODE("sync"));
assert.strictEqual(s.result.primary, null);
assert.strictEqual(s.result.master, null);
assert.ok(s.result.results.every(x => x.changedKeys.length === 0));
s = run(none, MODE("sync") + "\n" + D);
assert.strictEqual(s.result.primary, null);
assert.ok(find(s.result, 30, ICON).changedKeys.length, "desired mode does not depend on a primary");
assert.throws(() => run({ panels: [] }, MODE("status")), /no panels/);

console.log("mock_selftest: ok");
