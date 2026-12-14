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
assert.deepStrictEqual(find(s.result, 30, ICON).changedKeys.sort(), ["launchers", "maxStripes"], "sortingStrategy 1 is the default, panel 30 lacking it is no difference");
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
const flips = p.writes.filter(x => x.id === 21 && x.key === "showOnlyMinimized").map(x => x.value);
assert.deepStrictEqual(flips.slice(0, 2), [false, true], "flip, then restore the user's value");
assert.strictEqual(p.store[21].showOnlyMinimized, "false", "the baseline lacks the key (default), so the target is written back to it afterwards");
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

// known defaults: an explicit default equals a missing key (both directions, both paths), a non-default is written back
// panel 20 with extra keys; its launchers are made raw-identical to the primary's so the legacy diff only sees the keys
const withKeys = cfg => { const sc = scenario(); Object.assign(sc.panels[1].widgets[0].config, { launchers: sc.panels[0].widgets[0].config.launchers }, cfg); return sc; };
const dflt = { showOnlyMinimized: "false", separateLaunchers: "true", sortingStrategy: "1" };
for (const pre of [MODE("status") + "\n" + D, MODE("status")]) {
    r = run(withKeys(dflt), pre).result;
    assert.strictEqual(find(r, 20, ICON).status, "in_sync", "explicit defaults on the target: " + pre);
    assert.strictEqual(find(r, 20, ICON).fp, find(r, 10, ICON).fp);
}
// and the other way round: the baseline carries the default, the target lacks the key
const baseDefault = scenario();
baseDefault.panels[0].widgets[0].config.showOnlyMinimized = "false";
baseDefault.panels[1].widgets[0].config.launchers = baseDefault.panels[0].widgets[0].config.launchers;
delete baseDefault.panels[1].widgets[0].config.sortingStrategy;
baseDefault.panels[0].widgets[0].config.sortingStrategy = "1";
r = run(baseDefault, MODE("status")).result;
assert.strictEqual(find(r, 20, ICON).status, "in_sync");
// a non-default scalar on the target is written back to the default, other keys are never treated as defaults
for (const pre of [MODE("sync") + "\n" + D, MODE("sync")]) {
    const odd = withKeys({ showOnlyMinimized: "true", separateLaunchers: "false", sortingStrategy: "0" });
    s = run(odd, pre);
    assert.deepStrictEqual(find(s.result, 20, ICON).changedKeys, ["separateLaunchers", "showOnlyMinimized", "sortingStrategy"], pre);
    assert.deepStrictEqual([s.store[21].showOnlyMinimized, s.store[21].separateLaunchers, s.store[21].sortingStrategy], ["false", "true", "1"]);
    assert.strictEqual(find(s.result, 20, ICON).verifiedInSync, true);
}
r = run(withKeys({ maxStripes: "1", somethingElse: "false" }), MODE("status") + "\n" + D).result;
assert.strictEqual(find(r, 20, ICON).status, "differs", "only the known keys count as defaults");
// a live reorder leaves showOnlyMinimized=false behind; that must not look like a difference afterwards
s = run(re, MODE("sync") + "\n" + D);
assert.strictEqual(s.store[21].showOnlyMinimized, false);
const after = scenario();
after.panels[1].widgets[0].config = s.store[21];
r = run(after, MODE("status") + "\n" + D).result;
assert.strictEqual(find(r, 20, ICON).status, "in_sync");

