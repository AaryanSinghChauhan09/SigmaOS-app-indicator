#![forbid(unsafe_code)]
// SPDX-License-Identifier: GPL-3.0-or-later
//! SigmaOS-app-indicator: system-tray / app-indicator lifecycle manager.
//!
//! Manages indicator definitions (name, icon, backing command)
//! persisted under XDG config, starts/stops the backing processes
//! for real (pidfiles under XDG state, liveness via /proc), and
//! resolves icon names through the freedesktop icon theme hierarchy.

use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

#[derive(Debug)]
pub enum IndicatorError {
    EmptyName,
    Duplicate(String),
    Unknown(String),
    NotRunning(String),
    AlreadyRunning(String),
    Spawn(std::io::Error),
    Io(std::io::Error),
    CorruptConfig(String),
}

impl fmt::Display for IndicatorError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyName => write!(f, "indicator name must not be empty"),
            Self::Duplicate(id) => write!(f, "duplicate indicator {id}"),
            Self::Unknown(id) => write!(f, "unknown indicator {id}"),
            Self::NotRunning(id) => write!(f, "indicator {id} is not running"),
            Self::AlreadyRunning(id) => write!(f, "indicator {id} already running"),
            Self::Spawn(e) => write!(f, "spawn failed: {e}"),
            Self::Io(e) => write!(f, "io error: {e}"),
            Self::CorruptConfig(m) => write!(f, "corrupt config: {m}"),
        }
    }
}

impl std::error::Error for IndicatorError {}

/// A tray/app indicator backed by a user command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Indicator {
    /// Unique id used on the command line and in pidfiles.
    pub id: String,
    /// Display name.
    pub name: String,
    /// Icon name (theme) or absolute path.
    pub icon: String,
    /// Command line run to provide the indicator (via `sh -c`).
    pub command: String,
}

/// Runtime state of one indicator.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IndicatorState {
    Stopped,
    Running { pid: u32 },
}

/// Manages indicator definitions, processes, and pidfiles.
pub struct IndicatorManager {
    config_path: PathBuf,
    state_dir: PathBuf,
    indicators: BTreeMap<String, Indicator>,
}

