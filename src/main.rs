mod config;
mod dialogs;
mod icon;
mod runner;

use config::{LoadOutcome, Mode, PersistentConfig};
use emoji_picker::{EmojiPicker, EmojiPickerConfig};
use gtk::gio;
use gtk::prelude::*;
use icon::Visual;
use notify_rust::Notification;
use runner::{Names, Outcome, RunEvent, RunId, RunSpec};
use std::cell::RefCell;
use std::ffi::OsString;
use std::rc::Rc;
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant};
use tracing::{debug, error, info, warn};
use tray_icon::menu::{CheckMenuItem, Menu, MenuEvent, MenuItem, PredefinedMenuItem, Submenu};
use tray_icon::{TrayIcon, TrayIconBuilder};

const FLASH_OK: Duration = Duration::from_millis(1500);
const FLASH_ERR: Duration = Duration::from_secs(2);
/// Launch mode only reports failures that happen this soon after starting;
/// later exits are the launched app's own business.
const LAUNCH_FAILURE_WINDOW: Duration = Duration::from_secs(10);

/// What the instance is doing right now. Every run has a unique id; events
/// from any run that is no longer current are ignored, so late timers/threads
/// can never overwrite a newer run.
enum Phase {
    Idle,
    Running {
        run: RunId,
        unit: String,
        /// Direct child's pid while it is alive (None once reaped).
        pid: Option<u32>,
        stopping: bool,
        exit: Option<Outcome>,
    },
}

struct MenuItems {
    menu: Menu,
    info: MenuItem,
    action: MenuItem,
    modes: Vec<(Mode, CheckMenuItem)>,
    // Mode-specific items, inserted right after the Mode submenu.
    choose_script: MenuItem,
    edit: MenuItem,
    choose_app: MenuItem,
}

/// Position of the first mode-specific item (after info, action, separator, Mode).
const MODE_ITEMS_POS: usize = 4;

struct App {
    id: String,
    names: Names,
    config: PersistentConfig,
    phase: Phase,
    flash: Option<(Visual, glib::SourceId)>,
    next_run: RunId,
    /// Last Launch-mode run and when it started, to report a failure that
    /// happens right after start.
    last_launch: Option<(RunId, Instant)>,
    /// The config file exists but could not be read: never overwrite it.
    read_only: bool,
    tray: TrayIcon,
    items: MenuItems,
    tx: Sender<RunEvent>,
    /// Environment variables the tray set for itself that must not leak into runs.
    env_remove: Vec<String>,
}

type Shared = Rc<RefCell<App>>;

