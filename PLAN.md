# kdetaskbarsync – Plan

Kleine Tray-App für KDE Plasma 6, die **angepinnte Programme der Taskleiste**, den **System-Tray** und **Systemmonitor-Widgets** vom Hauptmonitor auf alle anderen Panels klont. Geschrieben in Rust, UI mit Slint.

## Ziel

- Das Panel auf dem **Hauptmonitor (Screen 0) ist Master** (Hauptmonitor-Modus, bleibt wählbar).
- Geplant (Phase 4): **Jeder Monitor kann Quelle sein.** Eine Änderung auf irgendeinem Panel wird überall übernommen („letzte Änderung gewinnt“), Umsortieren möglichst in Echtzeit. Design: [docs/multi-source.md](docs/multi-source.md).
- Alle anderen Panels übernehmen die Einstellungen des Masters: **Taskleiste** (Launcher, Gruppierung, Sortierung …) und **System-Tray** (aktivierte Einträge, sichtbare/ausgeblendete Icons), dazu Systemmonitor-Widgets (Phase 6).
- Sync nur in eine Richtung. Änderungen auf Nebenmonitoren werden überschrieben.
- Wechselt der Hauptmonitor, wechselt der Master automatisch mit.
- So leichtgewichtig wie möglich. Läuft per Autostart im Hintergrund.

## Funktionen

**Tray-Icon** (StatusNotifierItem)
- Linksklick: Fenster öffnen
- Rechtsklick-Menü: Öffnen · Jetzt syncen · Auto-Sync an/aus · Beenden
- Icon aus dem Systemthema; ausgegraut, wenn Auto-Sync aus ist; Fehler im Tooltip

**Fenster** (Slint)

```
┌─ KDE Taskbar Sync ───────────────────────┐
│  Master: Screen 0 (DP-1)                 │
│                                          │
│  Panel   Screen  Taskleiste  Tray        │
│  179     0       Master      Master      │
│  104     1       ✓ synchron  ⚠ weicht ab │
│  79      2       –           ⚠ weicht ab │
│                                          │
│  Zuletzt gesynct: 19:33:12               │
│                                          │
│  [ Jetzt syncen ]                        │
│                                          │
│  [x] Automatisch syncen                  │
│  [x] Mit Plasma starten                  │
└──────────────────────────────────────────┘
```

- **Jetzt syncen:** synchronisiert sofort, auch wenn Auto-Sync aus ist.
- **Automatisch syncen:** An = Änderungen werden erkannt und sofort synchronisiert. Aus = die App zeigt nur den Status an.
- **Mit Plasma starten:** legt `~/.config/autostart/kdetaskbarsync.desktop` an oder entfernt sie.
- **Zuletzt gesynct** zeigt das Alter („vor 5 s“, „vor 3 min“) statt einer Uhrzeit: Die Standardbibliothek kennt keine lokale Zeitzone, und dafür eine Crate oder einen Subprozess aufzunehmen lohnt sich nicht. Ein `slint::Timer` aktualisiert den Text alle 5 s.
- **Einzelinstanz:** Ein zweiter Start ruft `Show` auf der laufenden Instanz auf (D-Bus-Name `io.github.jona1502.KdeTaskbarSync`) und beendet sich mit Exit 0.
- Fenster schließen = nur verstecken, die App bleibt im Tray. Beendet wird sie nur über „Beenden“.
- Der Zustand von Auto-Sync wird in `~/.config/kdetaskbarsync/state` gespeichert.

## Technischer Ansatz

### Warum nicht die Config-Datei bearbeiten?

Die Panel-Konfiguration liegt in `~/.config/plasma-org.kde.plasma.desktop-appletsrc`. plasmashell hält sie aber im Speicher und überschreibt die Datei, wenn jemand sie von außen ändert. Deshalb geht jede Änderung über die **Plasma-Scripting-API**:

```
D-Bus: org.kde.plasmashell  /PlasmaShell  org.kde.PlasmaShell.evaluateScript(js)
```

Ein JS-Skript läuft dabei in plasmashell:
- Es geht alle Panels durch (`panels()`).
- Es liest die Config der Widgets (`readConfig`) und schreibt sie (`writeConfig`).
- Ergebnisse gibt es über `print()` zurück.
- Änderungen wirken sofort, ohne Plasma neu zu starten.

### Sync-Regel

> Hauptmonitor-Modus: Für jeden Widget-Typ in der Sync-Liste: Kopiere alle Config-Keys der Gruppe `General` vom Widget im Master-Panel in jedes andere Panel, das **dasselbe Widget hat**.