// fp mode: read-only, one {panel, screen, type, widget, fp} per participant widget, fp identical to the fp of a status result
p = run(scenario(), MODE("fp"));
assert.strictEqual(p.writes.length, 0, "fp mode writes nothing");
assert.strictEqual(p.result.mode, "fp");
assert.deepStrictEqual(p.result.errors, []);
const statusAll = run(scenario(), MODE("status") + "\n" + D).result.results.filter(x => x.widget !== null);
assert.strictEqual(p.result.results.length, statusAll.length, "one entry per widget; screen -1 panels are not participants");
assert.strictEqual(p.result.results.length, 7);
for (const x of statusAll) {
    const f = p.result.results.find(y => y.widget === x.widget);
    assert.ok(f, "widget " + x.widget);
    assert.deepStrictEqual([f.panel, f.screen, f.type], [x.panel, x.screen, x.type]);
    assert.strictEqual(f.fp, x.fp, "fp mode fp == status fp for widget " + x.widget);
}
const offscreen = scenario();
offscreen.panels[3].widgets.push({ id: 41, type: ICON, config: { launchers: ["applications:x.desktop"] } });
assert.ok(!run(offscreen, MODE("fp")).result.results.some(y => y.panel === 40), "a panel on screen -1 is skipped");
assert.strictEqual(find(p.result, 20, ICON).fp, find(primary, 10, ICON).fp, "equivalent spelling has the same fp");
assert.deepStrictEqual(Object.keys(p.result.results[0]).sort(), ["fp", "instance", "panel", "screen", "type", "widget"], "lean entries");

// launchers (kickoff): synced per type, [General] only; the migration flag is neither compared nor written
const KICK = "org.kde.plasma.kickoff";
r = run(scenario(), MODE("status") + "\n" + D).result;
assert.strictEqual(find(r, 10, KICK).status, "in_sync");
assert.strictEqual(find(r, 20, KICK).status, "differs", "icon and systemFavorites missing on panel 20");
assert.deepStrictEqual(find(r, 20, KICK).diffKeys, ["icon", "systemFavorites"], "favoritesPortedToKAstats is not a difference");
assert.strictEqual(find(r, 30, KICK).status, "missing");
assert.ok(!("favoritesPortedToKAstats" in find(r, 10, KICK).canon), "the flag is not part of the canon");
s = run(scenario(), MODE("sync") + "\n" + D);
assert.deepStrictEqual(find(s.result, 20, KICK).changedKeys, ["icon", "systemFavorites"]);
assert.deepStrictEqual(s.store[23].systemFavorites, ["suspend", "hibernate", "reboot", "shutdown"]);
assert.strictEqual(s.store[23].icon, "steam_icon_730");
assert.ok(!s.writes.some(x => x.key === "favoritesPortedToKAstats"), "the flag is never written");
assert.strictEqual(find(s.result, 20, KICK).verifiedInSync, true);
// the flag alone differing (or missing) is in sync; the fp ignores it
const flag = scenario();
delete flag.panels[1].widgets[2].config.favoritesPortedToKAstats;
flag.panels[1].widgets[2].config.icon = "steam_icon_730";
flag.panels[1].widgets[2].config.systemFavorites = "suspend,hibernate,reboot,shutdown";
for (const pre of [MODE("status") + "\n" + D, MODE("status")]) {
    r = run(flag, pre).result;
    assert.strictEqual(find(r, 20, KICK).status, "in_sync", pre);
    assert.strictEqual(find(r, 20, KICK).fp, find(r, 10, KICK).fp);
}
// systemFavorites is ordered: the same entries in another order differ and are written as a plain write (no live reorder, no flip)
const order = scenario();
order.panels[1].widgets[2].config = { icon: "steam_icon_730", systemFavorites: ["shutdown", "reboot", "hibernate", "suspend"] };
s = run(order, MODE("sync") + "\n" + D);
assert.deepStrictEqual(find(s.result, 20, KICK).changedKeys, ["systemFavorites"]);
assert.deepStrictEqual(s.store[23].systemFavorites, ["suspend", "hibernate", "reboot", "shutdown"]);
assert.deepStrictEqual(s.writes.filter(x => x.id === 23).length, 1, "one plain write, no remove/re-insert");
// a secondary launcher icon change differs from the baseline in both directions (the other panel's icon is written back)
const icon = scenario();
icon.panels[1].widgets[2].config.icon = "start-here";
s = run(icon, MODE("sync") + "\n" + D);
assert.strictEqual(s.store[23].icon, "steam_icon_730");
// the live reorder trick stays on the task managers: a launchers reorder on another type is a plain write
const kl = scenario();
kl.panels[0].widgets[2].config.launchers = ["a", "b"];
kl.panels[1].widgets[2].config.launchers = ["b", "a"];
s = run(kl, MODE("sync") + "\n" + D);
assert.deepStrictEqual(s.writes.filter(x => x.id === 23 && x.key === "launchers").length, 1);
assert.ok(!s.writes.some(x => x.id === 23 && x.key === "showOnlyMinimized"));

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