fn main() {
    tracing_subscriber::fmt()
        .with_ansi(std::io::IsTerminal::is_terminal(&std::io::stderr()))
        .init();

    let args: Vec<String> = std::env::args().collect();
    let usage = || -> ! {
        eprintln!(
            "Usage:\n  gnome-topbar-toggle [run] <id>     start the tray toggle <id>\n  \
             gnome-topbar-toggle install <id>   install and start a systemd user service for <id>\n\n\
             <id>: letters, digits and '-' (max 64)"
        );
        std::process::exit(2);
    };
    let (cmd, id) = match args.as_slice() {
        [_, cmd, id] if cmd == "run" || cmd == "install" => (cmd.as_str(), id.clone()),
        [_, id] if id != "run" && id != "install" => ("run", id.clone()),
        _ => usage(),
    };
    if !runner::valid_id(&id) {
        eprintln!("Invalid id {id:?}");
        usage();
    }
    if cmd == "install" {
        std::process::exit(install::install(&id));
    }
    info!("Starting gnome-topbar-toggle with ID: {id}");

    // The tray (and the emoji picker positioned at the pointer) needs X11, but
    // launched apps must get the session's real backend.
    let mut env_remove = Vec::new();
    if std::env::var_os("GDK_BACKEND").is_none() {
        // SAFETY: single-threaded at this point, before GTK starts.
        unsafe { std::env::set_var("GDK_BACKEND", "x11") };
        env_remove.push("GDK_BACKEND".to_string());
    }

    if let Err(e) = gtk::init() {
        error!("Failed to initialize GTK: {e}");
        std::process::exit(1);
    }

    let (config, outcome) = PersistentConfig::load(&id);
    let (tx, rx) = mpsc::channel();
    let items = build_menu_items();
    let menu = items.menu.clone();
    let mode_menu = Submenu::new("Mode", true);
    for (_, item) in &items.modes {
        let _ = mode_menu.append(item);
    }
    let built = menu.append_items(&[
        &items.info,
        &items.action,
        &PredefinedMenuItem::separator(),
        &mode_menu,
        &MenuItem::with_id("show_log", "Show Log", true, None),
        &PredefinedMenuItem::separator(),
        &MenuItem::with_id("select_emoji", "Choose Emoji…", true, None),
        &PredefinedMenuItem::separator(),
        &MenuItem::with_id("quit", "Quit", true, None),
    ]);
    if let Err(e) = built {
        error!("Failed to build menu: {e}");
        std::process::exit(1);
    }

    let mut builder = TrayIconBuilder::new()
        .with_id(&id)
        .with_temp_dir_path(std::env::temp_dir().join(format!("tray-icon-{id}")))
        .with_menu(Box::new(menu));
    if let Some(icon) = icon::render(&config.emoji, Visual::Idle) {
        builder = builder.with_icon(icon);
    }
    let tray = match builder.build() {
        Ok(t) => t,
        Err(e) => {
            error!("Failed to create tray icon: {e}");
            std::process::exit(1);
        }
    };

    let app: Shared = Rc::new(RefCell::new(App {
        names: Names::new(&id),
        id,
        config,
        phase: Phase::Idle,
        flash: None,
        next_run: 1,
        last_launch: None,
        read_only: matches!(&outcome, LoadOutcome::Corrupt { backup: None, .. }),
        tray,
        items,
        tx: tx.clone(),
        env_remove,
    }));
    app.borrow().refresh_ui();
    app.borrow().sync_mode_items();

    match outcome {
        LoadOutcome::Loaded => {}
        LoadOutcome::Missing => app.borrow().notify(
            "New toggle",
            "Right-click the icon → Choose Script… (or Mode → Launch to open an application)",
        ),
        LoadOutcome::Corrupt { backup, error } => {
            let where_ = match backup {
                Some(b) => format!("A copy was kept at {}.", b.display()),
                None => "Changes will not be saved until the file is fixed.".into(),
            };
            warn!("config unreadable: {error}");
            app.borrow().notify(
                "Configuration could not be read",
                &format!("Using defaults. {error}. {where_}"),
            );
        }
    }

    // Re-attach to a run that survived a tray restart.
    runner::find_existing(app.borrow().names.clone(), tx);

    let picker = {
        let app = Rc::clone(&app);
        EmojiPicker::new(EmojiPickerConfig::default(), move |emoji| {
            app.borrow_mut().set_emoji(emoji);
        })
    };

    install_event_loop(app, picker, rx);
    gtk::main();
}

fn build_menu_items() -> MenuItems {
    MenuItems {
        menu: Menu::new(),
        info: MenuItem::with_id("info", "", false, None),
        action: MenuItem::with_id("action", "▶ Run", true, None),
        modes: Mode::ALL
            .iter()
            .map(|&m| {
                (
                    m,
                    CheckMenuItem::with_id(m.menu_id(), m.label(), true, false, None),
                )
            })
            .collect(),
        choose_script: MenuItem::with_id("choose_script", "Choose Script…", true, None),
        edit: MenuItem::with_id("edit_script", "Edit Script", true, None),
        choose_app: MenuItem::with_id("choose_app", "Choose Application…", true, None),
    }
}

/// One timer drains both tray menu events and worker events on the main loop.
fn install_event_loop(app: Shared, picker: EmojiPicker, rx: Receiver<RunEvent>) {
    let menu_rx = MenuEvent::receiver();
    glib::timeout_add_local(Duration::from_millis(50), move || {
        while let Ok(event) = menu_rx.try_recv() {
            debug!("menu: {:?}", event.id);
            handle_menu(&app, &picker, event.id.as_ref());
        }
        while let Ok(event) = rx.try_recv() {
            debug!("run event: {event:?}");
            App::on_run_event(&app, event);
        }
        glib::ControlFlow::Continue
    });
}