Sync-Liste:
- `org.kde.plasma.icontasks`
- `org.kde.plasma.taskmanager`
- `org.kde.plasma.systemtray`: u. a. `extraItems`, `hiddenItems`, `shownItems`, `knownItems`
- `org.kde.plasma.kickoff`, `org.kde.plasma.kicker`, `org.kde.plasma.kickerdash`: der Anwendungsstarter (Startmenü-Button), z. B. eigenes `icon`, `systemFavorites` (geordnet: Reihenfolge der Buttons). Verglichen wird wie bei icontasks/taskmanager nur mit Widgets desselben Typs, und nur die Gruppe `[General]` (die Gruppe `[Shortcuts]` mit dem globalen Alt+F1 bleibt unberührt). `favoritesPortedToKAstats` ist eine interne Migrationsmarke und wird weder verglichen noch geschrieben. Das Live-Umsortieren gilt weiter nur für die Taskleiste.

Was nicht gemacht wird:
- Fehlende Widgets werden nicht hinzugefügt. Ausnahme ab Phase 6: Widget-Typen aus einer Whitelist (vorerst nur `org.kde.plasma.systemmonitor`).
- Panel-Layout, Höhe usw. werden nicht angefasst.
- Die eigenen Einstellungen der Tray-Unter-Widgets (Batterie, Zwischenablage …) werden vorerst nicht geklont.

### Ablauf

1. **Auslöser:**
   - beim Start
   - wenn sich die appletsrc ändert (inotify, Debounce ~1 s), sofern Auto-Sync an ist
   - der Button „Jetzt syncen“
2. JS im Modus `status` liefert JSON mit Panels, Screens, Widgets und ob sie abweichen. Das Ergebnis fließt ins UI.
3. JS im Modus `sync` schreibt **nur abweichende** Werte. Dadurch löst unser eigenes Schreiben keine Endlosschleife aus.
4. Ist plasmashell nicht erreichbar (z. B. früh beim Autostart), versucht die App es nach einer Wartezeit erneut. Den Fehler zeigt sie im Tooltip und im Fenster.

### Crates

| Zweck | Crate |
|---|---|
| D-Bus | `zbus` |
| Tray-Icon | `ksni` |
| Fenster | `slint` (Standard-Backend; Qt-Backend mit Breeze-Look optional) |
| Datei-Überwachung | `inotify` |
| JSON vom Skript | `serde`, `serde_json` |

`ksni` läuft in einem eigenen Thread. Ereignisse kommen per `slint::invoke_from_event_loop` in die UI. Die Slint-Event-Loop läuft auch bei verstecktem Fenster weiter (`run_event_loop_until_quit`).

### Projektstruktur

```
src/
  main.rs       Start, Threads verbinden
  plasma.rs     D-Bus → evaluateScript, JSON parsen
  sync.js       Status-/Klon-Skript (per include_str! eingebettet); liefert pro Widget `config`, `canon`, `fp` und schreibt einen übergebenen `DESIRED`-Zustand (optional mit `EXPECT`/`TARGETS`, und `ADD` zum Anlegen fehlender Widgets)
  config.rs     typisiertes Widget-Config-Modell, kanonische Vergleichsform (`Canon`) und Fingerprint
  watcher.rs    inotify + Debounce
  app.rs        Worker-Thread: Status, Planner, Snapshot, Sync, Poll-Tick, Retry, Auto-Sync
  tray.rs       ksni-Icon und Menü
  ui.rs         Slint-Fenster, ViewState und UiCommand
  view.rs       AppEvent → ViewState/Tooltip (reine Funktionen, getestet)
  tray_app.rs   verdrahtet Tray, Fenster, Worker, Watcher (Standardstart)
  instance.rs   Einzelinstanz über den D-Bus-Namen io.github.jona1502.KdeTaskbarSync
  autostart.rs  .desktop-Eintrag anlegen/entfernen
  state.rs      Auto-Sync-Zustand speichern
  update.rs     Update-Check gegen GitHub-Releases
  updater.rs    Update-Thread und Status
  notify.rs     Desktop-Benachrichtigung
ui/
  main.slint    Fenster
```

## Phasen

### Phase 0 – Machbarkeit (kein Rust)
`sync.js` schreiben und mit `busctl` von Hand an plasmashell testen:
- [x] Panels, Screens und die Config von Taskleiste und Tray auslesen
- [x] Prüfen, ob Screen 0 zuverlässig der Hauptmonitor ist
- [x] Taskleiste von Screen 0 auf die anderen Panels schreiben: wirkt live (Reorder-Quirk beachten).
- [ ] Tray von Screen 0 auf die anderen Panels schreiben: **offen**, nicht live getestet, weil die Trays auf Screen 1 und 2 während Phase 0 verschwunden sind (Ursache unbekannt).
- [x] Messen, wie schnell plasmashell die appletsrc nach einer Änderung speichert. Taugt inotify als Auslöser, oder müssen wir regelmäßig abfragen? Ergebnis: ca. 20–30 ms, inotify taugt.