impl IndicatorManager {
    /// Default paths: `$XDG_CONFIG_HOME/sigmaos/app-indicators.conf`
    /// and `$XDG_STATE_HOME/sigmaos/indicators/`.
    pub fn new() -> Self {
        let cfg_home = std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
            .unwrap_or_else(|| PathBuf::from("."));
        let state_home = std::env::var_os("XDG_STATE_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/state")))
            .unwrap_or_else(|| PathBuf::from("."));
        Self {
            config_path: cfg_home.join("sigmaos/app-indicators.conf"),
            state_dir: state_home.join("sigmaos/indicators"),
            indicators: BTreeMap::new(),
        }
    }

    /// Manager rooted at explicit paths (tests).
    pub fn at_paths(config: impl Into<PathBuf>, state: impl Into<PathBuf>) -> Self {
        Self {
            config_path: config.into(),
            state_dir: state.into(),
            indicators: BTreeMap::new(),
        }
    }

    pub fn config_path(&self) -> &Path {
        &self.config_path
    }

    pub fn state_dir(&self) -> &Path {
        &self.state_dir
    }

    /// Register an indicator definition.
    pub fn add(&mut self, ind: Indicator) -> Result<(), IndicatorError> {
        if ind.id.trim().is_empty() || ind.name.trim().is_empty() {
            return Err(IndicatorError::EmptyName);
        }
        if ind.command.trim().is_empty() {
            return Err(IndicatorError::CorruptConfig(format!(
                "indicator {} has empty command",
                ind.id
            )));
        }
        if self.indicators.contains_key(&ind.id) {
            return Err(IndicatorError::Duplicate(ind.id.clone()));
        }
        self.indicators.insert(ind.id.clone(), ind);
        Ok(())
    }

    pub fn remove(&mut self, id: &str) -> Result<(), IndicatorError> {
        if self.indicators.remove(id).is_none() {
            return Err(IndicatorError::Unknown(id.to_string()));
        }
        Ok(())
    }

    pub fn get(&self, id: &str) -> Option<&Indicator> {
        self.indicators.get(id)
    }

    pub fn iter(&self) -> impl Iterator<Item = &Indicator> {
        self.indicators.values()
    }

    // ---- process lifecycle ----

    fn pidfile(&self, id: &str) -> PathBuf {
        self.state_dir.join(format!("{id}.pid"))
    }

    /// Read the pidfile for an indicator.
    pub fn pid(&self, id: &str) -> Option<u32> {
        std::fs::read_to_string(self.pidfile(id))
            .ok()?
            .trim()
            .parse::<u32>()
            .ok()
    }

    /// Whether the recorded pid is alive (checked via /proc).
    pub fn is_running(&self, id: &str) -> bool {
        // Consult pidfile + /proc (children are detached; we track
        // them by pidfile only).
        match self.pid(id) {
            Some(pid) => Path::new(&format!("/proc/{pid}")).exists(),
            None => false,
        }
    }

    pub fn state(&self, id: &str) -> IndicatorState {
        match self.pid(id) {
            Some(pid) if self.is_running(id) => IndicatorState::Running { pid },
            _ => IndicatorState::Stopped,
        }
    }

    /// Start the indicator's backing command. The process is spawned
    /// detached (own session) so it survives this manager; its pid is
    /// recorded for `status`/`stop`.
    pub fn start(&mut self, id: &str) -> Result<u32, IndicatorError> {
        let ind = self
            .indicators
            .get(id)
            .ok_or_else(|| IndicatorError::Unknown(id.to_string()))?
            .clone();
        if self.is_running(id) {
            return Err(IndicatorError::AlreadyRunning(id.to_string()));
        }
        std::fs::create_dir_all(&self.state_dir).map_err(IndicatorError::Io)?;

        // Spawn via `setsid sh -c` so the indicator gets its own
        // session and survives this manager (falls back to plain sh
        // if setsid is unavailable).
        let setsid = Command::new("setsid")
            .arg("--version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        let mut cmd = if setsid {
            let mut c = Command::new("setsid");
            c.arg("sh").arg("-c").arg(&ind.command);
            c
        } else {
            let mut c = Command::new("sh");
            c.arg("-c").arg(&ind.command);
            c
        };
        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let child = cmd.spawn().map_err(|_| {
            IndicatorError::Spawn(std::io::Error::other(format!(
                "cannot run command for {id}: {}",
                ind.command
            )))
        })?;
        let pid = child.id();
        // Drop the Child handle — the detached process keeps running.
        drop(child);
        std::fs::write(self.pidfile(id), pid.to_string()).map_err(IndicatorError::Io)?;
        Ok(pid)
    }

    /// Stop an indicator: SIGTERM to the recorded pid.
    pub fn stop(&mut self, id: &str) -> Result<(), IndicatorError> {
        if !self.indicators.contains_key(id) {
            return Err(IndicatorError::Unknown(id.to_string()));
        }
        let Some(pid) = self.pid(id) else {
            return Err(IndicatorError::NotRunning(id.to_string()));
        };
        if !Path::new(&format!("/proc/{pid}")).exists() {
            let _ = std::fs::remove_file(self.pidfile(id));
            return Err(IndicatorError::NotRunning(id.to_string()));
        }
        let status = Command::new("kill")
            .args(["-TERM", &pid.to_string()])
            .status()
            .map_err(IndicatorError::Io)?;
        if !status.success() {
            return Err(IndicatorError::Io(std::io::Error::other(format!(
                "kill {pid} failed"
            ))));
        }
        let _ = std::fs::remove_file(self.pidfile(id));
        Ok(())
    }

    /// Resolve an icon name to a real file path via the freedesktop
    /// icon theme hierarchy (hicolor + theme dirs under
    /// /usr/share/icons and ~/.local/share/icons).
    pub fn resolve_icon(&self, icon: &str) -> Option<PathBuf> {
        let p = Path::new(icon);
        if p.is_absolute() && p.exists() {
            return Some(p.to_path_buf());
        }
        let exts = ["png", "svg", "xpm"];
        let mut roots = vec![PathBuf::from("/usr/share/icons")];
        if let Some(home) = std::env::var_os("HOME") {
            roots.push(PathBuf::from(home).join(".local/share/icons"));
        }
        for root in roots {
            for theme_dir in find_theme_dirs(&root) {
                for size in ["48x48", "32x32", "24x24", "16x16", "scalable"] {
                    for ext in exts {
                        let cand = theme_dir
                            .join(size)
                            .join("apps")
                            .join(format!("{icon}.{ext}"));
                        if cand.exists() {
                            return Some(cand);
                        }
                    }
                }
            }
        }
        // Fallback: direct file under the icon root.
        for ext in exts {
            let cand = PathBuf::from("/usr/share/icons/hicolor/scalable/apps")
                .join(format!("{icon}.{ext}"));
            if cand.exists() {
                return Some(cand);
            }
        }
        None
    }

    // ---- persistence ----

    /// Save indicator definitions to the config file.
    pub fn save(&self) -> Result<(), IndicatorError> {
        if let Some(parent) = self.config_path.parent() {
            std::fs::create_dir_all(parent).map_err(IndicatorError::Io)?;
        }
        let mut out = String::from("# SigmaOS app indicators\n");
        for ind in self.indicators.values() {
            // Escape tabs/newlines in fields.
            let esc = |s: &str| s.replace(['\t', '\n', '\r'], " ");
            out.push_str(&format!(
                "I\t{}\t{}\t{}\t{}\n",
                esc(&ind.id),
                esc(&ind.name),
                esc(&ind.icon),
                esc(&ind.command)
            ));
        }
        std::fs::write(&self.config_path, out).map_err(IndicatorError::Io)
    }

    /// Load definitions previously written by `save`.
    pub fn load(&mut self) -> Result<(), IndicatorError> {
        let text = match std::fs::read_to_string(&self.config_path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(IndicatorError::Io(e)),
        };
        for (lineno, line) in text.lines().enumerate() {
            let bad = || IndicatorError::CorruptConfig(format!("line {}", lineno + 1));
            let f: Vec<&str> = line.split('\t').collect();
            if line.starts_with('#') || line.trim().is_empty() {
                continue;
            }
            match f.as_slice() {
                ["I", id, name, icon, command] => {
                    self.add(Indicator {
                        id: (*id).into(),
                        name: (*name).into(),
                        icon: (*icon).into(),
                        command: (*command).into(),
                    })
                    .map_err(|_| bad())?;
                }
                _ => return Err(bad()),
            }
        }
        Ok(())
    }
}