fn handle_menu(app: &Shared, picker: &EmojiPicker, id: &str) {
    match id {
        "action" => App::on_action(app),
        "choose_script" => {
            let current = app.borrow().config.script_path.clone();
            let app = Rc::clone(app);
            dialogs::choose_script(current.as_deref(), move |path| {
                let mut a = app.borrow_mut();
                a.config.script_path = Some(path);
                a.target_changed();
            });
        }
        "choose_app" => {
            let app = Rc::clone(app);
            dialogs::choose_app(move |desktop_id| {
                let mut a = app.borrow_mut();
                a.config.app_id = Some(desktop_id);
                a.target_changed();
            });
        }
        "edit_script" => app.borrow().edit_script(),
        "show_log" => app.borrow().show_log(),
        "select_emoji" => {
            if picker.is_visible() {
                picker.hide();
                return;
            }
            picker.refresh_recents(&app.borrow().config.recents);
            let (x, y) = pointer_position().unwrap_or((200, 200));
            picker.show_at(x, y);
        }
        "quit" => {
            // Runs live in their own systemd scopes and keep running; a restarted
            // tray re-attaches to them.
            info!("Exiting");
            gtk::main_quit();
        }
        other => {
            if let Some(&mode) = Mode::ALL.iter().find(|m| m.menu_id() == other) {
                app.borrow_mut().set_mode(mode);
            }
        }
    }
}

fn pointer_position() -> Option<(i32, i32)> {
    let display = gtk::gdk::Display::default()?;
    let pointer = display.default_seat()?.pointer()?;
    let (_, x, y) = pointer.position();
    Some((x, y))
}

impl App {
    fn visual(&self) -> Visual {
        match &self.phase {
            Phase::Running { stopping: true, .. } => Visual::Stopping,
            Phase::Running { .. } => Visual::Running,
            Phase::Idle => self.flash.as_ref().map_or(Visual::Idle, |(v, _)| *v),
        }
    }

