//! Process execution.
//!
//! Every run is started as `systemd-run --user --scope -- systemd-cat -- <argv>`:
//! - the transient scope moves the run (and everything it spawns, even with
//!   `setsid`/`&`) out of the tray service's cgroup, so restarting or stopping the
//!   tray never kills launched apps, and stopping the scope stops all of them;
//! - `systemd-cat` connects stdout/stderr to the journal, so nothing ever writes
//!   into a pipe that nobody reads (a full 64 KiB pipe used to freeze ghostty/ffplay).
//!
//! Workers report back through an mpsc channel drained on the GTK main loop.

use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::Sender;
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tracing::{info, warn};

pub type RunId = u64;

static UNIT_COUNTER: AtomicU32 = AtomicU32::new(0);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Success,
    Failed(i32),
    Signaled(i32),
}

impl Outcome {
    fn from_status(status: ExitStatus) -> Self {
        match status.code() {
            Some(0) => Outcome::Success,
            Some(c) => Outcome::Failed(c),
            None => Outcome::Signaled(status.signal().unwrap_or(0)),
        }
    }

    /// SIGTERM/SIGKILL: the run was stopped (by the tray, the user, or the
    /// session), which is not an error worth reporting.
    pub fn is_stop(self) -> bool {
        matches!(self, Outcome::Signaled(libc::SIGTERM | libc::SIGKILL))
    }

    pub fn describe(self) -> String {
        match self {
            Outcome::Success => "exit code 0".into(),
            Outcome::Failed(c) => format!("exit code {c}"),
            Outcome::Signaled(s) => format!("killed by signal {s}"),
        }
    }
}

#[derive(Debug)]
pub enum RunEvent {
    Started {
        run: RunId,
        pid: u32,
    },
    SpawnFailed {
        run: RunId,
        error: String,
    },
    /// The direct child (the script / app command) exited.
    Exited {
        run: RunId,
        outcome: Outcome,
        log_tail: String,
    },
    /// Every process of the run's scope is gone (only for tracked runs).
    ScopeEmpty {
        run: RunId,
    },
    /// A Toggle scope from a previous tray process is still alive (found at startup).
    Found {
        unit: String,
    },
    /// `systemctl stop` failed and nothing was killed; the run is still alive.
    StopFailed {
        run: RunId,
        error: String,
    },
}

/// Instance ids are restricted to `[A-Za-z0-9-]` (1–64 chars), so the mapping
/// to unit names, journal tags and systemd instance names is injective and
/// needs no escaping.
pub fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && !id.starts_with('-')
        && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

/// Identifiers derived from the instance id, safe for unit names and journal tags.
#[derive(Clone)]
pub struct Names {
    sid: String,
}

impl Names {
    /// `id` must satisfy [`valid_id`]; '-' becomes '_' so the sid never
    /// contains the separator used in unit names.
    pub fn new(id: &str) -> Self {
        Self {
            sid: id.replace('-', "_"),
        }
    }

    /// Journal identifier (SYSLOG_IDENTIFIER) of everything the runs print.
    pub fn log_tag(&self) -> String {
        format!("bash-toggle-{}", self.sid)
    }

    fn unit_prefix(&self) -> String {
        format!("bash-toggle-{}-", self.sid)
    }

    /// Toggle units are marked with a `t` so that only they are re-attached
    /// after a tray restart; Task/Launch leftovers (`u`) are independent apps.
    pub fn new_unit(&self, toggle: bool) -> String {
        let ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0);
        // pid + counter keep names unique even within the same millisecond.
        let n = UNIT_COUNTER.fetch_add(1, Ordering::Relaxed);
        let kind = if toggle { 't' } else { 'u' };
        format!(
            "{}{kind}{ms}_{}_{n}.scope",
            self.unit_prefix(),
            std::process::id()
        )
    }

    /// The stamp part of one of this instance's Toggle units, if it is one.
    /// Unmarked names (`<ms>_<pid>_<n>`) are from the first release, which only
    /// had Toggle behaviour.
    fn toggle_stamp<'a>(&self, unit: &'a str) -> Option<&'a str> {
        let rest = unit
            .strip_prefix(&self.unit_prefix())?
            .strip_suffix(".scope")?;
        let stamp = rest.strip_prefix('t').unwrap_or(rest);
        let ok = stamp.starts_with(|c: char| c.is_ascii_digit())
            && stamp.bytes().all(|b| b.is_ascii_digit() || b == b'_');
        ok.then_some(stamp)
    }
}

