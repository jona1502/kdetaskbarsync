# Jeder Monitor als Quelle & Echtzeit-Umsortieren

Design für Phase 4 (siehe [PLAN.md](../PLAN.md)). Der bisherige Hauptmonitor-Modus bleibt wählbar.

## Ziel

Egal auf welchem Monitor man in der Taskleiste anheftet, löst oder umsortiert (oder den Tray ändert): Die Änderung wird überall übernommen („letzte Änderung gewinnt“). Umsortieren soll möglichst in Echtzeit an derselben Position erscheinen.

## Quellenerkennung

Die appletsrc ist eine Datei für alle Panels, inotify sagt also nicht, welches Panel sich geändert hat.

**Snapshot** des letzten übereinstimmenden Stands pro logischem Widget-Schlüssel `type#n` (Plugin-ID plus Instanz-Ordinal des Widgets unter den Widgets desselben Typs auf seinem Panel, nach Layout-Position; Version 2, ein Snapshot der Version 1 mit Schlüsseln pro Typ wird beim Laden im Speicher zu `type#0`, ohne die Datei zu schreiben) in `~/.local/state/kdetaskbarsync/snapshot.json`:
- canonical config (Vergleichsform, siehe unten)
- member widget ids (Widgets, die beim letzten Sync dabei waren)
- `pending`-Flag

Bei jeder Änderung gilt: Panels, deren Config vom canonical abweicht **und** deren Widget Mitglied ist, sind Kandidaten für die Quelle. Neue oder zurückkehrende Widgets (nicht Mitglied) sind nie Quelle, nur Ziel.

## Aufteilung Rust / JS

- Die Logik liegt in Rust als **reiner Planner** (Eingabe: gelesener Stand + Snapshot, Ausgabe: Plan), gut testbar.
- `sync.js` liest den Stand und wendet einen expliziten Sollzustand an (`DESIRED`).
- **Compare-and-Swap:** `EXPECT` enthält je Widget einen Fingerprint. Stimmt er beim Schreiben nicht mehr, meldet das Skript `stale`, und die App prüft neu.
- Optional `TARGETS`: nur diese Widgets beschreiben.

## Vergleichsform „canon“

- leer == fehlt
- bekannte Standardwerte der Taskleiste (`showOnlyMinimized=false`, `separateLaunchers=true`, `sortingStrategy=1`) == fehlt
- Scalar == Liste mit einem Element
- Set-Listen werden sortiert
- Reihenfolge der Launcher zählt

## Konflikte

Zwei Panels wurden unterschiedlich geändert:
- gleiche Änderung: kein Konflikt
- sonst gewinnt der Hauptmonitor (falls beteiligt), sonst der niedrigste Screen
- Hinweis im Fenster

Später optional: 3-Wege-Merge, Konflikt-Buttons, Backup.

### Auflösung pro Key (Planner)

- Set-Listen (Tray): 3-Wege-Merge gegen den Snapshot. Hinzufügen und Entfernen bleiben erhalten, nie ein Konflikt.
- Geordnete Listen und Scalars: Hat nur ein Panel geändert, wird es übernommen. Sonst gewinnt der Hauptmonitor, mit Hinweis.
- `force_source` für spätere Buttons „von Panel X übernehmen“.

## Erster Start / kein Snapshot

- Alle Panels gleich: Stand übernehmen.
- Sonst gewinnt einmalig der Hauptmonitor (z. B. Trays mit `obs`/`indicator-solaar`).

## Echo eigener Writes

- Snapshot erst nach **verifiziertem** Sync aktualisieren.
- Kürzlich beschriebene Ziele (~3 s) sind keine Quelle: In-Memory `last_seen`/`last_synced` mit ~3 s Settle-Fenster gegen Echos.
- **Write-ahead `pending`:** Bricht die App während eines Reorders ab, erscheint das beim nächsten Start nicht als Konflikt.
- **Flip-Flop-Schutz:** Wechselt die Quelle ≥4× in 30 s, stoppt der Auto-Sync für diesen Schlüssel (`type#n`).