    /// What the current mode runs: the script (Toggle) or the app (Launch).
    fn target_label(&self) -> String {
        match self.config.mode {
            Mode::Toggle => match &self.config.script_path {
                None => "No script chosen".into(),
                Some(path) => path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| path.display().to_string()),
            },
            Mode::Launch => match &self.config.app_id {
                None => "No application chosen".into(),
                Some(id) => gio::DesktopAppInfo::new(id)
                    .map(|a| a.display_name().to_string())
                    .unwrap_or_else(|| format!("{id} (not installed)")),
            },
        }
    }

    /// Show only the items that apply to the current mode.
    fn sync_mode_items(&self) {
        let m = &self.items;
        for item in [&m.choose_script, &m.edit, &m.choose_app] {
            let _ = m.menu.remove(item);
        }
        let wanted: &[&MenuItem] = match self.config.mode {
            Mode::Toggle => &[&m.choose_script, &m.edit],
            Mode::Launch => &[&m.choose_app],
        };
        for (i, item) in wanted.iter().enumerate() {
            if let Err(e) = m.menu.insert(*item, MODE_ITEMS_POS + i) {
                warn!("menu insert failed: {e}");
            }
        }
    }

    fn refresh_ui(&self) {
        if let Some(icon) = icon::render(&self.config.emoji, self.visual()) {
            let _ = self.tray.set_icon(Some(icon));
        }
        let (text, enabled) = match &self.phase {
            Phase::Running { stopping: true, .. } => ("Stopping…", false),
            Phase::Running { .. } => ("■ Stop", true),
            Phase::Idle => ("▶ Run", true),
        };
        self.items.action.set_text(text);
        self.items.action.set_enabled(enabled);
        self.items.info.set_text(format!(
            "{} {} · {}",
            self.config.emoji,
            self.target_label(),
            self.id
        ));
        for (mode, item) in &self.items.modes {
            item.set_checked(*mode == self.config.mode);
        }
        self.items
            .edit
            .set_enabled(self.config.script_path.is_some());
    }

    fn notify(&self, summary: &str, body: &str) {
        let appname = format!("Topbar Toggle ({})", self.id);
        let summary = format!("{} {summary}", self.config.emoji);
        let body = body.to_string();
        // D-Bus round trip off the main loop.
        std::thread::spawn(move || {
            if let Err(e) = Notification::new()
                .appname(&appname)
                .summary(&summary)
                .body(&body)
                .show()
            {
                warn!("notification failed: {e}");
            }
        });
    }

    fn save(&self) {
        if self.read_only {
            warn!("config is unreadable on disk; not overwriting it");
            self.notify(
                "Configuration not saved",
                "The config file could not be read at startup, so it is not overwritten.",
            );
            return;
        }
        if let Err(e) = self.config.save(&self.id) {
            error!("could not save config: {e}");
            self.notify("Could not save configuration", &e.to_string());
        }
    }

    fn set_emoji(&mut self, emoji: String) {
        self.config.recents.retain(|e| e != &emoji);
        self.config.recents.insert(0, emoji.clone());
        self.config.recents.truncate(9);
        self.config.emoji = emoji;
        self.save();
        self.refresh_ui();
    }

    fn target_changed(&mut self) {
        self.save();
        self.refresh_ui();
        self.notify("Target updated", &self.target_label());
    }

    fn set_mode(&mut self, mode: Mode) {
        let changed = self.config.mode != mode;
        self.config.mode = mode;
        self.save();
        // Re-sync all check items (muda toggles the clicked one by itself).
        self.refresh_ui();
        if changed {
            self.sync_mode_items();
        }
    }

    fn set_flash(app: &Shared, visual: Visual, duration: Duration) {
        let mut a = app.borrow_mut();
        if let Some((_, old)) = a.flash.take() {
            old.remove();
        }
        let weak = Rc::downgrade(app);
        let source = glib::timeout_add_local_once(duration, move || {
            if let Some(app) = weak.upgrade() {
                let mut a = app.borrow_mut();
                a.flash = None;
                a.refresh_ui();
            }
        });
        a.flash = Some((visual, source));
        a.refresh_ui();
    }

    fn clear_flash(&mut self) {
        if let Some((_, source)) = self.flash.take() {
            source.remove();
        }
    }

    fn on_action(app: &Shared) {
        let mut a = app.borrow_mut();
        let (run, unit, pid) = match &mut a.phase {
            Phase::Running { stopping: true, .. } => return,
            Phase::Running {
                run,
                unit,
                pid,
                stopping,
                ..
            } => {
                *stopping = true;
                (*run, unit.clone(), *pid)
            }
            Phase::Idle => {
                drop(a);
                App::start(app);
                return;
            }
        };
        a.refresh_ui();
        runner::stop(run, unit, pid, a.tx.clone());
    }

    fn build_argv(&self) -> Result<Vec<OsString>, String> {
        match self.config.mode {
            Mode::Toggle => match &self.config.script_path {
                None => Err("No script yet: right-click → Choose Script…".into()),
                Some(path) => runner::script_argv(path),
            },
            Mode::Launch => {
                let Some(desktop_id) = &self.config.app_id else {
                    return Err("No application yet: right-click → Choose Application…".into());
                };
                let info = gio::DesktopAppInfo::new(desktop_id)
                    .ok_or_else(|| format!("{desktop_id} is not installed"))?;
                let exec = info
                    .commandline()
                    .ok_or_else(|| format!("{desktop_id} has no Exec line"))?;
                runner::exec_argv(exec.as_os_str())
            }
        }
    }

    fn start(app: &Shared) {
        let mut a = app.borrow_mut();
        a.clear_flash();
        let argv = match a.build_argv() {
            Ok(argv) => argv,
            Err(msg) => {
                a.notify("Cannot run", &msg);
                drop(a);
                App::set_flash(app, Visual::Error, FLASH_ERR);
                return;
            }
        };
        let run = a.next_run;
        a.next_run += 1;
        let mode = a.config.mode;
        let unit = a.names.new_unit(mode == Mode::Toggle);
        info!(run, %unit, ?mode, ?argv, "starting");
        runner::start(
            RunSpec {
                run,
                unit: unit.clone(),
                log_tag: a.names.log_tag(),
                argv,
                track_scope: mode == Mode::Toggle,
                env_remove: a.env_remove.clone(),
            },
            a.tx.clone(),
        );
        if mode == Mode::Launch {
            a.last_launch = Some((run, Instant::now()));
        } else {
            a.phase = Phase::Running {
                run,
                unit,
                pid: None,
                stopping: false,
                exit: None,
            };
        }
        a.refresh_ui();
    }

    /// Is `run` the last Launch run, still inside its failure-report window?
    fn recent_launch(&self, run: RunId) -> bool {
        self.last_launch
            .is_some_and(|(r, t)| r == run && t.elapsed() < LAUNCH_FAILURE_WINDOW)
    }

    fn current_run(&self) -> Option<RunId> {
        match self.phase {
            Phase::Running { run, .. } => Some(run),
            Phase::Idle => None,
        }
    }

    fn on_run_event(app: &Shared, event: RunEvent) {
        let mut a = app.borrow_mut();
        let is_current = |a: &App, r: RunId| a.current_run() == Some(r);
        match event {
            RunEvent::Started { run, pid } => {
                if let Phase::Running {
                    run: cur, pid: p, ..
                } = &mut a.phase
                    && *cur == run
                {
                    *p = Some(pid);
                }
                if a.recent_launch(run) {
                    drop(a);
                    App::set_flash(app, Visual::Ok, FLASH_OK);
                }
            }
            RunEvent::SpawnFailed { run, error } => {
                let current = is_current(&a, run);
                if current || a.recent_launch(run) {
                    a.notify("Could not start", &error);
                    if current {
                        a.phase = Phase::Idle;
                    }
                    drop(a);
                    App::set_flash(app, Visual::Error, FLASH_ERR);
                }
            }
            RunEvent::Exited {
                run,
                outcome,
                log_tail,
            } => {
                // A stop (ours or anyone's SIGTERM/SIGKILL) is not a failure.
                let failed = outcome != Outcome::Success && !outcome.is_stop();
                if is_current(&a, run) {
                    let Phase::Running {
                        stopping,
                        exit,
                        pid,
                        ..
                    } = &mut a.phase
                    else {
                        return;
                    };
                    let stopping = *stopping;
                    *exit = Some(outcome);
                    // Reaped: the pid may be reused, never signal it again.
                    *pid = None;
                    if failed && !stopping {
                        a.notify_failure(outcome, &log_tail);
                    }
                    // The run ends when its whole scope is empty (ScopeEmpty).
                } else if failed && a.recent_launch(run) {
                    a.notify_failure(outcome, &log_tail);
                    drop(a);
                    App::set_flash(app, Visual::Error, FLASH_ERR);
                }
            }
            RunEvent::ScopeEmpty { run } => {
                if !is_current(&a, run) {
                    return;
                }
                let Phase::Running { stopping, exit, .. } = a.phase else {
                    return;
                };
                a.phase = Phase::Idle;
                if stopping || exit.is_some_and(Outcome::is_stop) {
                    a.refresh_ui();
                } else {
                    drop(a);
                    App::flash_outcome(app, exit.unwrap_or(Outcome::Success));
                }
            }
            RunEvent::StopFailed { run, error } => {
                if let Phase::Running {
                    run: cur, stopping, ..
                } = &mut a.phase
                    && *cur == run
                {
                    *stopping = false;
                    a.notify("Could not stop", &error);
                    a.refresh_ui();
                }
            }
            RunEvent::Found { unit } => {
                // Only Toggle runs are "the" running thing of an instance; Launch
                // runs are independent apps.
                if !matches!(a.phase, Phase::Idle) || a.config.mode != Mode::Toggle {
                    return;
                }
                info!(%unit, "re-attaching to running scope");
                let run = a.next_run;
                a.next_run += 1;
                a.phase = Phase::Running {
                    run,
                    unit: unit.clone(),
                    pid: None,
                    stopping: false,
                    exit: None,
                };
                runner::watch(run, unit, a.tx.clone());
                a.refresh_ui();
            }
        }
    }

    fn flash_outcome(app: &Shared, outcome: Outcome) {
        if outcome == Outcome::Success {
            App::set_flash(app, Visual::Ok, FLASH_OK);
        } else {
            App::set_flash(app, Visual::Error, FLASH_ERR);
        }
    }

    fn notify_failure(&self, outcome: Outcome, log_tail: &str) {
        error!("{} failed: {}", self.target_label(), outcome.describe());
        let mut body = format!("{}: {}", self.target_label(), outcome.describe());
        if !log_tail.is_empty() {
            body.push('\n');
            body.push_str(log_tail);
        }
        self.notify("Run failed", &body);
    }

    fn edit_script(&self) {
        let Some(path) = &self.config.script_path else {
            return;
        };
        // Launch through our own detached scope (not GIO's plain fork) so the
        // editor survives tray restarts and gets the session environment.
        let editor = gio::AppInfo::default_for_type("text/plain", false)
            .and_then(|e| e.commandline())
            .and_then(|cmd| runner::exec_argv(cmd.as_os_str()).ok());
        let mut argv = editor.unwrap_or_else(|| vec!["xdg-open".into()]);
        argv.push(path.into());
        runner::spawn_detached(argv, self.env_remove.clone());
    }

    fn show_log(&self) {
        let tag = self.names.log_tag();
        let argv: Vec<OsString> = [
            "x-terminal-emulator",
            "-e",
            "journalctl",
            "--user",
            "--identifier",
            &tag,
            "--lines=200",
            "--follow",
        ]
        .into_iter()
        .map(OsString::from)
        .collect();
        runner::spawn_detached(argv, self.env_remove.clone());
    }
}

