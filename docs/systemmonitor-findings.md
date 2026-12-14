# Systemmonitor-Widgets – Machbarkeitsspike

Frage: Lassen sich `org.kde.plasma.systemmonitor`-Widgets (CPU, GPU, RAM) von Screen 0 auf andere Panels spiegeln, also anlegen, positionieren und samt verschachtelter Config befüllen? Antwort: **Ja**, mit zwei Stolpersteinen (siehe Gotchas).

Umgebung: Plasma 6.8.4, laufende plasmashell, drei Screens. Alle Tests wurden live gegen die plasmashell gefahren (mit Wissen des Users). Skripte: `scripts/spike_systemmonitor/` (`run.sh <script.js> [VAR=json ...]` ruft `evaluateScript` per `busctl` auf und stellt die Variablen voran).

## Ausgangslage

| Panel | Screen | AppletOrder (vorher) |
|---|---|---|
| 179 (Master) | 0 (DP-1) | `180;181;182;245;244;243;183;184;202;203` |
| 104 | 1 (DP-2) | `105;106;107;108;206;127;128` |
| 79 | 2 (HDMI-A-2) | `80;81;82;83;224;102;103` |

- 182 ist icontasks, 245 (CPU), 244 (GPU), 243 (RAM) sind Systemmonitor-Widgets mit Index 3, 4, 5.
- Panels 104 und 79 hatten keine Systemmonitor-Widgets. `kdetaskbarsync` lief während der Tests (PID 2193) und wurde nicht angefasst.
- Schreibzugriffe gab es ausschließlich auf 104 und 79 und nur auf selbst angelegte Widgets (IDs 246 bis 252). Panel 179 und alle vorhandenen Widgets blieben unberührt, der Dump von 243/244/245 ist vor und nach den Tests identisch.

## Test 1: Vollständiger Config-Dump (bestanden)

`dump_config.js` liest rekursiv `configKeys` und `configGroups` jeder Gruppe und gibt `String(readConfig(k))` aus. Ergebnis (Auszug):

- Top-Level-Keys aller drei: `CurrentPreset`, `popupWidth`, `popupHeight`.
- Gruppen: `Appearance` (`chartFace`, `title` bzw. `showTitle`), `Sensors` (`highPrioritySensorIds`, `totalSensors`), `SensorColors`, `SensorLabels`, `ConfigDialog` (`DialogWidth`, `DialogHeight`).
- 245 (CPU) hat zusätzlich die Untergruppe `org.kde.ksysguard.textonly` mit `General/groupByTotal=true`. Sie hat selbst **keine** Keys, nur die Untergruppe `General`: ohne Rekursion geht sie verloren.
- 244 (GPU) hat eine übrig gebliebene Untergruppe `FaceGrid` mit eigenen `Appearance` (`chartFace=org.kde.ksysguard.linechart`, `showTitle=false`), `Sensors` (`highPrioritySensorIds=["gpu/gpu0/fan1"]`) und `SensorColors`. Die aktive Face ist aber `textonly` (Top-`Appearance`).
- `highPrioritySensorIds` und `totalSensors` kommen als JSON-Array-String zurück, z. B. `["cpu/all/usage","cpu/all/averageTemperature"]`.
- Ein frisch angelegtes Widget hat nur `CurrentPreset=org.kde.plasma.systemmonitor` und `Appearance/chartFace=org.kde.ksysguard.piechart` (Standard).

## Test 2: Anlegen und Positionieren auf Panel 104 (bestanden)

- `p.addWidget("org.kde.plasma.systemmonitor")` ×3 liefert die IDs 246, 247, 248. `w.index` ist direkt nach dem Add **-1** (Widget noch nicht im Layout), die ID ist aber sofort gültig.
- Positionierung relativ zum Nachbarn: `anchor = icontasks des Panels` (per `type` gesucht, nicht per ID), danach `w.index = anchor.index + 1 + i`. `w.index` danach 3, 4, 5.
- `AppletOrder` des Panels (nach dem Skript gelesen): `105;106;107;246;247;248;108;206;127;128`. Das ist CPU, GPU, RAM direkt hinter icontasks wie am Master.
- Die Reihenfolge wirkt **live**: Screenshot (`spectacle -b -n -o`) wenige hundert ms später zeigt die drei Widgets am Ende des icontasks-Bereichs, vor Separator und Tray.
- Ein Add ohne Positionierung hängt das Widget nicht an einer vorhersehbaren Stelle an. Immer explizit positionieren.