pub struct RunSpec {
    pub run: RunId,
    pub unit: String,
    pub log_tag: String,
    pub argv: Vec<OsString>,
    /// Keep reporting until the whole scope is empty (Toggle mode).
    pub track_scope: bool,
    pub env_remove: Vec<String>,
}

pub fn start(spec: RunSpec, tx: Sender<RunEvent>) {
    thread::spawn(move || {
        let since = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let mut cmd = Command::new("systemd-run");
        cmd.args(["--user", "--scope", "--collect", "--quiet"])
            .arg(format!("--unit={}", spec.unit))
            // SIGTERM first, SIGKILL whatever is left after 5 s.
            .arg("--property=TimeoutStopSec=5")
            .arg("--")
            .arg("systemd-cat")
            .arg(format!("--identifier={}", spec.log_tag))
            .arg("--")
            .args(&spec.argv)
            .current_dir(dirs::home_dir().unwrap_or_else(|| PathBuf::from("/")))
            .stdin(Stdio::null())
            // Only systemd-run/systemd-cat write here (their own errors, before
            // the final exec replaces fd 2 with the journal stream). It is
            // drained by a thread, so it can never block anything.
            .stderr(Stdio::piped());
        for var in &spec.env_remove {
            cmd.env_remove(var);
        }

        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                let _ = tx.send(RunEvent::SpawnFailed {
                    run: spec.run,
                    error: format!("could not start systemd-run: {e}"),
                });
                return;
            }
        };
        let launcher_err = child.stderr.take().map(|mut err| {
            let (etx, erx) = std::sync::mpsc::channel();
            thread::spawn(move || {
                let mut buf = Vec::new();
                let _ = (&mut err).take(4096).read_to_end(&mut buf);
                let _ = etx.send(String::from_utf8_lossy(&buf).trim().to_string());
                // Keep draining (never expected) so a writer can't block.
                let _ = std::io::copy(&mut err, &mut std::io::sink());
            });
            erx
        });
        info!(unit = %spec.unit, pid = child.id(), "run started");
        let _ = tx.send(RunEvent::Started {
            run: spec.run,
            pid: child.id(),
        });

        let outcome = match child.wait() {
            Ok(status) => Outcome::from_status(status),
            Err(e) => {
                warn!("wait failed: {e}");
                Outcome::Failed(-1)
            }
        };
        info!(unit = %spec.unit, ?outcome, "run exited");
        let log_tail = if outcome == Outcome::Success || outcome.is_stop() {
            String::new()
        } else {
            // journald ingests asynchronously; retry briefly (a run that printed
            // nothing just yields an empty tail after ~1 s).
            let mut tail = String::new();
            for _ in 0..5 {
                thread::sleep(Duration::from_millis(200));
                tail = log_tail(&spec.log_tag, child.id(), since);
                if !tail.is_empty() {
                    break;
                }
            }
            if tail.is_empty() {
                // Nothing in the journal: the scope or systemd-cat may have
                // failed before the target ran (e.g. command not found).
                tail = launcher_err
                    .and_then(|rx| rx.recv_timeout(Duration::from_millis(500)).ok())
                    .unwrap_or_default();
            }
            tail
        };
        let _ = tx.send(RunEvent::Exited {
            run: spec.run,
            outcome,
            log_tail,
        });

        if spec.track_scope {
            wait_scope_empty(&spec.unit);
            let _ = tx.send(RunEvent::ScopeEmpty { run: spec.run });
        }
    });
}

/// Watch an already running scope (re-attached after a tray restart).
pub fn watch(run: RunId, unit: String, tx: Sender<RunEvent>) {
    thread::spawn(move || {
        wait_scope_empty(&unit);
        let _ = tx.send(RunEvent::ScopeEmpty { run });
    });
}