Details: [docs/phase0-findings.md](docs/phase0-findings.md)

### Phase 1 – Rust-Kern
- [x] `plasma.rs`: Skript über zbus ausführen, `status` und `sync`
- [x] `watcher.rs`: inotify + Debounce
- [x] Einfacher Start auf der Kommandozeile mit Logging

### Phase 2 – Tray & Fenster
- [x] `ksni`-Icon mit Menü
- [x] Slint-Fenster mit Statustabelle, „Jetzt syncen“ und Schalter für Auto-Sync
- [x] Zustand von Auto-Sync speichern

### Phase 3 – Autostart & Verteilung
- [x] Schalter „Mit Plasma starten“
- [x] Installation nach `~/.local/bin` (Anleitung im README)
- [x] Optional: PKGBUILD fürs AUR (`packaging/arch/kdetaskbarsync-git/PKGBUILD`)

### Phase 4 – Jeder Monitor als Quelle & Echtzeit-Umsortieren
Design: [docs/multi-source.md](docs/multi-source.md)
- [ ] Spike Trigger-Latenz: ist eine UI-Änderung sofort im Speicher sichtbar (Gate fürs Polling)?
- [x] Normalisierung für den Vergleich (Activity-Präfix, `iconData`, `file:///`)
- [x] Script-Modus `fp` (nur Fingerprints). Gemessen: ca. 13 ms Wanduhrzeit bei 4 Widgets, davon ca. 10,5 ms Grundkosten jedes `evaluateScript`-Aufrufs (die Marke < 5 ms ist per D-Bus nicht erreichbar, die Drosselung rechnet mit der gemessenen Zeit)
- [x] Poll-Tick im Worker (`poll_ms`, adaptive Drosselung)
- [x] `sync.js` v2: `config`/`canon`/`fp`, `DESIRED`/`EXPECT`/`TARGETS`
- [x] `config.rs`
- [x] `snapshot.rs`
- [ ] `ReorderStrategy`-Refactor
- [x] Planner (rein, getestet)
- [x] Worker-Integration (Planner, Snapshot mit Write-ahead, Compare-and-Swap, Flip-Flop-Schutz, `--status` read-only, `--sync` über den Planner)
- [x] Latenz: Debounce auf 110 ms, Timing-Logs (`--headless`), Polling
- [x] Live-Reorder-Strategie
- [ ] Quellmodus-UI (Schalter, „Quelle“, Konflikt-Hinweis)
- [ ] Doku

### Phase 5 – App-Icon
- [ ] Konzept 3: Sync-Ring um eine Taskleiste, Pause-Abzeichen
- [ ] Tray-Icon über `IconThemePath`
- [ ] Wayland `app_id`
- [ ] Paketierung

