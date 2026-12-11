# Jeder Monitor als Quelle & Echtzeit-Umsortieren

Design für Phase 4 (siehe [PLAN.md](../PLAN.md)). Der bisherige Hauptmonitor-Modus bleibt wählbar.

## Ziel

Egal auf welchem Monitor man in der Taskleiste anheftet, löst oder umsortiert (oder den Tray ändert): Die Änderung wird überall übernommen („letzte Änderung gewinnt“). Umsortieren soll möglichst in Echtzeit an derselben Position erscheinen.

## Quellenerkennung

Die appletsrc ist eine Datei für alle Panels, inotify sagt also nicht, welches Panel sich geändert hat.

**Snapshot** des letzten übereinstimmenden Stands pro Widget-Typ in `~/.local/state/kdetaskbarsync/snapshot.json`:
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
- Scalar == Liste mit einem Element
- Set-Listen werden sortiert
- Reihenfolge der Launcher zählt

## Konflikte

Zwei Panels wurden unterschiedlich geändert:
- gleiche Änderung: kein Konflikt
- sonst gewinnt der Hauptmonitor (falls beteiligt), sonst der niedrigste Screen
- Hinweis im Fenster

Später optional: 3-Wege-Merge, Konflikt-Buttons, Backup.

## Erster Start / kein Snapshot

- Alle Panels gleich: Stand übernehmen.
- Sonst gewinnt einmalig der Hauptmonitor (z. B. Trays mit `obs`/`indicator-solaar`).

## Echo eigener Writes

- Snapshot erst nach **verifiziertem** Sync aktualisieren.
- Kürzlich beschriebene Ziele (~3 s) sind keine Quelle.
- **Write-ahead `pending`:** Bricht die App während eines Reorders ab, erscheint das beim nächsten Start nicht als Konflikt.
- **Flip-Flop-Schutz:** Wechselt die Quelle ≥4× in 30 s, stoppt der Auto-Sync für diesen Typ.

## Trigger und Latenz

- Plasma speichert Änderungen aus der Oberfläche laut Quellcode verzögert (`Corona::requestConfigSync`, bis ~10 s). Unsere Script-Writes landen dagegen in 20–30 ms.
- Für Echtzeit ggf. zusätzlich leichtes Polling des In-Memory-Stands per `evaluateScript` (wird gemessen).
- Debounce von 300 ms auf ~110 ms senken.
- Latenzbudget App-Anteil: ~300 ms.

## Umsortieren

Austauschbare `ReorderStrategy`: Rust liefert eine Schrittliste, JS hat eine Strategietabelle.
- Heute `two_step` als Fallback: Liste ohne die verschobenen Einträge schreiben, 10 s warten, volle Liste schreiben.
- Eine Live-Strategie wird erforscht. Kandidaten: `sortingStrategy` umschalten, alternative URL-Form, schnelles Entfernen/Hinzufügen.

## UI

- Schalter „Änderungen von jedem Monitor übernehmen“ (Default an).
- „Master“ wird „Quelle“.
- Konflikt-Hinweiszeile.

## Normalisierung der Launcher

- Einträge können ein Activity-Präfix `[uuids]\n` tragen.
- `?iconData=`-Query ignorieren.
- `file:///…/X.desktop` und `applications:X.desktop` gelten als gleich.
- `preferred://` bleibt wörtlich.
- Geschrieben wird die Quelle als Rohstrings.

## Tray

- `knownItems` pflegt Plasma selbst (später eventuell Union-Policy).
- Tray-Unter-Applets sind nicht klonbar.