// ---- nested config groups (systemmonitor) ----
const SM = "org.kde.plasma.systemmonitor", NESTED = 'var WATCH_NESTED = true;';
const nestedScenario = () => JSON.parse(fs.readFileSync(path.join(__dirname, "..", "tests", "fixtures", "mock_nested_scenario.json"), "utf8"));
const byWidget = (r, id) => r.results.find(x => x.widget === id);

// not watched by default: no result, no read, nothing written
r = run(nestedScenario(), MODE("status")).result;
assert.ok(!r.results.some(x => x.type === SM), "systemmonitor is only read with WATCH_NESTED");
s = run(nestedScenario(), MODE("sync") + "\n" + D);
assert.ok(!s.result.results.some(x => x.type === SM));
assert.strictEqual(s.writes.filter(x => [12, 13, 14, 22].includes(x.id)).length, 0);

// recursive read: flat keys "Group/Sub|key", root keys "|key", skipped parts absent, values are scalar strings
const nr = run(nestedScenario(), MODE("status") + "\n" + NESTED + "\nvar DESIRED = {};");
assert.strictEqual(nr.writes.length, 0);
assert.deepStrictEqual(nr.result.errors, []);
const cpu = byWidget(nr.result, 12), gpu = byWidget(nr.result, 13);
assert.strictEqual(cpu.status, "no_baseline");
assert.deepStrictEqual(cpu.config.keys.slice().sort(), [
    "Appearance|chartFace", "Appearance|title",
    "SensorColors|cpu/all/averageTemperature", "SensorColors|cpu/all/usage",
    "SensorLabels|cpu/all/averageTemperature", "SensorLabels|cpu/all/usage",
    "Sensors|highPrioritySensorIds", "Sensors|totalSensors",
    "org.kde.ksysguard.textonly/General|groupByTotal"]);
assert.deepStrictEqual(cpu.config.vals["org.kde.ksysguard.textonly/General|groupByTotal"], { list: false, set: false, v: "true" });
assert.deepStrictEqual(cpu.config.vals["Sensors|highPrioritySensorIds"], { list: false, set: false, v: '["cpu/all/usage","cpu/all/averageTemperature"]' }, "JSON string, no list heuristic");
assert.deepStrictEqual(cpu.config.vals["SensorColors|cpu/all/usage"], { list: false, set: false, v: "61,174,233" }, "a comma is not a list here");
for (const x of [cpu, gpu, byWidget(nr.result, 14)]) {
    for (const k of x.config.keys) {
        assert.ok(!k.startsWith("ConfigDialog") && !k.includes("ConfigDialog/"), "ConfigDialog is skipped: " + k);
        assert.ok(!["|popupWidth", "|popupHeight", "|CurrentPreset"].includes(k), "skipped root key: " + k);
        assert.strictEqual(x.config.vals[k].list, false);
    }
    assert.strictEqual(Object.keys(x.canon).length, x.config.keys.length, "no value is empty");
}
assert.deepStrictEqual(cpu.canon["Sensors|highPrioritySensorIds"], ['["cpu/all/usage","cpu/all/averageTemperature"]']);
assert.deepStrictEqual(gpu.config.keys.filter(k => k.startsWith("FaceGrid")).sort(), [
    "FaceGrid/Appearance|chartFace", "FaceGrid/Appearance|showTitle", "FaceGrid/SensorColors|gpu/gpu0/fan1", "FaceGrid/Sensors|highPrioritySensorIds"], "stale nested groups are read");
