# Changelog

Alle wichtigen Änderungen an diesem Projekt. Format nach [Keep a Changelog](https://keepachangelog.com/de/1.1.0/).

## [0.4.0] – 2026-12-15

### Hinzugefügt

- Spalte „Monitor“ im Fenster und in `--status`.
- Vom Sync angelegte Systemmonitor-Widgets werden entfernt, wenn das Gegenstück auf dem Hauptmonitor gelöscht wird (eigene Widgets nie).

## [0.3.0] – 2026-12-15

### Hinzugefügt

- Update-Check gegen die GitHub-Releases mit Banner im Fenster, Tray-Eintrag und Desktop-Benachrichtigung (einmal pro Version). Abschaltbar, Version ignorierbar.
- Responsives Fenster.
- Systemmonitor-Widgets (z. B. CPU, GPU, RAM) werden vom Hauptmonitor auf die anderen Panels mit Taskleiste übernommen: fehlende Widgets werden angelegt und hinter der Taskleiste eingeordnet, Einstellungen pro Widget abgeglichen.
- Snapshot-Format v2 (alte Snapshots werden automatisch übernommen).

## [0.2.0] – 2026-12-11

### Hinzugefügt

- Sync des Anwendungsstarters (Kickoff, Kicker, Kickerdash) zwischen allen Panels, z. B. des eigenen Icons. Nur die Gruppe `[General]` wird angeglichen, das globale Tastenkürzel (`[Shortcuts]`) bleibt unberührt. Die interne Migrationsmarke `favoritesPortedToKAstats` wird ignoriert.
- Neue Spalte „Starter“ in der Status-Tabelle (Fenster und `--status`).

## [0.1.0] – 2026-12-11

### Hinzugefügt

- Sync von angepinnten Programmen und Taskleisten-Einstellungen sowie System-Tray zwischen allen Panels.
- Jeder Monitor als Quelle („letzte Änderung gewinnt“), optional nur Hauptmonitor.
- Echtzeit-Erkennung (Polling + inotify) und Live-Umsortieren der Launcher.
- Konfliktauflösung mit Hinweis im Fenster, Schutz gegen Hin-und-Her-Sync.
- Tray-Icon mit Pause-Zustand und Slint-Fenster (Jetzt syncen, Automatisch syncen, Mit Plasma starten).
- Autostart.
- CLI: `--status`, `--sync`, `--headless`.
- Einzelinstanz über D-Bus.
- PKGBUILD (Arch) und .desktop-Datei.

### Bekannte Einschränkungen

- Nur Plasma 6 unter Wayland getestet.
- System-Tray-Sync auf Nebenmonitoren noch nicht live getestet.
- Eine Änderung innerhalb von ca. 3 s nach einem Sync am selben Panel kann als Echo zurückgesetzt werden.