/// Stop a run's scope: SIGTERM to every process, SIGKILL after TimeoutStopSec.
/// `live_pid` must only be given while the direct child has not exited yet
/// (it is the fallback target if systemd cannot stop the scope).
pub fn stop(run: RunId, unit: String, live_pid: Option<u32>, tx: Sender<RunEvent>) {
    thread::spawn(move || {
        info!(%unit, "stopping");
        let mut error = String::new();
        // Retry briefly: right after Run, systemd-run may not have registered
        // the scope yet ("Unit ... not loaded").
        for attempt in 0..5 {
            if attempt > 0 {
                thread::sleep(Duration::from_millis(300));
            }
            match Command::new("systemctl")
                .args(["--user", "stop", "--"])
                .arg(&unit)
                .stdin(Stdio::null())
                .output()
            {
                Ok(o) if o.status.success() => return,
                Ok(o) => error = String::from_utf8_lossy(&o.stderr).trim().to_string(),
                Err(e) => error = e.to_string(),
            }
        }
        if control_group(&unit).is_none() {
            // Ended by itself in the meantime: ScopeEmpty/Exited report it.
            return;
        }
        if let Some(pid) = live_pid {
            warn!(%unit, pid, %error, "systemctl stop failed, sending SIGTERM to the direct child");
            // SAFETY: plain kill(2) on our own, not yet reaped, child.
            unsafe {
                libc::kill(pid as libc::pid_t, libc::SIGTERM);
            }
        } else {
            warn!(%unit, %error, "systemctl stop failed");
            let _ = tx.send(RunEvent::StopFailed { run, error });
        }
    });
}

/// Look for a still-running scope of this instance (e.g. the tray was restarted).
pub fn find_existing(names: Names, tx: Sender<RunEvent>) {
    thread::spawn(move || {
        let Ok(out) = Command::new("systemctl")
            .args([
                "--user",
                "list-units",
                "--type=scope",
                "--state=active",
                "--plain",
                "--no-legend",
                "--no-pager",
            ])
            .arg(format!("{}*", names.unit_prefix()))
            .stdin(Stdio::null())
            .output()
        else {
            return;
        };
        let text = String::from_utf8_lossy(&out.stdout);
        // Newest = largest millisecond stamp.
        let newest = text
            .lines()
            .filter_map(|l| l.split_whitespace().next())
            .filter_map(|u| names.toggle_stamp(u).map(|stamp| (stamp, u)))
            .max_by_key(|(stamp, _)| {
                stamp
                    .split('_')
                    .next()
                    .and_then(|ms| ms.parse::<u128>().ok())
                    .unwrap_or(0)
            });
        if let Some((_, unit)) = newest {
            let _ = tx.send(RunEvent::Found {
                unit: unit.to_string(),
            });
        }
    });
}

/// Fire-and-forget helper for auxiliary windows (log viewer, editor): own
/// scope, so they survive tray restarts.
pub fn spawn_detached(argv: Vec<OsString>, env_remove: Vec<String>) {
    thread::spawn(move || {
        let mut cmd = Command::new("systemd-run");
        cmd.args(["--user", "--scope", "--collect", "--quiet", "--"])
            .args(&argv)
            .current_dir(dirs::home_dir().unwrap_or_else(|| PathBuf::from("/")))
            .stdin(Stdio::null());
        for var in &env_remove {
            cmd.env_remove(var);
        }
        let status = cmd.status();
        if let Err(e) = status {
            warn!("could not spawn {argv:?}: {e}");
        }
    });
}

fn wait_scope_empty(unit: &str) {
    // By the time the direct child has exited, systemd-run has registered the
    // scope, so it either still has a cgroup or is already gone. A
    // "deactivating" scope (being stopped) still has processes: keep polling.
    let Some(cgroup) = control_group(unit) else {
        return;
    };
    let events = PathBuf::from(format!("/sys/fs/cgroup{cgroup}/cgroup.events"));
    loop {
        match fs::read_to_string(&events) {
            Err(_) => return,
            Ok(s) if s.lines().any(|l| l.trim() == "populated 0") => return,
            Ok(_) => thread::sleep(Duration::from_millis(500)),
        }
    }
}

/// The unit's cgroup path, or None if the unit is gone / has no processes.
fn control_group(unit: &str) -> Option<String> {
    let out = Command::new("systemctl")
        .args(["--user", "show", "--property=ControlGroup", "--value", "--"])
        .arg(unit)
        .stdin(Stdio::null())
        .output()
        .ok()?;
    let cgroup = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (!cgroup.is_empty()).then_some(cgroup)
}