## Trigger und Latenz

- Plasma speichert Änderungen aus der Oberfläche laut Quellcode verzögert (`Corona::requestConfigSync`, bis ~10 s). Unsere Script-Writes landen dagegen in 20–30 ms.
- inotify bleibt als Sicherheitsnetz.
- Zusätzlich ein leichter **Poll-Tick** im Worker (`recv_timeout`, Default ~750 ms, State-Key `poll_ms`, 0 = aus) mit eigenem Script-Modus `fp`: nur Fingerprints je Widget, Ziel < 5 ms, weil `evaluateScript` auf dem GUI-Thread von plasmashell läuft.
- Adaptive Drosselung auf ≤ ~2 % Laufzeitanteil.
- Nur bei geänderten Fingerprints folgt die volle Status-Abfrage.
- Latenz App-Anteil: ~0,5 s im Schnitt, ~0,9 s worst case.
- **Gate:** Ein Spike misst zuerst, ob eine Änderung aus der Oberfläche sofort im Speicher sichtbar ist. Sonst trägt das Polling nicht.
- Debounce von 300 ms auf ~110 ms senken (umgesetzt).
- Latenzbudget App-Anteil: ~300 ms.
- Messung `fp`: ca. 13 ms Wanduhrzeit bei 4 Widgets. Ein leeres Skript braucht schon ca. 10,5 ms, das Ziel < 5 ms ist per `evaluateScript` also nicht erreichbar. Die Drosselung (Intervall >= 50 x letzte Dauer, höchstens 10 s Zuschlag) rechnet mit der gemessenen Zeit.
- Ein `ConfigChanged` vom Watcher läuft durch dasselbe Fingerprint-Gate: Plasma-Speichervorgänge ohne Änderung an den beobachteten Widgets und das Echo eigener Writes kosten nur einen `fp`-Aufruf.

## Umsortieren

Die **Live-Methode** ist die Standardstrategie und steckt in `sync.js` (`liveReorder`): Bei einer reinen Umsortierung von `launchers` wird die Liste geleert, in der neuen Reihenfolge wieder geschrieben und `showOnlyMinimized` einmal umgeschaltet und zurückgesetzt. Das wirkt in einem `evaluateScript`-Aufruf (ca. 50–130 ms) ohne Wartezeit und ohne eigenen Rust-Schritt. Ursache und Details: [phase0-findings.md](phase0-findings.md#reorder-quirk).
- Der alte Zwei-Schritt (`prepare_reorder`, 10 s Pause) ist entfernt.
- `sortingStrategy` umzuschalten würfelt die Leiste durcheinander und kommt nicht in Frage.
- Folge: `showOnlyMinimized=false`, `separateLaunchers=true` und `sortingStrategy=1` stehen danach explizit in der Config. Sie gelten beim Vergleich als Standardwerte und damit als gleich einem fehlenden Key.

## UI

- Schalter „Änderungen von jedem Monitor übernehmen“ (Default an).
- „Master“ wird „Quelle“.
- Konflikt-Hinweiszeile.

## Normalisierung der Launcher

Normalisiert wird **nur für den Vergleich** (canon/fp/diff):
- Activity-Präfix `[uuids]\n` mit sortierten UUIDs
- `?iconData=` entfernen
- `file:///…/X.desktop` wird zu `applications:X.desktop`
- `preferred://` bleibt wörtlich

Geschrieben werden immer die Rohstrings der Quelle.

## Tray

- Verglichen werden `extraItems`, `hiddenItems`, `shownItems`, `disabledStatusNotifiers` (ggf. `iconOrder`/`manualIconOrder`).
- `knownItems` wird nicht verglichen, das pflegt Plasma selbst (später eventuell Union-Policy).
- Tray-Unter-Applets sind nicht klonbar.
