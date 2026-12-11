# Phase 0 – Ergebnisse

Machbarkeitsstudie für `src/sync.js` gegen die laufende plasmashell (Plasma 6). Skripte zum Ausprobieren: `scripts/status.sh`, `scripts/sync.sh`.

## Aufruf

- `evaluateScript` per `qdbus6`, `busctl --json=short` oder `zbus`.
- Das Skript muss genau **ein** `print(JSON)` ausführen.
- Das Skript wird in eine IIFE gepackt. Sonst landen Variablen in den globalen Variablen von plasmashell.
- Skriptfehler kommen als D-Bus-Fehler `org.freedesktop.DBus.Error.Failed` mit Zeilennummer zurück.

## API

- `panels()` ist nicht nach Screen sortiert. Das Panel eines Monitors liefert `panel.screen`, den Connector `screenForConnector()`.
- `widget.currentConfigGroup` muss vor Lesen und Schreiben auf `["General"]` stehen.
- `configKeys` und `configGroups` sind lazy Live-Wrapper und müssen sofort kopiert werden.
- `configKeys` listet nur explizit gespeicherte Keys.
- `readConfig` liefert Strings (Listen kommagetrennt). `readConfig(k, [])` liefert eine Liste.
- `writeConfig` nimmt für Listen JS-Arrays.
- Es gibt keine Lösch-API. `writeConfig(k, [])`, `""` oder `null` speichern ein leeres `k=`.

## Screen 0 = Hauptmonitor

Screen 0 ist der Primärmonitor (KWin-Output-Priorität). Verifiziert: DP-1 mit Priorität 1 ist Screen 0, obwohl es der mittlere Monitor ist. Die Zuordnung muss bei jedem Lauf neu aufgelöst werden: IDs ändern sich bei Hotplug, `screen` kann `-1` sein.

## Live-Effekt

Schreibzugriffe wirken live, ohne Neustart. Hinzufügen und Entfernen von Launchern erscheint teils verzögert, nach wenigen Sekunden bis ca. 10 s.

## Persistenz

plasmashell ersetzt die appletsrc atomar ca. 20–30 ms nach `writeConfig` (nicht erst nach 10 s, wie der Quelltext vermuten ließ). inotify auf der Datei ist damit ein guter Auslöser. Weil der Austausch atomar ist (neuer Inode), muss das **Verzeichnis** auf den Dateinamen überwacht werden.

## Idempotenz

Zweimal `sync` hintereinander: der zweite Lauf macht 0 Änderungen. Das verhindert Rückkopplungsschleifen.

## Reorder-Quirk

Eine reine Umsortierung der Launcher ändert die Config, aber **nicht** die laufende Taskleiste. `status` kann „Config == Master, Anzeige veraltet“ nicht erkennen.

**Ursache:** Die Reihenfolge der Ansicht kommt aus der Manual-Sort-Map von `TasksModel`. `updateManualSortMap` sortiert nur beim Einfügen oder Entfernen von Launchern neu, Verschiebungen in der `launcherList` sind nicht daran gehängt. `forceResort()` ist aus dem Scripting nicht erreichbar.

**Live-Methode** (auf Plasma 6.8.4 per Screenshot verifiziert, ein `evaluateScript`-Aufruf, ca. 50–130 ms):

```js
w.currentConfigGroup = ["General"];
w.writeConfig("launchers", []);                 // entfernt alle Launcher-Zeilen (gleicher Event-Loop-Durchlauf, kein Frame dazwischen)
w.writeConfig("launchers", desiredList.slice()); // fügt sie neu ein: updateManualSortMap sortiert nach der Launcher-Position
w.writeConfig("showOnlyMinimized", true);        // Filterwechsel zwingt den Sort-Proxy, alle Zeilen neu zu platzieren
w.writeConfig("showOnlyMinimized", false);
```

`sync.js` wendet das in `sync` für jedes Widget an, dessen `launchers` nur umsortiert sind (`reorderOnly`, beide Pfade). Dabei wird der Wert von `showOnlyMinimized` umgeschaltet und auf den vorherigen Wert zurückgesetzt. Alle anderen abweichenden Keys und alle Änderungen mit anderen Einträgen (Hinzufügen/Entfernen löst die Neusortierung selbst aus) werden normal geschrieben. `sortingStrategy` darf dafür **nie** umgeschaltet werden, das würfelt die Leiste durcheinander.

**Nebenwirkung:** Der Filterwechsel schreibt `showOnlyMinimized=false` als expliziten Key. Dazu kommen explizit gespeicherte `separateLaunchers=true` (icontasks erzwingt es) und `sortingStrategy=1`. Diese Werte sind Standardwerte und gelten beim Vergleich als gleich einem fehlenden Key (`DEFAULTS` in `sync.js`, `KNOWN_DEFAULTS` in `config.rs`). Weicht ein Ziel mit einem anderen Wert ab, schreibt der Sync den Standardwert zurück.

**Veraltet:** Der frühere Zwei-Schritt (Liste ohne die verschobenen Einträge schreiben, 10 s warten, volle Liste schreiben; Modus `prepare_reorder`) ist entfernt. Er war langsam und ließ bei laufenden Apps veraltete „?“-Einträge in der Leiste zurück.

## System-Tray

- Die Einstellungen liegen in `General` des Tray-Widgets: `extraItems`, `hiddenItems`, `shownItems`, `knownItems`, `disabledStatusNotifiers`, `iconOrder`.
- Werden IDs aus `extraItems` entfernt, wird das Unter-Applet entladen und seine Config gelöscht.
- Die Einstellungen der Unter-Applets (Batterie usw.) sind per Scripting nicht erreichbar und daher out of scope.
- **Offen:** Der Schreibpfad für den Tray ist noch **nicht live getestet**. Die Trays auf Screen 1 und 2 sind während Phase 0 verschwunden. Die Ursache ist unbekannt, laut Transkripten nicht durch unsere Skripte.

## Bekannte Schwächen von `sync.js` (Review)

- Die Komma-Heuristik kann einen skalaren String mit Komma fälschlich als Liste einstufen.
- Skalare Keys, die dem Master fehlen, werden nur gemeldet (`unresolvedKeys`). `status` kann daher dauerhaft „weicht ab“ zeigen.
- Einelementige Listen sind auf die hartkodierte Key-Liste angewiesen.

## Ähnliche Projekte

- [Floriian/kde-plasma-panel-launcher-sync](https://github.com/Floriian/kde-plasma-panel-launcher-sync): nur Launcher, inotify + `evaluateScript`.
- [compact161/plasma-multimon-panel-sync](https://github.com/compact161/plasma-multimon-panel-sync): bearbeitet die Datei und startet plasmashell neu.
- Upstream: KDE-Bug 499709 (Wishlist). Es gibt Berichte über MRs für „Panel auf allen Bildschirmen“ (nicht verifiziert).