assert.strictEqual(gpu.config.vals["FaceGrid/Sensors|highPrioritySensorIds"].v, '["gpu/gpu0/fan1"]');
assert.ok(gpu.config.keys.includes("Appearance|chartFace"));
// root keys are written "|key"; a group name with "/" or "|" is reported and skipped
const odd = nestedScenario();
odd.panels[0].widgets[1].rootKeys.someKey = "x";
odd.panels[0].widgets[1].groups["Bad/Name"] = { keys: { a: "1" } };
odd.panels[0].widgets[1].groups.Sub = { groups: { "p|q": { keys: { b: "2" } } }, keys: { c: "3" } };
let o = run(odd, MODE("status") + "\n" + NESTED + "\nvar DESIRED = {};").result;
assert.ok(byWidget(o, 12).config.keys.includes("|someKey"));
assert.ok(byWidget(o, 12).config.keys.includes("Sub|c"));
assert.ok(!byWidget(o, 12).config.keys.some(k => k.includes("Bad") || k.includes("p|q") || k.endsWith("|a") || k.endsWith("|b")));
assert.strictEqual(o.errors.length, 2);
assert.ok(o.errors.some(e => e.includes("Bad/Name")) && o.errors.some(e => e.includes("Sub/p|q")));
// the other types still read only [General]: output of the legacy scenario is unchanged with WATCH_NESTED
assert.strictEqual(run(scenario(), MODE("status") + "\n" + NESTED + "\n" + D).result.results.filter(x => x.type !== SM).length, 
    run(scenario(), MODE("status") + "\n" + D).result.results.length);
// fp mode reads nested types the same way as status
const nfp = run(nestedScenario(), MODE("fp") + "\n" + NESTED).result;
assert.strictEqual(nfp.results.find(x => x.widget === 12).fp, cpu.fp);
assert.ok(!run(nestedScenario(), MODE("fp")).result.results.some(x => x.type === SM));

// status relative to a nested DESIRED: a differing nested key differs, an equal widget is in sync
const sm = { [SM]: cpu.config };
const DN = "var DESIRED = " + JSON.stringify(sm) + ";";
r = run(nestedScenario(), MODE("status") + "\n" + NESTED + "\n" + DN).result;
assert.strictEqual(byWidget(r, 12).status, "in_sync");
assert.strictEqual(byWidget(r, 13).status, "differs");
assert.ok(byWidget(r, 13).diffKeys.includes("Appearance|title"));
assert.ok(byWidget(r, 13).diffKeys.includes("FaceGrid/Appearance|chartFace"), "extra keys of the target differ");
assert.strictEqual(byWidget(r, 22).status, "differs");
assert.deepStrictEqual(byWidget(r, 22).diffKeys.sort(), Object.keys(cpu.config.vals).sort(), "every baseline key differs from the fresh widget");
const one = nestedScenario();
one.panels[0].widgets[1].groups.Appearance.keys.title = "Processor";
r = run(one, MODE("status") + "\n" + NESTED + "\n" + DN).result;
assert.strictEqual(byWidget(r, 12).status, "differs");
assert.deepStrictEqual(byWidget(r, 12).diffKeys, ["Appearance|title"]);
// empty string == missing, also for nested keys
const empty = nestedScenario();
empty.panels[0].widgets[1].groups.Appearance.keys.extra = "";
r = run(empty, MODE("status") + "\n" + NESTED + "\n" + DN).result;
assert.strictEqual(byWidget(r, 12).status, "in_sync");
// the bare-name key tables never apply to nested keys: a nested key named like a launcher list or a default is a plain scalar
const tbl = nestedScenario();
Object.assign(tbl.panels[0].widgets[1].groups.Appearance.keys, { launchers: "applications:a.desktop?iconData=1", showOnlyMinimized: "false", favoritesPortedToKAstats: "true", extraItems: "b,a" });
r = run(tbl, MODE("status") + "\n" + NESTED + "\nvar DESIRED = {};").result;
const tc = byWidget(r, 12);
assert.deepStrictEqual(tc.canon["Appearance|launchers"], ["applications:a.desktop?iconData=1"]);
assert.deepStrictEqual(tc.canon["Appearance|showOnlyMinimized"], ["false"]);
assert.deepStrictEqual(tc.canon["Appearance|favoritesPortedToKAstats"], ["true"]);
assert.deepStrictEqual(tc.canon["Appearance|extraItems"], ["b,a"]);
assert.strictEqual(tc.config.vals["Appearance|extraItems"].list, false);

