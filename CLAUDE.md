# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## Commands

```bash
cargo build                          # Debug build (workspace: app + emoji-picker)
cargo build --release
cargo run -- <id>                    # Run instance <id> in the foreground
cargo fmt && cargo clippy            # Must stay warning-free
cargo test                           # Unit tests
cargo test -- --include-ignored      # + integration tests that call systemd-run/systemctl --user
```

## Architecture

A GNOME tray toggle (AppIndicator via `tray-icon`) that runs a script or a
.desktop application and shows state as a coloured dot on an emoji icon.
One process per instance id; config in `~/.config/bash-toggle/<id>.json`.

- `src/main.rs`: `App` state (single-threaded, `Rc<RefCell<App>>`), menu, and
  the state machine. A 50 ms glib timer drains both tray `MenuEvent`s and
  `RunEvent`s from worker threads (std mpsc). Also the `install` subcommand
  (systemd template unit `gnome-topbar-toggle@.service`).
- `src/runner.rs`: every run is `systemd-run --user --scope --unit=bash-toggle-<sid>-<t|u><ms>_<pid>_<n>.scope
  -- systemd-cat --identifier=bash-toggle-<sid> -- <argv>`. Worker thread waits for
  the direct child (`Exited`), then in Toggle mode polls the scope's
  `cgroup.events` until `populated 0` (`ScopeEmpty`). Stop = `systemctl --user stop <scope>`.
  At startup `find_existing` re-attaches to a live Toggle (`t`) scope of the instance.
  Ids are `[A-Za-z0-9-]`; sid = id with `-` → `_`.
- `src/config.rs`: `PersistentConfig { emoji, mode, script_path (Toggle), app_id (Launch), recents }`,
  migration of the intermediate `target` format, atomic save, corrupt-file backup.
  The menu shows only the current mode's items (`sync_mode_items`).
- `src/icon.rs`: Pango/Cairo rendering of emoji + status dot.
- `src/dialogs.rs`: non-blocking script and application choosers (never use `dialog.run()`).
- `emoji-picker/`: workspace crate with the emoji picker window.

Invariants:
- Never pipe a run's stdout/stderr into the tray process: undrained pipes freeze
  long-lived children (ghostty/ffplay) once 64 KiB fill up.
- Every run has a `RunId`; events and timers for a run that is no longer
  current must be ignored.
- Runs must outlive the tray (separate scopes); Quit does not kill them.

## Runtime requirements

GTK 3.24, GLib, Cairo, Pango, libayatana-appindicator, libnotify, systemd
(user manager, `systemd-run`, `systemd-cat`), a color emoji font.
