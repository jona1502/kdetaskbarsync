# CLAUDE.md – Arbeitsweise für kdetaskbarsync

Was gebaut wird und in welchen Phasen, steht in [PLAN.md](PLAN.md). Diese Datei regelt, **wie** gearbeitet wird.

## Rollen

- **Orchestrator:** die Hauptsession mit Opus 5.5 (medium). Er plant, zerlegt die Arbeit in Tasks, brieft die Subagents, reviewt ihre Ergebnisse, erstellt die PRs und berichtet dem User. Er implementiert nicht selbst, ausgenommen Kleinstkorrekturen beim Review (Tippfehler, eine Zeile).
- **Worker:** Subagents mit **Sonnet** (`model: sonnet`). Den Effort wählt der Orchestrator pro Task:

| Effort | Wann | Beispiele |
|---|---|---|
| `low` | mechanisch, Spec eindeutig | Cargo-Setup, `.desktop`-Datei, Doku, Umbenennungen, kleine Fixes nach Review |
| `medium` | normales Feature mit klarer Spec | `watcher.rs`, `autostart.rs`, `state.rs`, Tray-Menü, Slint-Layout |
| `high` | knifflig, unsicher oder schwer zu debuggen | `sync.js` gegen die Plasma-Scripting-API, Threading zwischen slint, ksni und zbus, hartnäckige Bugs |

Im Zweifel nimmt der Orchestrator `medium`. Scheitert ein Worker, startet er den Task noch einmal mit höherem Effort.

## Ablauf pro Task

1. **Briefing:** Der Orchestrator gibt dem Worker:
   - das Ziel
   - die relevanten Abschnitte aus PLAN.md
   - die betroffenen Dateien
   - die Abnahmekriterien
   - den Branchnamen

   Der Worker kennt nur dieses Briefing.
2. **Umsetzung:** Der Worker arbeitet auf einem eigenen Branch (`feat/…`, `fix/…`, `chore/…`, `docs/…`), bei parallelen Tasks in einem eigenen Worktree. Er committet dort, pusht aber nicht.
3. **Review durch den Orchestrator:**
   - Diff vollständig lesen
   - Quality-Gates selbst ausführen (siehe unten)
   - mit PLAN.md und den Abnahmekriterien abgleichen

   Bei Mängeln gehen konkrete Fixes an denselben Worker (SendMessage) oder an einen neuen Worker.
4. **PR und Merge:** Der Orchestrator pusht den Branch, erstellt den PR gegen `main` (`gh pr create --base main`) und merged ihn mit Merge-Commit.
5. **Bericht an den User:** kurz
   - was gebaut wurde
   - PR-Link
   - Review-Ergebnis (was gefunden und behoben wurde, was offen ist)
   - nächster Schritt
6. Die Checkboxen in PLAN.md werden im selben PR abgehakt.

## Git- und PR-Regeln

- Jede Änderung geht per PR auf `main`. Kein direkter Push auf `main`. Einzige Ausnahme war der initiale Commit.
- Squash-Merges sind im GitHub-Repo deaktiviert.
- **Keine Squash-Merges.** Gemergt wird mit Merge-Commit, damit die einzelnen Commits erhalten bleiben. Commits auf dem Branch sind deshalb sauber und sinnvoll geschnitten. Keine „wip“- oder „fix typo“-Ketten: Review-Fixes werden vor dem PR in die passenden Commits eingearbeitet (`git commit --fixup` + `git rebase --autosquash`, nicht interaktiv).
- **Der Orchestrator merged selbst** (`gh pr merge --merge`), sobald das Review durch ist und die Quality-Gates lokal auf dem aktuellen Stand von `main` grün sind. Konflikte löst er vorher per Rebase des Feature-Branches. Solange GitHub Actions nicht läuft (Billing-Problem im Account), gelten die lokalen Gates.
- Ein PR pro abgeschlossenem Task, möglichst klein und reviewbar.
- **Viele kleine Commits:** Jeder logische Schritt bekommt einen eigenen Commit, z. B. Dependency hinzufügen, Modul-Stub, Logik, Tests, Doku. Jeder Commit kompiliert für sich. Lieber zehn kleine als ein großer Commit.
- Commit-Messages auf Englisch im Stil von Conventional Commits (`feat: …`, `fix: …`, `chore: …`, `docs: …`).
- PR-Beschreibung auf Deutsch mit den Abschnitten **Was**, **Warum** und **Getestet**.

## Quality-Gates (vor jedem PR)

```
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
cargo build --release
```

Bei Änderungen an `sync.js` oder `plasma.rs` zusätzlich einen manuellen Test gegen die laufende plasmashell machen und das Ergebnis im PR unter „Getestet“ festhalten.

## Live-Tests an Plasma

Schreibende Tests ändern sichtbar die Panels des Users. **Vorher kurz ankündigen**, was sich ändert. Das gilt besonders für alles, was nicht Screen 0 → andere Screens ist. Lesende Tests (`status`) sind jederzeit erlaubt.

## Projektkonventionen

- Rust stable, Edition 2024
- So wenige Abhängigkeiten wie möglich: Eine neue Crate muss im PR begründet werden.
- Kein `unwrap()` außerhalb von Tests. Fehler werden sauber behandelt und im UI bzw. Tooltip angezeigt.
- Code-Kommentare auf Englisch, Doku (README, PLAN) auf Deutsch.