// sync writes nested keys: per group, Appearance first on every level, values as untouched strings, no read-only parts
s = run(nestedScenario(), MODE("sync") + "\n" + NESTED + "\n" + DN + "\nvar TARGETS = [20];");
let w22 = byWidget(s.result, 22);
assert.deepStrictEqual(w22.errors, undefined);
assert.strictEqual(w22.verifiedInSync, true);
assert.strictEqual(w22.repairedKeys, undefined, "nothing to repair without a nested chartFace");
assert.deepStrictEqual(w22.changedKeys.slice().sort(), Object.keys(cpu.config.vals).sort());
assert.ok(s.writes.filter(x => x.id === 22).every(x => typeof x.value === "string"), "only strings are written");
assert.ok(s.writes.filter(x => x.id === 22).every(x => x.group !== "General"), "never [General]");
const order22 = s.writes.filter(x => x.id === 22).map(x => (x.group || "") + "|" + x.key);
assert.deepStrictEqual(order22.slice(0, 2), ["Appearance|chartFace", "Appearance|title"], "Appearance first");
assert.strictEqual(order22[order22.length - 1], "org.kde.ksysguard.textonly/General|groupByTotal", "the first level group order follows Appearance, then by name");
assert.strictEqual(s.trees[22].groups.Sensors.keys.highPrioritySensorIds, '["cpu/all/usage","cpu/all/averageTemperature"]', "JSON string round-trips bit-identically");
assert.strictEqual(s.trees[22].groups["org.kde.ksysguard.textonly"].groups.General.keys.groupByTotal, "true");
assert.strictEqual(s.trees[22].groups.SensorColors.keys["cpu/all/usage"], "61,174,233");
assert.ok(!("ConfigDialog" in s.trees[22].groups) && !("popupWidth" in s.trees[22].groups), "skipped parts are not written");
assert.strictEqual(s.trees[22].keys.popupWidth, undefined);
assert.strictEqual(s.trees[22].keys.CurrentPreset, "org.kde.plasma.systemmonitor", "root key untouched");
assert.ok(!s.writes.some(x => x.id === 12 || x.id === 13), "other widgets untouched");
assert.ok(!s.writes.some(x => x.id === 21));
// a second status run is in sync, and a second sync writes nothing
const synced = nestedScenario();
synced.panels[1].widgets[1] = { id: 22, type: SM, config: {}, rootKeys: s.trees[22].keys, groups: s.trees[22].groups };
r = run(synced, MODE("status") + "\n" + NESTED + "\n" + DN).result;
assert.strictEqual(byWidget(r, 22).status, "in_sync");
assert.strictEqual(byWidget(r, 22).fp, byWidget(r, 12).fp);
assert.strictEqual(run(synced, MODE("sync") + "\n" + NESTED + "\n" + DN).writes.filter(x => x.id === 22).length, 0);

// the chartFace gotcha: writing FaceGrid/Appearance|chartFace overwrites Appearance|chartFace, the repair rewrites it
const gpuDesired = "var DESIRED = " + JSON.stringify({ [SM]: gpu.config }) + ";";
s = run(nestedScenario(), MODE("sync") + "\n" + NESTED + "\n" + gpuDesired + "\nvar TARGETS = [20];");
w22 = byWidget(s.result, 22);
assert.strictEqual(w22.verifiedInSync, true);
assert.deepStrictEqual(w22.repairedKeys, ["Appearance|chartFace"]);
const chart = s.writes.filter(x => x.id === 22 && x.key === "chartFace").map(x => (x.group || "") + "=" + x.value);
assert.deepStrictEqual(chart, ["Appearance=org.kde.ksysguard.textonly", "FaceGrid/Appearance=org.kde.ksysguard.linechart", "Appearance=org.kde.ksysguard.textonly"],
    "Appearance first, the nested write clobbers it, the repair writes it again");