impl Default for IndicatorManager {
    fn default() -> Self {
        Self::new()
    }
}

/// Collect theme directories under an icon root (hicolor, Adwaita, ...).
fn find_theme_dirs(root: &Path) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Ok(entries) = std::fs::read_dir(root) {
        for e in entries.flatten() {
            if e.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                dirs.push(e.path());
            }
        }
    }
    dirs
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmpdir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("sigmaos-appind-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn sample(id: &str) -> Indicator {
        Indicator {
            id: id.into(),
            name: format!("Indicator {id}"),
            icon: "dialog-information".into(),
            command: "sleep 30".into(),
        }
    }

    #[test]
    fn test_add_list_remove() {
        let dir = tmpdir("crud");
        let mut m = IndicatorManager::at_paths(dir.join("i.conf"), dir.join("state"));
        m.add(sample("a")).unwrap();
        assert!(m.get("a").is_some());
        assert!(m.add(sample("a")).is_err()); // duplicate
        assert!(m.remove("a").is_ok());
        assert!(m.remove("a").is_err()); // unknown
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_save_load_roundtrip() {
        let dir = tmpdir("persist");
        let cfg = dir.join("i.conf");
        {
            let mut m = IndicatorManager::at_paths(&cfg, dir.join("state"));
            m.add(sample("vol")).unwrap();
            m.add(Indicator {
                id: "net".into(),
                name: "Network".into(),
                icon: "/abs/icon.png".into(),
                command: "nm-applet".into(),
            })
            .unwrap();
            m.save().unwrap();
        }
        let mut m2 = IndicatorManager::at_paths(&cfg, dir.join("state"));
        m2.load().unwrap();
        assert_eq!(m2.iter().count(), 2);
        assert_eq!(m2.get("vol").unwrap().command, "sleep 30");
        assert_eq!(m2.get("net").unwrap().icon, "/abs/icon.png");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_start_stop_real_process() {
        let dir = tmpdir("proc");
        let mut m = IndicatorManager::at_paths(dir.join("i.conf"), dir.join("state"));
        let mut ind = sample("sleeper");
        ind.command = "sleep 5".into();
        m.add(ind).unwrap();
        assert_eq!(m.state("sleeper"), IndicatorState::Stopped);
        let pid = m.start("sleeper").unwrap();
        assert!(pid > 0);
        assert!(m.is_running("sleeper"));
        assert!(matches!(m.state("sleeper"), IndicatorState::Running { .. }));
        assert!(m.start("sleeper").is_err()); // already running
        m.stop("sleeper").unwrap();
        // Give the kernel a moment to reap.
        std::thread::sleep(std::time::Duration::from_millis(100));
        assert!(!m.is_running("sleeper"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_resolve_icon_absolute() {
        let dir = tmpdir("icon");
        let icon = dir.join("myicon.png");
        std::fs::write(&icon, b"png").unwrap();
        let m = IndicatorManager::at_paths(dir.join("i.conf"), dir.join("s"));
        let resolved = m.resolve_icon(icon.to_str().unwrap());
        assert_eq!(resolved, Some(icon));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