/// Last lines printed by one run. systemd-run and systemd-cat both exec, so the
/// journal stream's _PID is the direct child's pid (shared by its descendants).
fn log_tail(tag: &str, pid: u32, since: u64) -> String {
    let out = Command::new("journalctl")
        .args(["--user", "--no-pager", "--output=cat", "--lines=8"])
        .arg(format!("--identifier={tag}"))
        .arg(format!("_PID={pid}"))
        .arg(format!("--since=@{since}"))
        .stdin(Stdio::null())
        .output();
    let text = match out {
        Ok(o) => String::from_utf8_lossy(&o.stdout).trim().to_string(),
        Err(_) => String::new(),
    };
    // Notifications get unwieldy past a few hundred characters.
    match text.char_indices().rev().nth(400) {
        Some((i, _)) => format!("…{}", &text[i..]),
        None => text,
    }
}

/// argv for a script: run it directly if it is executable with a shebang
/// (so python/zsh/... scripts work), otherwise through bash.
pub fn script_argv(path: &Path) -> Result<Vec<OsString>, String> {
    let meta = fs::metadata(path).map_err(|e| format!("{}: {e}", path.display()))?;
    if !meta.is_file() {
        return Err(format!("{} is not a file", path.display()));
    }
    let executable = meta.permissions().mode() & 0o111 != 0;
    let mut magic = [0u8; 2];
    let shebang = fs::File::open(path)
        .and_then(|mut f| f.read_exact(&mut magic))
        .is_ok()
        && &magic == b"#!";
    Ok(if executable && shebang {
        vec![path.as_os_str().to_owned()]
    } else {
        vec!["bash".into(), path.as_os_str().to_owned()]
    })
}

/// argv for an installed application, from its .desktop `Exec` line.
pub fn exec_argv(exec: &OsStr) -> Result<Vec<OsString>, String> {
    let argv = glib::shell_parse_argv(exec).map_err(|e| format!("invalid Exec line: {e}"))?;
    let argv: Vec<OsString> = argv
        .into_iter()
        .filter_map(|arg| {
            let s = arg.to_string_lossy();
            // Flatpak file-forwarding markers.
            if s == "@@" || s == "@@u" {
                return None;
            }
            let cleaned = strip_field_codes(&s);
            if cleaned.is_empty() && !s.is_empty() {
                None
            } else {
                Some(OsString::from(cleaned))
            }
        })
        .collect();
    if argv.is_empty() {
        return Err("empty Exec line".into());
    }
    Ok(argv)
}