assert.strictEqual(s.trees[22].groups.Appearance.keys.chartFace, "org.kde.ksysguard.textonly");
assert.strictEqual(s.trees[22].groups.FaceGrid.groups.Appearance.keys.chartFace, "org.kde.ksysguard.linechart", "the nested group stays");
assert.deepStrictEqual(s.trees[22].groups.FaceGrid.groups.Sensors.keys, { highPrioritySensorIds: '["gpu/gpu0/fan1"]' });
// the clobbered key is repaired even if it was not part of the diff (target already has the baseline's top-level chartFace)
const pre = nestedScenario();
pre.panels[1].widgets[1].groups.Appearance.keys.chartFace = "org.kde.ksysguard.textonly";
s = run(pre, MODE("sync") + "\n" + NESTED + "\n" + gpuDesired + "\nvar TARGETS = [20];");
assert.deepStrictEqual(byWidget(s.result, 22).repairedKeys, ["Appearance|chartFace"]);
assert.strictEqual(byWidget(s.result, 22).verifiedInSync, true);
assert.strictEqual(s.trees[22].groups.Appearance.keys.chartFace, "org.kde.ksysguard.textonly");
r = run({ version: "x", panels: [{ id: 10, screen: 0, widgets: [] }, { id: 20, screen: 1, widgets: [{ id: 22, type: SM, config: {}, rootKeys: s.trees[22].keys, groups: s.trees[22].groups }] }] },
    MODE("status") + "\n" + NESTED + "\n" + gpuDesired).result;
assert.strictEqual(byWidget(r, 22).status, "in_sync", "second status run is in sync");

// keys only on the target cannot be deleted: reported as unresolved, never written as ""
const extra = nestedScenario();
Object.assign(extra.panels[1].widgets[1].groups.Appearance.keys, { staleTitle: "old" });
extra.panels[1].widgets[1].groups.Stale = { keys: { x: "1" } };
s = run(extra, MODE("sync") + "\n" + NESTED + "\n" + DN + "\nvar TARGETS = [20];");
w22 = byWidget(s.result, 22);
assert.deepStrictEqual(w22.unresolvedKeys.sort(), ["Appearance|staleTitle", "Stale|x"]);
assert.ok(!s.writes.some(x => x.id === 22 && (x.key === "staleTitle" || x.key === "x" || x.value === "")), "no key is written as an empty string");
assert.strictEqual(s.trees[22].groups.Appearance.keys.staleTitle, "old");
assert.strictEqual(w22.verifiedInSync, true, "unresolved keys are not a write difference");
assert.strictEqual(w22.status, "differs");
// not targeted / stale: nested widgets are left alone like the others
s = run(nestedScenario(), MODE("sync") + "\n" + NESTED + "\n" + DN + "\nvar TARGETS = [10];");
assert.strictEqual(byWidget(s.result, 22).notTargeted, true);
assert.ok(!s.writes.some(x => x.id === 22));
s = run(nestedScenario(), MODE("sync") + "\n" + NESTED + "\n" + DN + '\nvar EXPECT = {"22": "{}"};');
assert.strictEqual(byWidget(s.result, 22).stale, true);
assert.ok(!s.writes.some(x => x.id === 22));
// legacy path (no DESIRED) compares per type, which would equalise the instances: the nested types are skipped even with WATCH_NESTED
for (const mode of ["status", "sync"]) {
    s = run(nestedScenario(), MODE(mode) + "\n" + NESTED);
    assert.ok(!s.result.results.some(x => x.type === SM), "legacy " + mode + ": no systemmonitor result");
    assert.strictEqual(s.writes.length, 0, "legacy " + mode + ": nothing written (the other types are in sync)");
}
// ... and they do not make a panel the master either
const smOnly = { version: "x", panels: [{ id: 10, screen: 0, widgets: [{ id: 11, type: SM, config: {} }] }, { id: 20, screen: 0, widgets: [{ id: 21, type: ICON, config: {} }] }] };
r = run(smOnly, MODE("status") + "\n" + NESTED).result;
assert.strictEqual(r.primary.panel, 20);

// instance ordinals follow the layout position (w.index), not the widgets() order (by id); index -1 (just added) comes last, by id
const layout = { version: "x", panels: [
    { id: 10, screen: 0, widgets: [
        { id: 11, type: SM, index: 2, config: {} }, { id: 12, type: SM, index: 0, config: {} }, { id: 13, type: SM, index: 1, config: {} },
        { id: 14, type: ICON, index: 3, config: {} }, { id: 15, type: SM, index: -1, config: {} }, { id: 16, type: SM, index: -1, config: {} } ] },
    { id: 20, screen: 1, widgets: [{ id: 21, type: SM, config: {} }, { id: 22, type: ICON, config: {} }, { id: 23, type: SM, config: {} }] } ] };
