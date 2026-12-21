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
            Mode::Toggle => "Toggle: on while running, click to stop",
            Mode::Launch => "Launch: start and forget",
        }
    }
}

/// What a run executes.
#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum Target {
    Script { path: PathBuf },
    App { desktop_id: String },
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct PersistentConfig {
    pub emoji: String,
    #[serde(default)]
    pub target: Option<Target>,
    #[serde(default)]
    pub mode: Mode,
    #[serde(default)]
    pub recents: Vec<String>,
    /// Legacy field (v0.1). Migrated into `target` on load, never written back.
    #[serde(default, skip_serializing)]
    script_path: Option<PathBuf>,
}

impl Default for PersistentConfig {
    fn default() -> Self {
        Self {
            emoji: "🚀".to_string(),
            target: None,
            mode: Mode::default(),
            recents: Vec::new(),
            script_path: None,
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
        if let Some(path) = self.script_path.take() {
            // v0.1 wrote the relative placeholder "script.sh" when nothing was chosen.
            if self.target.is_none() && path.is_absolute() {
                self.target = Some(Target::Script { path });
            }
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

    #[test]
    fn migrates_legacy_script_path() {
        let cfg: PersistentConfig =
            serde_json::from_str(r#"{"emoji":"🧠","script_path":"/a/b.sh","recents":["🧠"]}"#)
                .unwrap();
        let mut cfg = cfg;
        cfg.migrate();
        assert_eq!(
            cfg.target,
            Some(Target::Script {
                path: PathBuf::from("/a/b.sh")
            })
        );
        assert_eq!(cfg.mode, Mode::Toggle);
        let out = serde_json::to_string(&cfg).unwrap();
        assert!(!out.contains("script_path"));
    }

    #[test]
    fn task_mode_reads_as_toggle() {
        let cfg: PersistentConfig =
            serde_json::from_str(r#"{"emoji":"🚀","mode":"task"}"#).unwrap();
        assert_eq!(cfg.mode, Mode::Toggle);
    }

    #[test]
    fn drops_relative_placeholder() {
        let mut cfg: PersistentConfig =
            serde_json::from_str(r#"{"emoji":"🚀","script_path":"script.sh"}"#).unwrap();
        cfg.migrate();
        assert_eq!(cfg.target, None);
    }

    #[test]
    fn roundtrip_app_target() {
        let cfg = PersistentConfig {
            target: Some(Target::App {
                desktop_id: "firefox.desktop".into(),
            }),
            mode: Mode::Launch,
            ..Default::default()
        };
        let back: PersistentConfig =
            serde_json::from_str(&serde_json::to_string(&cfg).unwrap()).unwrap();
        assert_eq!(back.target, cfg.target);
        assert_eq!(back.mode, Mode::Launch);
    }
}