## Test 3: Config kopieren (bestanden, mit Stolperstein)

`copy_config.js` snapshottet den Quellbaum (nur Lesezugriffe) und schreibt ihn dann: Strings unverändert, `Appearance` zuerst, `ConfigDialog`, `popupWidth`, `popupHeight` und `CurrentPreset` übersprungen.

- Rücklesen und Vergleich Wert für Wert (`compare.sh`, Quelle gegen Ziel, ohne die übersprungenen Teile): 245→246, 243→248, später 244→249 und alle drei auf Panel 79 identisch, **inklusive `highPrioritySensorIds`** als unveränderter String.
- Screenshot ca. 1 s nach dem Schreiben: alle Faces zeigen sofort den Sensortext (z. B. `% 99,3 %`, `Temp 39,0 °C`, `W 0 W`), kein „Konfiguration erforderlich“. Die Texte erscheinen ohne Neustart und ohne zusätzliche Aktion.
- **Stolperstein:** Beim ersten Lauf war bei 247 (GPU) die Face ein roter Linienchart statt Text. Ursache: Das Schreiben von `FaceGrid/Appearance/chartFace` (`linechart`) überschreibt **synchron** auch das Top-Level `Appearance/chartFace`. Reproduziert in einem Skript: Top schreiben (`textonly`), dann nested schreiben, danach liest `Appearance/chartFace` wieder `linechart`. Auch die Datei auf Platte hatte den falschen Wert. Abhilfe: nach dem Schreiben alle Keys zurücklesen und abweichende neu schreiben (Verify-and-Repair, im Test genügte eine Reparaturrunde: `Appearance:chartFace`). Alternativ `Appearance/chartFace` ganz zuletzt noch einmal schreiben. Die nested Gruppe bleibt dabei erhalten.

## Test 4: Persistenz in der appletsrc (bestanden)

- Die neuen Applets samt allen verschachtelten Gruppen stehen in `~/.config/plasma-org.kde.plasma.desktop-appletsrc`, z. B. `[Containments][104][Applets][247][Configuration][FaceGrid][Appearance]` und `[Containments][104][Applets][246][Configuration][org.kde.ksysguard.textonly][General]`. Der Aufbau entspricht dem der Master-Widgets.
- Die Datei wird atomar ersetzt (neuer Inode). Zeitverhalten:
  - `addWidget`-Skript (Start .815, Ende .045): appletsrc neu geschrieben bei .917, also ca. 100 ms nach Start, noch während des Skripts.
  - Config-Skript (Start .230, Dauer ca. 170 ms): neu geschrieben bei .305, also ca. 75 ms nach Start.
  - Kombiniertes Skript auf Panel 79 (Add, Position, Config, 115 ms): ein Schreibvorgang ca. 125 ms nach Start, kein weiterer danach beobachtet (nur über `stat`/mtime, nicht per inotify gezählt, `inotifywait` ist nicht installiert).
  - `remove()`: neu geschrieben ca. 760 ms nach Skriptstart.
- Konsequenz für den inotify-Watcher der App: Schreibt die App selbst Widgets an, löst das den eigenen Watcher aus. Der Watcher muss sich mit seinem Fingerprint-Vergleich (wie bei Launchern) idempotent verhalten: der Folgelauf darf nichts mehr ändern.

## Test 5: Panel 79 in einem einzigen Skript (bestanden)

`full_sequence.js` macht Quell-Snapshot, `addWidget` ×3, Positionieren, Config schreiben und Verify-and-Repair in **einem** `evaluateScript`.

- Neue IDs 250, 251, 252, Index 3, 4, 5. `AppletOrder` danach `80;81;82;250;251;252;83;224;102;103`.
- Dauer im Skript (`Date.now()`): **115 ms** für drei Widgets. Wandzeit des gesamten `busctl`-Aufrufs ca. 220 ms.
- Vergleich Quelle gegen Ziel für alle drei: identisch. Reparaturrunde nur bei der GPU (`Appearance:chartFace`), wie in Test 3.
- Screenshot: alle drei zeigen den Sensortext.

## Test 6: Aufräumen (bestanden)