### Phase 6 – Systemmonitor-Widgets syncen
Entscheidungen:
- Fehlende Widgets aus einer Whitelist (vorerst nur `org.kde.plasma.systemmonitor`) werden auf den anderen Panels angelegt. Kein allgemeiner Layout-Sync.
- Zuordnung mehrerer Widgets desselben Typs über ihre Reihenfolge im Panel (`w.index`): logischer Schlüssel `type#n`, nicht die Widget-ID.
- Position relativ zum Nachbarn im Master-Panel (z. B. direkt hinter der Taskleiste), gesetzt über `w.index`; `AppletOrder` wird nie direkt geschrieben.
- Config in verschachtelten Gruppen (`Appearance`, `Sensors`, `SensorColors`, `SensorLabels`, `<faceId>/General`, `FaceGrid/*`) wird als flache Schlüssel `Gruppe/Untergruppe|key` modelliert (Pfad mit `/` verbunden, dann `|`, dann der Key-Name, der selbst `/` enthalten darf, z. B. `SensorColors|cpu/all/usage`; Root-Keys als `|key`). Werte in verschachtelten Gruppen werden immer als String gelesen, verglichen und geschrieben (`highPrioritySensorIds` ist ein JSON-String). Nicht gesynct: `ConfigDialog`, `popupWidth`, `popupHeight`, `CurrentPreset`.
- Angelegt wird nur auf Panels mit Taskleiste auf einem Bildschirm (nie auf dem Primär-Panel, nie auf einer Top-Bar ohne Taskleiste), nur Typen aus `ADD_TYPES`, und je Panel und Typ nur mit lückenlosen Ordinalen in aufsteigender Reihenfolge. Die Position wird am Modell-Panel abgelesen (Widget direkt davor, dort per Typ und Instanz gesucht, sonst hinter der Taskleiste, sonst am Ende mit Fehlermeldung). Ein Add wird je Panel und Schlüssel höchstens einmal pro App-Lauf versucht, bis sich die Soll-Config ändert oder „Jetzt syncen“ gedrückt wird.
- Entfernt werden nur Widgets, die der Sync selbst angelegt hat (ID in `created` ihres Schlüssels im Snapshot), und nur, wenn das Gegenstück auf dem Master gelöscht wurde. Eigene Widgets des Users werden nie entfernt (sie bleiben, die App meldet „Widget nicht entfernt: … wurde nicht vom Sync angelegt“), auf dem Primär-Panel wird nie entfernt (auch das Skript verweigert jedes Panel auf Screen 0).
- Beweis der Löschung: Der Snapshot kennt keine Panels, deshalb merkt sich der Worker im Speicher (nicht im Snapshot), was das Primär-Panel beim letzten Check hatte (`primary_seen`: Schlüssel zu Widget-ID). Eine Löschung gilt nur, wenn dort `M` Instanzen des Typs standen (`type#0..M-1`), jetzt `N` mit 1 ≤ N < M da sind, genau `M-N` der alten IDs im ganzen Report fehlen und die übrigen `N` noch auf dem Primär-Panel stehen (nichts Neues dazugekommen, keine ID auf ein anderes Panel gewandert). Dann verschwinden auf jedem anderen Panel auf einem Bildschirm (ohne Fehler im Report) die Instanzen `N..M-1`, soweit ihre ID in `created` des Schlüssels steht. Die nachgerückten Instanzen (`0..N-1`) übernehmen die Config des Primär-Panels (Quelle ist dort das Primär-Panel, auch im Modus „jeder Monitor“), sodass die Kopien am Ende aussehen wie der Master.
- Wächter, alle müssen zutreffen, sonst wird nichts entfernt: (1) das Primär-Panel ist im Report und wurde ohne Fehler gelesen (kein Widget-Ergebnis mit `error`, kein Skriptfehler, der „panel <id> “ nennt); (2) es ist sonst unversehrt: jedes dem Worker bekannte Widget eines Typs außerhalb von `ADD_TYPES` (Taskleiste, Tray, Starter) steht noch da, und es gab mindestens eines; (3) `N >= 1`: ein Primär-Panel ohne jede Instanz des Typs sieht aus wie ein noch nicht geladenes, das letzte Widget wird daher nie nachvollzogen; (4) nichts bei halbem Lauf: ohne Auto-Sync, im reinen Statusmodus, für einen gestoppten (Flip-Flop) oder angehaltenen Typ, und nicht im ersten Check eines App-Laufs (der Beweis fehlt dann). Eine Löschung, die passiert, während die App nicht läuft, wird nicht nachvollzogen.
- Sicherung gegen Schleifen: Pro Widget-ID wird höchstens einmal pro App-Lauf entfernt; bleibt das Widget danach sichtbar, meldet die App „Widget entfernen fehlgeschlagen: …“ und versucht es erst nach „Jetzt syncen“ wieder. Entfernen und Anlegen desselben Typs laufen nie im selben Zyklus, und ein geleerter Platz (Panel, Schlüssel) wird bis „Jetzt syncen“ nicht aus einem verbliebenen eigenen Widget wieder aufgefüllt. Geprüft wird im Folgeaufruf, nicht im selben `evaluateScript` (`AppletOrder` ist direkt nach `remove()` veraltet): Die App liest den Status neu, bis das Widget verschwunden ist (bis ca. 3 s). Erst dann verlässt die ID `members` und `created`; ein Schlüssel ohne Mitglieder wird aus dem Snapshot gestrichen.

Tasks:
- [x] Spike: Schreibtest live (`addWidget`, `w.index`, verschachtelte Config, `remove`); Ergebnisse in `docs/systemmonitor-findings.md`
- [x] Verschachtelte Config-Gruppen in `sync.js`, `config.rs` und Mock (gelesen und geschrieben nur mit `var WATCH_NESTED = true;`; die App setzt das Flag seit dem logischen Schlüssel in jedem Script)
- [x] Instanz-Ordinal pro Widget im Skript (`instance` in jedem Widget-Ergebnis, nach `w.index` geordnet)
- [x] Planner und Snapshot mit logischem Schlüssel `type#n` (Snapshot v2 mit Migration)
- [x] Fehlende Widgets anlegen und positionieren (`Plan.adds`, `ADD` in `sync.js`), angelegte Widgets im Snapshot vermerken (`created` je Schlüssel)
- [x] Vom Sync angelegte Widgets entfernen, wenn sie auf dem Master gelöscht wurden (`REMOVE` in `sync.js`, `Plan.removes`, Wächter siehe Regeln oben)
- [x] UI: zusammengefasste Spalte „Monitor“
- [x] Doku

