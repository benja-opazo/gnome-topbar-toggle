//! Per-instance persistent configuration (`~/.config/bash-toggle/<id>.json`).

use serde::{Deserialize, Serialize};
use std::fs;
use std::io;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

/// How a run is tracked and what clicking the action item does while it is alive.
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug, Default)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    /// On (blue) while anything started by the run is alive, including apps the
    /// script launched; green/red when it all ends. Clicking again stops all of it.
    /// (`task` was a separate mode in an earlier version; it reads as Toggle.)
    #[default]
    #[serde(alias = "task")]
    Toggle,
    /// Start and forget: flashes green once started; clicking again starts another.
    Launch,
}

impl Mode {
    pub const ALL: [Mode; 2] = [Mode::Toggle, Mode::Launch];

    pub fn menu_id(self) -> &'static str {
        match self {
            Mode::Toggle => "mode_toggle",
            Mode::Launch => "mode_launch",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Mode::Toggle => "Toggle",
            Mode::Launch => "Launch",
        }
    }
}

/// Single-target format of an intermediate version; read only, for migration.
#[derive(Deserialize, Clone, PartialEq, Debug)]
#[serde(tag = "kind", rename_all = "lowercase")]
enum LegacyTarget {
    Script { path: PathBuf },
    App { desktop_id: String },
}

/// Each mode has its own target: Toggle runs `script_path`, Launch opens
/// `app_id`. Both are kept, so switching modes loses nothing.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct PersistentConfig {
    pub emoji: String,
    #[serde(default)]
    pub mode: Mode,
    /// Script run in Toggle mode (same field name as v0.1).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub script_path: Option<PathBuf>,
    /// Desktop id (e.g. `firefox-esr.desktop`) opened in Launch mode.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app_id: Option<String>,
    #[serde(default)]
    pub recents: Vec<String>,
    #[serde(default, skip_serializing)]
    target: Option<LegacyTarget>,
}

impl Default for PersistentConfig {
    fn default() -> Self {
        Self {
            emoji: "🚀".to_string(),
            mode: Mode::default(),
            script_path: None,
            app_id: None,
            recents: Vec::new(),
            target: None,
        }
    }
}

pub enum LoadOutcome {
    Loaded,
    Missing,
    /// The file existed but could not be used. It was copied to `backup` (if
    /// possible) so the next save does not silently destroy it.
    Corrupt {
        backup: Option<PathBuf>,
        error: String,
    },
}

impl PersistentConfig {
    pub fn path(id: &str) -> PathBuf {
        let mut path = dirs::config_dir().unwrap_or_else(|| PathBuf::from("."));
        path.push("bash-toggle");
        path.push(format!("{id}.json"));
        path
    }

    pub fn load(id: &str) -> (Self, LoadOutcome) {
        let path = Self::path(id);
        let data = match fs::read_to_string(&path) {
            Ok(d) => d,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                return (Self::default(), LoadOutcome::Missing);
            }
            Err(e) => return (Self::default(), corrupt(&path, e.to_string())),
        };
        match serde_json::from_str::<Self>(&data) {
            Ok(mut cfg) => {
                cfg.migrate();
                (cfg, LoadOutcome::Loaded)
            }
            Err(e) => (Self::default(), corrupt(&path, e.to_string())),
        }
    }

    fn migrate(&mut self) {
        // v0.1 wrote the relative placeholder "script.sh" when nothing was chosen.
        if self.script_path.as_ref().is_some_and(|p| !p.is_absolute()) {
            self.script_path = None;
        }
        match self.target.take() {
            Some(LegacyTarget::Script { path }) => {
                self.script_path.get_or_insert(path);
            }
            Some(LegacyTarget::App { desktop_id }) => {
                self.app_id.get_or_insert(desktop_id);
                // An app was the only target: that is Launch now.
                if self.script_path.is_none() {
                    self.mode = Mode::Launch;
                }
            }
            None => {}
        }
    }

    /// Atomic save: write a temp file next to the config, then rename over it.
    pub fn save(&self, id: &str) -> io::Result<()> {
        let path = Self::path(id);
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir)?;
        }
        let data = serde_json::to_string_pretty(self).map_err(io::Error::other)?;
        let tmp = path.with_extension("json.tmp");
        fs::write(&tmp, data)?;
        fs::rename(&tmp, &path)
    }
}

fn corrupt(path: &std::path::Path, error: String) -> LoadOutcome {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let backup = path.with_extension(format!("json.bad-{stamp}"));
    let backup = fs::copy(path, &backup).ok().map(|_| backup);
    LoadOutcome::Corrupt { backup, error }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(json: &str) -> PersistentConfig {
        let mut cfg: PersistentConfig = serde_json::from_str(json).unwrap();
        cfg.migrate();
        cfg
    }

    #[test]
    fn reads_v01_config() {
        let cfg = parse(r#"{"emoji":"🧠","script_path":"/a/b.sh","recents":["🧠"]}"#);
        assert_eq!(cfg.script_path, Some(PathBuf::from("/a/b.sh")));
        assert_eq!(cfg.mode, Mode::Toggle);
    }

    #[test]
    fn migrates_single_target_format() {
        let cfg =
            parse(r#"{"emoji":"🧠","target":{"kind":"script","path":"/a/b.sh"},"mode":"toggle"}"#);
        assert_eq!(cfg.script_path, Some(PathBuf::from("/a/b.sh")));
        let cfg = parse(
            r#"{"emoji":"🧮","target":{"kind":"app","desktop_id":"x.desktop"},"mode":"toggle"}"#,
        );
        assert_eq!(cfg.app_id.as_deref(), Some("x.desktop"));
        assert_eq!(cfg.mode, Mode::Launch);
        assert!(!serde_json::to_string(&cfg).unwrap().contains("target"));
    }

    #[test]
    fn task_mode_reads_as_toggle() {
        let cfg: PersistentConfig =
            serde_json::from_str(r#"{"emoji":"🚀","mode":"task"}"#).unwrap();
        assert_eq!(cfg.mode, Mode::Toggle);
    }

    #[test]
    fn drops_relative_placeholder() {
        let cfg = parse(r#"{"emoji":"🚀","script_path":"script.sh"}"#);
        assert_eq!(cfg.script_path, None);
    }
}
