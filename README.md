# kdetaskbarsync

Kleine Tray-App für KDE Plasma 6: Taskleiste (angepinnte Programme und Einstellungen) und System-Tray (aktivierte, sichtbare und ausgeblendete Einträge) bleiben auf allen Panels gleich. **Jeder Monitor kann die Quelle sein** („letzte Änderung gewinnt“): Pinnst, entpinnst oder sortierst du Programme auf irgendeinem Panel um (oder änderst Tray-Einträge), übernimmt die App die Änderung und schreibt sie fast in Echtzeit auf alle anderen Panels, die dasselbe Widget haben.

Ändern sich auf mehreren Panels gleichzeitig widersprüchliche Dinge, werden listenartige Mengen per 3-Wege-Merge zusammengeführt, sonst gewinnt der Hauptmonitor, andernfalls der niedrigste Screen. Das Fenster zeigt dazu einen Hinweis. Wer das alte Verhalten möchte, schaltet „Jeder Monitor als Quelle“ aus: Dann ist nur der Hauptmonitor (Screen 0) die Quelle, und Änderungen auf Nebenmonitoren werden überschrieben.

## Funktionen

- Jeder Monitor als Quelle (abschaltbar, dann nur Hauptmonitor), Konflikthinweis im Fenster.
- Der Anwendungsstarter (Startmenü-Button: Kickoff, Kicker, Kickerdash) wird mitsynchronisiert, z. B. sein eigenes Icon. Die Spalte „Starter“ zeigt den Status je Panel.
- Echtzeit-Erkennung und Echtzeit-Umsortieren der Launcher, ohne plasmashell neu zu starten.
- Schutz gegen Hin-und-Her-Sync: Wechselt die Quelle eines Widget-Typs ständig, pausiert dessen Auto-Sync bis „Jetzt syncen“.
- Tray-Icon: Linksklick öffnet das Fenster. Menü: Öffnen, Jetzt syncen, Automatisch syncen, Jeder Monitor als Quelle, Beenden.
- Fenster mit Status-Tabelle je Panel und dem Button „Jetzt syncen“.
- Schalter „Automatisch syncen“ und „Mit Plasma starten“ (Autostart).
- „Zuletzt gesynct“ zeigt das Alter („vor 5 s“) statt einer Uhrzeit.
- Läuft nur einmal: Ein zweiter Start öffnet das Fenster der laufenden Instanz.

## Bedienung per Kommandozeile

```
kdetaskbarsync            # Tray-App starten (ein zweiter Start öffnet nur das Fenster der laufenden App)
kdetaskbarsync --headless # ohne Tray und Fenster, Log und Trace-Zeitmessungen auf stderr (Ende mit SIGTERM)
kdetaskbarsync --status   # Status als Tabelle; Exit 0 = synchron, 1 = weicht ab, 2 = Fehler
kdetaskbarsync --sync     # einmal syncen und beenden
kdetaskbarsync --help
kdetaskbarsync --version
```

## Voraussetzungen

- KDE Plasma 6 (getestet mit 6.8.4)
- Wayland-Session (das Fenster nutzt nur das Wayland-Backend von Slint)
- Rust stable zum Bauen

## Installation

Manuell:

```
cargo build --release
install -Dm755 target/release/kdetaskbarsync ~/.local/bin/kdetaskbarsync
```

Arch Linux (stabiles Release-Paket): Das Paket `kdetaskbarsync-0.1.0-1-x86_64.pkg.tar.zst` vom GitHub-Release herunterladen und installieren:

```
sudo pacman -U kdetaskbarsync-0.1.0-1-x86_64.pkg.tar.zst
```

Oder selbst bauen und installieren:

```
cd packaging/arch/kdetaskbarsync
makepkg -si
```

Die aktuelle Git-Version baust du mit `packaging/arch/kdetaskbarsync-git` (gleicher Aufruf, Paket `kdetaskbarsync-git`; es ersetzt das stabile Paket).

Deinstallieren:

```
sudo pacman -R kdetaskbarsync
```

Autostart schaltest du im Fenster mit „Mit Plasma starten“ ein.

Das Icon (Sync-Ring um eine kleine Taskleiste) liegt unter `assets/icons/`. Das Paket installiert es nach `/usr/share/icons/hicolor/scalable/`. Das Tray-Icon (aktiv und pausiert mit orangem Pause-Badge) bringt die Binary selbst mit und legt es beim Start in `$XDG_RUNTIME_DIR/kdetaskbarsync/icons` ab, es funktioniert also auch ohne Paketinstallation.

## Funktionsweise

Die App liest und schreibt die Panel-Einstellungen über die Plasma-Scripting-API (D-Bus `org.kde.PlasmaShell.evaluateScript`). Mit inotify auf der `plasma-org.kde.plasma.desktop-appletsrc` erkennt sie Änderungen auf jedem Panel und synct automatisch; zusätzlich fragt sie alle 750 ms die Fingerprints der plasmashell ab. Zuletzt abgestimmter Stand: `~/.local/state/kdetaskbarsync/snapshot.json`, Einstellungen: `~/.config/kdetaskbarsync`. Details und Messungen: [docs/phase0-findings.md](docs/phase0-findings.md).

## Einschränkungen

- Einstellungen der Tray-Unter-Applets (Batterie usw.) werden nicht synchronisiert.
- Fehlt ein Widget auf einem Panel, wird es nicht hinzugefügt.
- Eine reine Umsortierung der Launcher wird live angewendet (Liste leeren, neu schreiben, Filter umschalten). Dabei bleibt `showOnlyMinimized=false` explizit in der Config stehen, das gilt beim Vergleich als Standardwert.

## Entwicklung

Arbeitsweise und Plan: [CLAUDE.md](CLAUDE.md), [PLAN.md](PLAN.md). Quality-Gates vor jedem PR:

```
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
cargo build --release
```

Hilfsskripte gegen die laufende plasmashell: `scripts/status.sh` (lesend) und `scripts/sync.sh` (schreibend, ändert sichtbar die Panels). UI ohne Plasma-Zugriff ansehen: `cargo run --example ui_demo -- --show`.

## Changelog

Änderungen je Version: [CHANGELOG.md](CHANGELOG.md).

## Lizenz

MIT, siehe [LICENSE](LICENSE).