const ordinals = (res, panel, type) => res.results.filter(x => x.panel === panel && x.type === type).map(x => x.widget + ":" + x.instance).sort();
for (const mode of ["status", "fp"]) {
    r = run(layout, MODE(mode) + "\n" + NESTED + "\nvar DESIRED = {};").result;
    assert.deepStrictEqual(ordinals(r, 10, SM), ["11:2", "12:0", "13:1", "15:3", "16:4"], mode + ": ordinals follow w.index, unindexed last by id");
    assert.deepStrictEqual(ordinals(r, 10, ICON), ["14:0"], "every type counts on its own");
    assert.deepStrictEqual(ordinals(r, 20, SM), ["21:0", "23:1"], "the mock derives a missing index from the scenario order");
}
r = run(layout, MODE("status") + "\n" + NESTED).result;   // legacy: the master icontasks carries it too, systemmonitor is skipped
assert.strictEqual(r.results.find(x => x.status === "master" && x.type === ICON).instance, 0);
assert.ok(!r.results.some(x => x.type === SM));
s = run(layout, MODE("sync") + "\n" + NESTED + "\nvar DESIRED = {};");
assert.ok(s.result.results.every(x => typeof x.instance === "number"), "no_baseline results carry it as well");

// ---- logical keys "type#n": DESIRED is per instance ----
// master (10): three systemmonitor widgets with different config (CPU, GPU, RAM); panel 20: three with other titles; panel 30: only one
const sm3 = (ids, titles, tag = "s") => ids.map((id, i) => ({ id, type: SM, index: i, config: {}, rootKeys: { CurrentPreset: SM },
    groups: { Appearance: { keys: { chartFace: "org.kde.ksysguard.textonly", title: titles[i] } }, Sensors: { keys: { totalSensors: '["' + tag + i + '"]' } } } }));
const multi = () => ({ version: "x", panels: [
    { id: 10, screen: 0, widgets: sm3([11, 12, 13], ["CPU", "GPU", "RAM"]) },
    { id: 20, screen: 1, widgets: sm3([21, 22, 23], ["a", "b", "c"], "t") },
    { id: 30, screen: 2, widgets: sm3([31], ["z"], "u") } ] });