mod install {
    //! `gnome-topbar-toggle install <id>`: one shared systemd template unit,
    //! enabled once per instance id.

    use std::fs;
    use std::process::Command;

    const UNIT: &str = "gnome-topbar-toggle@.service";

    pub fn install(id: &str) -> i32 {
        match run(id) {
            Ok(()) => {
                println!(
                    "Instance '{id}' enabled: systemctl --user status gnome-topbar-toggle@{id}"
                );
                0
            }
            Err(e) => {
                eprintln!("install failed: {e}");
                1
            }
        }
    }

    fn run(id: &str) -> Result<(), String> {
        let exe = std::env::current_exe().map_err(|e| e.to_string())?;
        let exe = exe.to_str().ok_or("executable path is not UTF-8")?;
        if exe.contains(char::is_whitespace) || exe.contains(['%', '$', '\\', '"', '\'']) {
            return Err(format!(
                "executable path has characters systemd would interpret: {exe}"
            ));
        }
        let dir = dirs::config_dir()
            .ok_or("no config dir")?
            .join("systemd/user");
        fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let unit = format!(
            "[Unit]\n\
             Description=GNOME Topbar Toggle (%i)\n\
             PartOf=graphical-session.target\n\
             After=graphical-session.target\n\
             \n\
             [Service]\n\
             ExecStart={exe} run %i\n\
             Restart=on-failure\n\
             RestartSec=3\n\
             \n\
             [Install]\n\
             WantedBy=graphical-session.target\n"
        );
        let path = dir.join(UNIT);
        if let Ok(old) = fs::read_to_string(&path)
            && old != unit
        {
            eprintln!(
                "note: updating the shared {UNIT}; every instance will use {exe} from its next start"
            );
        }
        fs::write(&path, unit).map_err(|e| e.to_string())?;

        // Units from before the template (one hand-written file per id).
        let legacy = format!("gnome-topbar-toggle-{id}.service");
        if dir.join(&legacy).exists() {
            eprintln!("disabling the old per-instance unit {legacy}");
            systemctl(&["disable", "--now", &legacy])?;
        }

        systemctl(&["daemon-reload"])?;
        let instance = format!("gnome-topbar-toggle@{id}.service");
        systemctl(&["enable", &instance])?;
        // restart (not start) so an already running instance picks up changes.
        systemctl(&["restart", &instance])
    }

    fn systemctl(args: &[&str]) -> Result<(), String> {
        let status = Command::new("systemctl")
            .arg("--user")
            .args(args)
            .status()
            .map_err(|e| e.to_string())?;
        if status.success() {
            Ok(())
        } else {
            Err(format!("systemctl --user {} failed", args.join(" ")))
        }
    }
}