### Phase 7 – Update-Check
Entscheidungen:
- Version 1 benachrichtigt nur und installiert nichts. Abfrage `https://api.github.com/repos/jona1502/kdetaskbarsync/releases/latest` per `curl`-Unterprozess (keine neue Crate), Versionsvergleich von Hand.
- Prüfung 60 s nach dem Start, danach alle 24 h; abschaltbar; „diese Version ignorieren“. Offline: still, nur Log.
- Installationen unter `/usr` (pacman) werden nie angefasst; die App verweist auf das Release.
- Selbst-Update für `~/.local/bin` erst später, wenn Releases ein Binär-Asset mit Prüfsumme haben.

Tasks:
- [x] `src/update.rs`: Abruf, Parsing, Versionsvergleich, Installationsart
- [x] Update-Felder in `state.rs`
- [x] Update-Thread mit manuellem Auslöser
- [x] UI: Tray-Eintrag, Banner, Schalter „Auf Updates prüfen“
- [x] Desktop-Benachrichtigung (einmal pro Version)
- [x] Doku
- [ ] Optional: Release-Binary und Selbst-Update

## Offene Punkte / Risiken

- **Instanz-Ordinal verschiebt sich:** Wer auf einem Panel ein Widget desselben Typs umsortiert, einfügt oder entfernt, verschiebt die Ordinale (`type#n`). Das sieht aus, als hätte sich jede Instanz geändert, und der Sync gleicht die verschobenen Instanzen an die alten Ordinale an.
- **Gelöschte Widgets kehren zurück:** Löscht der User ein vom Sync angelegtes Widget auf einem Zweit-Panel, legt es der Sync nach dem nächsten App-Start wieder an (innerhalb eines Laufs nicht). Das Primär-Panel bekommt nie ein Widget angelegt, damit ein dort gelöschtes Widget nicht aus den Kopien wiederkommt.
- **Reste in nachgerückten Instanzen:** Rückt eine Instanz nach einer Löschung auf dem Master nach (z. B. die RAM-Kopie auf Platz 1 statt der GPU-Kopie), bekommt sie die Config der neuen Quelle. Keys, die diese nicht hat, bleiben stehen (keine Lösch-API, z. B. die `FaceGrid`-Gruppe der alten GPU-Kopie). Sie sind im Status „unresolved“ und ohne sichtbare Wirkung, solange `Appearance|chartFace` stimmt.
- **Speicherverzögerung:** Gemessen: plasmashell ersetzt die appletsrc atomar ca. 20–30 ms nach `writeConfig`. inotify auf dem Verzeichnis (atomarer Austausch = neuer Inode) genügt, kein Polling nötig.
- **Reorder-Quirk:** Ein einfaches Schreiben einer umsortierten Launcher-Liste wirkt nicht live. `sync.js` wendet eine reine Umsortierung deshalb per Live-Methode an (Liste leeren, neu schreiben, `showOnlyMinimized` umschalten und zurücksetzen, ein Aufruf, ca. 50–130 ms). Der alte Zwei-Schritt mit 10 s Pause ist entfernt. Siehe [docs/phase0-findings.md](docs/phase0-findings.md).
- **Fehlende Trays:** Die Trays auf Screen 1 und 2 sind während Phase 0 verschwunden (Ursache unbekannt). Der Tray-Schreibpfad ist ungetestet.
- **Activities:** Launcher können an bestimmte Activities gebunden sein. Die Strings werden unverändert übernommen. Ist das so richtig?
- **Ausschluss einzelner Keys:** Will man z. B. „nur Fenster dieses Bildschirms“ pro Monitor unterschiedlich haben? Vorerst nicht vorgesehen, später eventuell als Konfiguration.
- **Look:** Standard-Slint-Style oder Qt-Backend mit Breeze-Style?

## Ist-Stand (Referenz-Setup)

| Panel | Screen | Taskleiste | Tray |
|---|---|---|---|
| 179 | 0 (Master) | ✅ | ✅ |
| 104 | 1 | ✅ | ✅ |
| 79 | 2 | ✅ (icontasks 82) | ✅ |

Die Trays weichen bereits voneinander ab (z. B. `obs`, `indicator-solaar` in `hiddenItems`).