const m0 = run(multi(), MODE("status") + "\n" + NESTED + "\nvar DESIRED = {};").result;
const logical = {};
for (const x of m0.results) if (x.panel === 10) logical[x.type + "#" + x.instance] = x.config;
assert.deepStrictEqual(Object.keys(logical).sort(), [SM + "#0", SM + "#1", SM + "#2"]);
const DL = "var DESIRED = " + JSON.stringify(logical) + ";";
r = run(multi(), MODE("status") + "\n" + NESTED + "\n" + DL).result;
assert.deepStrictEqual([11, 12, 13].map(id => byWidget(r, id).status), ["in_sync", "in_sync", "in_sync"], "the master instances are not forced equal");
assert.deepStrictEqual([21, 22, 23].map(id => byWidget(r, id).status), ["differs", "differs", "differs"]);
assert.deepStrictEqual(byWidget(r, 22).diffKeys.sort(), ["Appearance|title", "Sensors|totalSensors"]);
assert.strictEqual(byWidget(r, 31).status, "differs");
assert.deepStrictEqual(r.results.filter(x => x.panel === 30 && x.status === "missing").map(x => x.instance), [1, 2], "instance-aware missing results");
assert.ok(r.results.filter(x => x.status === "missing").every(x => x.type === SM && x.widget === null));
// sync writes every instance from its own baseline; a second run is in sync and writes nothing
s = run(multi(), MODE("sync") + "\n" + NESTED + "\n" + DL);
assert.deepStrictEqual(s.result.errors, []);
for (const [id, i] of [[21, 0], [22, 1], [23, 2], [31, 0]]) {
    assert.strictEqual(s.trees[id].groups.Appearance.keys.title, ["CPU", "GPU", "RAM"][i], "widget " + id);
    assert.strictEqual(s.trees[id].groups.Sensors.keys.totalSensors, '["s' + i + '"]');
    assert.strictEqual(byWidget(s.result, id).verifiedInSync, true);
}
assert.ok(!s.writes.some(x => [11, 12, 13].includes(x.id)), "master widgets untouched");
const done = multi();
for (const pn of [1, 2]) for (const w of done.panels[pn].widgets) Object.assign(w, { rootKeys: s.trees[w.id].keys, groups: s.trees[w.id].groups });
r = run(done, MODE("status") + "\n" + NESTED + "\n" + DL).result;
assert.ok(r.results.filter(x => x.widget !== null).every(x => x.status === "in_sync"), "second run: in sync");
assert.strictEqual(run(done, MODE("sync") + "\n" + NESTED + "\n" + DL).writes.length, 0);
// ordinals follow the layout: swapping the layout position of two widgets swaps their baselines
const swapped = multi();
swapped.panels[1].widgets[0].index = 1; swapped.panels[1].widgets[1].index = 0;
s = run(swapped, MODE("sync") + "\n" + NESTED + "\n" + DL);
assert.strictEqual(s.trees[22].groups.Appearance.keys.title, "CPU", "widget 22 sits first now");
assert.strictEqual(s.trees[21].groups.Appearance.keys.title, "GPU");
// a bare type key is the fallback for instances without an entry of their own; an explicit key wins
const fb = "var DESIRED = " + JSON.stringify({ [SM]: logical[SM + "#2"], [SM + "#0"]: logical[SM + "#0"] }) + ";";
r = run(multi(), MODE("status") + "\n" + NESTED + "\n" + fb).result;
assert.strictEqual(byWidget(r, 11).status, "in_sync");
assert.strictEqual(byWidget(r, 13).status, "in_sync");
assert.strictEqual(byWidget(r, 12).status, "differs", "instance 1 falls back to the bare type (RAM)");
assert.strictEqual(r.results.filter(x => x.status === "missing").length, 0);
// a widget whose ordinal has no entry is no_baseline (never compared against a neighbour)
const part = "var DESIRED = " + JSON.stringify({ [SM + "#0"]: logical[SM + "#0"] }) + ";";
r = run(multi(), MODE("sync") + "\n" + NESTED + "\n" + part);
assert.strictEqual(byWidget(r.result, 12).status, "no_baseline");
assert.strictEqual(byWidget(r.result, 22).status, "no_baseline");
assert.ok(!r.writes.some(x => x.id === 22 || x.id === 23 || x.id === 32));
assert.strictEqual(r.trees[21].groups.Appearance.keys.title, "CPU");
// a logical key that exists on one panel only produces no writes and no error
const lonely = { version: "x", panels: [{ id: 10, screen: 0, widgets: sm3([11, 12, 13], ["CPU", "GPU", "RAM"]) }, { id: 20, screen: 1, widgets: [] }] };
s = run(lonely, MODE("sync") + "\n" + NESTED + "\n" + DL);
assert.strictEqual(s.writes.length, 0);
assert.deepStrictEqual(s.result.errors, []);
assert.deepStrictEqual(s.result.results.filter(x => x.panel === 20).map(x => [x.status, x.instance]), [["missing", 0], ["missing", 1], ["missing", 2]]);
// the other types are unaffected by the logical keys: a "type#0" key for icontasks matches the only icontasks widget
const lk = {}; for (const x of primary.results) if (x.status === "master") lk[x.type + "#0"] = x.config;
r = run(scenario(), MODE("status") + "\nvar DESIRED = " + JSON.stringify(lk) + ";").result;
assert.strictEqual(find(r, 20, ICON).status, "in_sync");
assert.strictEqual(find(r, 20, TRAY).status, "differs");
assert.strictEqual(find(r, 30, TRAY).status, "missing");
assert.strictEqual(find(r, 30, TRAY).instance, 0);

console.log("mock_selftest: ok");
