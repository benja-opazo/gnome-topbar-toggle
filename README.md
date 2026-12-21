# gnome-topbar-toggle

A GNOME system tray toggle button that runs a user-configured bash script and shows visual state feedback via an emoji icon with a colored status dot. Tested on GNOME.

## Prerequisites

- Rust (stable toolchain)
- GTK 3.24+
- GLib
- Cairo
- libnotify
- Noto Color Emoji font (for emoji rendering)
- Bash
- systemd user session (`systemd-run`, `systemd-cat`)

On Debian/Ubuntu:

```bash
sudo apt install libgtk-3-dev libglib2.0-dev libcairo2-dev libnotify-dev libpango1.0-dev libayatana-appindicator3-dev fonts-noto-color-emoji
```

## GNOME Shell extension

GNOME does not display system tray icons by default. The **AppIndicator and KStatusNotifierItem Support** extension is required for the tray icon to appear in the top bar.

Install it from the GNOME Extensions website:

1. Install the browser integration package:

```bash
sudo apt install gnome-browser-connector
```

2. Install the [GNOME Shell integration browser extension](https://extensions.gnome.org) for your browser.

3. Go to [extensions.gnome.org/extension/615](https://extensions.gnome.org/extension/615) and toggle the switch to install it.

Alternatively, install and enable it from the terminal:

```bash
sudo apt install gnome-shell-extension-appindicator
gnome-extensions enable appindicatorsupport@rgcjonas.gmail.com
```

Log out and back in for the extension to take effect.

## Installation

```bash
git clone <repo-url>
cd gnome-topbar-toggle
cargo build --release
sudo cp target/release/gnome-topbar-toggle /usr/local/bin/
```

## Usage

```bash
gnome-topbar-toggle install <id>   # install + start a systemd user service for <id> (recommended)
gnome-topbar-toggle [run] <id>     # run in the foreground
```

The `<id>` namespaces the instance, so several toggles can run side by side with independent configurations, persisted to `~/.config/bash-toggle/<id>.json`. Ids use letters, digits and `-` (max 64; `install` and `run` are reserved).

Right-click the tray icon:

| Item | What it does |
| --- | --- |
| `🧠 claude.sh · <id>` | Shows what this toggle runs |
| **▶ Run** / **■ Stop** | Runs the target, or stops the current run |
| **Mode** | Toggle or Launch (see below) |
| **Choose Script…** | *Toggle only.* Pick the script (executable files with a shebang run directly, anything else through `bash`) |
| **Edit Script** | *Toggle only.* Open the script in the default text editor |
| **Choose Application…** | *Launch only.* Pick an installed application |
| **Show Log** | Follow the output of the runs in a terminal (`journalctl --user -t bash-toggle-<id>`, with `-` in the id written as `_`) |
| **Choose Emoji…** | Pick the icon |
| **Quit** | Close the tray icon. Anything it started keeps running; restarting the tray re-attaches to it |

### Modes

Each mode has its own target (Toggle a script, Launch an application); both are kept, so switching modes loses nothing.

| Mode | Icon while running | Clicking again | Good for |
| --- | --- | --- | --- |
| **Toggle** (default) | Blue as long as *anything* the run started is alive, including apps launched with `&` or `setsid`; then green/red by exit code | Stops all of it (SIGTERM, SIGKILL after 5 s) | Scripts that finish on their own, and scripts that open an app (a terminal with Claude, a camera viewer, a VPN) |
| **Launch** | Green flash once started | Starts another one | Opening a new window every time |

Status dot: gray idle, blue running, orange stopping, green success (1.5 s), red failure (2 s, plus a notification with the last lines of output).

### How runs are executed

Each run is started as

```
systemd-run --user --scope --unit=bash-toggle-<id>-<t|u><stamp>.scope -- systemd-cat --identifier=bash-toggle-<id> -- <script>
```

- The run lives in its own systemd scope, not in the tray's service: restarting or stopping the tray never kills what it launched, and **Stop** reliably ends every process of the run.
- stdout/stderr go to the journal, so chatty programs (ffplay, ghostty) never block on a full pipe.
- Only Toggle scopes (`t`) are re-attached after a tray restart; Launch runs (`u`) are left alone.
- The working directory is `$HOME`. Scripts inherit the systemd user manager environment (`systemctl --user show-environment`).

## systemd user service

`gnome-topbar-toggle install <id>` writes `~/.config/systemd/user/gnome-topbar-toggle@.service` (pointing to the current executable), disables an old hand-written `gnome-topbar-toggle-<id>.service` if there is one, then enables and (re)starts `gnome-topbar-toggle@<id>.service`:

```ini
[Unit]
Description=GNOME Topbar Toggle (%i)
PartOf=graphical-session.target
After=graphical-session.target

[Service]
ExecStart=/usr/local/bin/gnome-topbar-toggle run %i
Restart=on-failure
RestartSec=3

[Install]
WantedBy=graphical-session.target
```

Manage instances with:

```bash
systemctl --user status 'gnome-topbar-toggle@*'
systemctl --user disable --now gnome-topbar-toggle@<id>.service
```

## Development

```bash
cargo test                          # unit tests
cargo test -- --include-ignored     # + integration tests against the systemd user manager
```