/// Remove desktop-entry field codes (%f, %U, %i, ...), keeping literal `%%` as `%`.
fn strip_field_codes(arg: &str) -> String {
    let mut out = String::with_capacity(arg.len());
    let mut chars = arg.chars();
    while let Some(c) = chars.next() {
        if c == '%' {
            if let Some('%') = chars.next() {
                out.push('%')
            }
        } else {
            out.push(c);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unit_ownership_does_not_cross_ids() {
        let a = Names::new("claude");
        let b = Names::new("claude-scratchpad");
        let unit_b = b.new_unit(true);
        assert!(b.toggle_stamp(&unit_b).is_some());
        assert!(a.toggle_stamp(&unit_b).is_none());
        // Task/Launch units are never re-attached.
        assert!(b.toggle_stamp(&b.new_unit(false)).is_none());
        // First-release names (no marker) count as Toggle.
        assert!(
            b.toggle_stamp("bash-toggle-claude_scratchpad-1797863616855_0_0.scope")
                .is_some()
        );
    }

    #[test]
    fn id_validation() {
        assert!(valid_id("claude-scratchpad"));
        assert!(valid_id("app0"));
        for bad in ["", "my cam", "cámara", "a_b", "a.b", "-x", &"x".repeat(65)] {
            assert!(!valid_id(bad), "{bad:?}");
        }
    }

    #[test]
    #[ignore]
    fn itest_missing_command_reports_launcher_error() {
        let names = Names::new("itest");
        let (tx, rx) = mpsc::channel();
        start(
            RunSpec {
                run: 1,
                unit: names.new_unit(false),
                log_tag: names.log_tag(),
                argv: vec!["/nonexistent/command".into()],
                track_scope: false,
                env_remove: vec![],
            },
            tx,
        );
        assert!(matches!(next(&rx, 5), RunEvent::Started { .. }));
        match next(&rx, 10) {
            RunEvent::Exited {
                outcome, log_tail, ..
            } => {
                assert_ne!(outcome, Outcome::Success);
                assert!(log_tail.contains("No such file"), "tail: {log_tail:?}");
            }
            e => panic!("unexpected {e:?}"),
        }
    }

    // --- Integration tests against the real systemd user manager. ---
    // Run with: cargo test -- --ignored

    use std::sync::mpsc;

    fn run_bash(script: &str, track_scope: bool) -> (String, mpsc::Receiver<RunEvent>) {
        let names = Names::new("itest");
        let unit = names.new_unit(track_scope);
        let (tx, rx) = mpsc::channel();
        start(
            RunSpec {
                run: 1,
                unit: unit.clone(),
                log_tag: names.log_tag(),
                argv: vec!["bash".into(), "-c".into(), script.into()],
                track_scope,
                env_remove: vec![],
            },
            tx,
        );
        (unit, rx)
    }

    fn next(rx: &mpsc::Receiver<RunEvent>, secs: u64) -> RunEvent {
        rx.recv_timeout(Duration::from_secs(secs))
            .expect("timed out waiting for run event")
    }

    #[test]
    #[ignore]
    fn itest_exit_code_and_log_tail() {
        let (_, rx) = run_bash("echo to-stdout; echo to-stderr >&2; exit 3", false);
        assert!(matches!(next(&rx, 5), RunEvent::Started { .. }));
        match next(&rx, 10) {
            RunEvent::Exited {
                outcome, log_tail, ..
            } => {
                assert_eq!(outcome, Outcome::Failed(3));
                assert!(log_tail.contains("to-stderr"), "tail: {log_tail:?}");
            }
            e => panic!("unexpected {e:?}"),
        }
    }

    #[test]
    #[ignore]
    fn itest_large_output_does_not_block() {
        // 200 KB in a handful of long lines (avoids journald's per-line rate
        // limit): would have filled the old 64 KiB pipe and hung forever.
        let (_, rx) = run_bash(
            "head -c 100000 /dev/zero | tr '\\0' x; head -c 100000 /dev/zero | tr '\\0' y >&2",
            false,
        );
        assert!(matches!(next(&rx, 5), RunEvent::Started { .. }));
        match next(&rx, 15) {
            RunEvent::Exited { outcome, .. } => assert_eq!(outcome, Outcome::Success),
            e => panic!("unexpected {e:?}"),
        }
    }

    #[test]
    #[ignore]
    fn itest_tracks_detached_children() {
        let (_, rx) = run_bash("setsid sleep 2 >/dev/null 2>&1 & exit 0", true);
        assert!(matches!(next(&rx, 5), RunEvent::Started { .. }));
        let t0 = std::time::Instant::now();
        assert!(matches!(
            next(&rx, 5),
            RunEvent::Exited {
                outcome: Outcome::Success,
                ..
            }
        ));
        assert!(matches!(next(&rx, 10), RunEvent::ScopeEmpty { .. }));
        assert!(
            t0.elapsed() >= Duration::from_millis(1500),
            "scope ended too early"
        );
    }

    #[test]
    #[ignore]
    fn itest_stop_kills_whole_scope() {
        // A detached grandchild (own session) must die together with the direct child.
        let (unit, rx) = run_bash("setsid sleep 60 & exec sleep 60", true);
        let pid = match next(&rx, 5) {
            RunEvent::Started { pid, .. } => pid,
            e => panic!("unexpected {e:?}"),
        };
        thread::sleep(Duration::from_millis(500));
        let (stx, _srx) = mpsc::channel();
        stop(1, unit, Some(pid), stx);
        assert!(matches!(
            next(&rx, 10),
            RunEvent::Exited {
                outcome: Outcome::Signaled(_),
                ..
            }
        ));
        assert!(matches!(next(&rx, 10), RunEvent::ScopeEmpty { .. }));
    }

    #[test]
    fn exec_line_field_codes() {
        let argv = exec_argv(OsStr::new("firefox-esr %u --name=x%%y")).unwrap();
        assert_eq!(
            argv,
            vec![OsString::from("firefox-esr"), "--name=x%y".into()]
        );
        let argv = exec_argv(OsStr::new(
            "/usr/bin/flatpak run --file-forwarding org.app @@u %U @@",
        ))
        .unwrap();
        assert_eq!(argv.last().unwrap(), "org.app");
    }
}