`cleanup.js` entfernt per `w.remove()` genau die IDs 246 bis 252 (Typ vorher geprüft, nur auf 104 und 79).

- `AppletOrder` von 104: `105;106;107;108;206;127;128` (wie vorher). Von 79: `80;81;82;83;224;102;103` (wie vorher). Panel 179 unverändert. Die Widget-Listen aller drei Panels sind identisch mit der Ausgangslage.
- In der appletsrc gibt es keine Gruppen der IDs 246 bis 252 mehr.
- **Achtung:** `AppletOrder`, direkt im selben Skript nach `remove()` gelesen, enthält die entfernten IDs noch. Erst nach kurzer Zeit (< 1 s) stimmt er. Nach `remove()` also nicht im selben Aufruf verifizieren.
- Die ID-Zähler laufen weiter: neue Widgets bekommen nie die IDs zurück.

## Gotchas

1. **`FaceGrid/Appearance/chartFace` überschreibt `Appearance/chartFace`** (siehe Test 3). Immer Verify-and-Repair.
2. **Rekursion ist nötig:** `org.kde.ksysguard.textonly` hat nur die Untergruppe `General`. `configKeys` allein verliert sie.
3. **Nie `readConfig(k, [])` und nie Arrays schreiben** für verschachtelte Gruppen: `String(readConfig(k))` lesen, den String unverändert schreiben. Mit Strings blieb `highPrioritySensorIds` bitgleich.
4. `w.index` ist direkt nach `addWidget` **-1**. Den Index erst nach dem Add setzen, den Anker (icontasks) jedes Mal neu lesen.
5. Relative Position funktioniert, absolute Zahlen nicht (Indizes verschieben sich bei jedem Reorder, Panels haben unterschiedlich viele Widgets).
6. `popupWidth`, `popupHeight`, `CurrentPreset` und `ConfigDialog` nicht kopieren (Geometrie-Cache bzw. Dialogzustand).
7. Nach `remove()` ist `AppletOrder` kurz veraltet.
8. Es gibt keine Lösch-API für Keys. Beim Aktualisieren eines bestehenden Ziel-Widgets bleiben Keys, die der Master nicht mehr hat, stehen (z. B. alte Sensor-Farben). Für ein Neuanlegen kein Problem, für einen Abgleich schon: dort entweder Widget entfernen und neu anlegen oder überzählige Keys ignorieren.
9. Gespiegelte Widgets bekommen eine neue ID und tragen keinen Verweis auf ihr Master-Widget. Die Zuordnung Master-Widget zu Spiegel-Widget muss die App selbst führen (z. B. per Reihenfolge der Systemmonitor-Widgets nach `index`, oder über einen Marker-Key).

## Empfohlene Schreibreihenfolge

In einem `evaluateScript`-Aufruf pro Ziel-Panel (siehe `full_sequence.js`):

1. Quell-Config jedes Master-Widgets komplett lesen (rekursiv, `String(readConfig(k))`), ohne zu schreiben.
2. Anker im Ziel-Panel suchen (icontasks per `type`).
3. Pro Widget: `addWidget`, ID sofort merken (auch im Fehlerfall ausgeben), `w.index = anchor.index + 1 + i` setzen.
4. Config schreiben: pro Gruppenebene zuerst `Appearance` (mit `chartFace`), dann die übrigen Gruppen, Untergruppen rekursiv.
5. Verify-and-Repair: jeden Key zurücklesen, abweichende neu schreiben, bis zu drei Runden.
6. Ergebnis als JSON (IDs, Indizes, Reparaturen, `AppletOrder`) ausgeben. Verifikation in einem **zweiten** Aufruf nach kurzer Pause (nicht im selben Aufruf wie `remove()`).

Idempotenz für die App: ein Fingerprint über die kanonische Form (nested Config ohne die übersprungenen Teile) pro Widget, verglichen nach Reihenfolge. Nach dem eigenen Schreiben muss der nächste Lauf 0 Änderungen ergeben.

## Dateien

- `scripts/spike_systemmonitor/run.sh`: Aufruf-Helfer.
- `panel_order.js`, `dump_config.js`, `compare.sh`: nur lesend.
- `add_position.js`, `copy_config.js`, `full_sequence.js`, `cleanup.js`: schreibend, nur für Nicht-Master-Panels gedacht.
