use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

pub const DEFAULT_CONFIG_PATH: &str = "/etc/fastface/config.toml";
pub const DEFAULT_SOCKET_PATH: &str = "/run/fastface/auth.sock";
pub const DEFAULT_MODEL_DIR: &str = "/usr/local/share/fastface/models";
pub const DEFAULT_STORE_DIR: &str = "/var/lib/fastface/models";
pub const DEFAULT_DEVICE_PATH: &str = "/dev/video2";
pub const HOWDY_CONFIG_PATH: &str = "/etc/howdy/config.ini";

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub device_path: String,
    pub model_dir: String,
    pub store_dir: String,
    pub threshold: f32,
    pub det_confidence: f32,
    pub timeout_sec: f64,
    pub cpu_threads: usize,
    pub abort_if_lid_closed: bool,
    pub disabled: bool,
    pub auto_recover_ir: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            device_path: DEFAULT_DEVICE_PATH.to_string(),
            model_dir: DEFAULT_MODEL_DIR.to_string(),
            store_dir: DEFAULT_STORE_DIR.to_string(),
            threshold: 0.42,
            det_confidence: 0.50,
            timeout_sec: 4.0,
            cpu_threads: 4,
            abort_if_lid_closed: true,
            disabled: false,
            auto_recover_ir: true,
        }
    }
}

pub struct CachedConfig {
    path: PathBuf,
    mtime: Option<SystemTime>,
    howdy_mtime: Option<SystemTime>,
    loaded_once: bool,
    pub cfg: Config,
}

impl CachedConfig {
    pub fn load(path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        let mut s = Self {
            path,
            mtime: None,
            howdy_mtime: None,
            loaded_once: false,
            cfg: Config::default(),
        };
        s.reload();
        s
    }

    pub fn reload(&mut self) {
        let mtime = fs::metadata(&self.path).and_then(|m| m.modified()).ok();
        let howdy_mtime = fs::metadata(HOWDY_CONFIG_PATH)
            .and_then(|m| m.modified())
            .ok();
        if self.loaded_once && mtime == self.mtime && howdy_mtime == self.howdy_mtime {
            return;
        }
        self.mtime = mtime;
        self.howdy_mtime = howdy_mtime;
        self.loaded_once = true;

        let mut cfg = if let Ok(text) = fs::read_to_string(&self.path) {
            toml::from_str::<Config>(&text).unwrap_or_else(|e| {
                eprintln!(
                    "[fastface] WARN: failed to parse {}: {e}",
                    self.path.display()
                );
                Config::default()
            })
        } else {
            Config::default()
        };

        // Optional environment overrides (for sandbox testing & systemd)
        if let Ok(v) = std::env::var("FASTFACE_DEVICE") {
            if !v.is_empty() {
                cfg.device_path = v;
            }
        }
        if let Ok(v) = std::env::var("FASTFACE_MODEL_DIR") {
            if !v.is_empty() {
                cfg.model_dir = v;
            }
        }
        if let Ok(v) = std::env::var("FASTFACE_STORE_DIR") {
            if !v.is_empty() {
                cfg.store_dir = v;
            }
        }
        if let Ok(v) = std::env::var("FASTFACE_THRESHOLD") {
            if let Ok(t) = v.parse::<f32>() {
                cfg.threshold = t;
            }
        }
        if let Ok(v) = std::env::var("FASTFACE_TIMEOUT") {
            if let Ok(t) = v.parse::<f64>() {
                cfg.timeout_sec = t;
            }
        }
        if let Ok(v) = std::env::var("FASTFACE_CPU_THREADS") {
            if let Ok(t) = v.parse::<usize>() {
                cfg.cpu_threads = t.max(1);
            }
        }

        // Optional interoperability: if /etc/howdy/config.ini disables face auth, honor it too
        if !cfg.disabled && Path::new(HOWDY_CONFIG_PATH).exists() {
            if let Ok(howdy_txt) = fs::read_to_string(HOWDY_CONFIG_PATH) {
                for line in howdy_txt.lines() {
                    let t = line.trim();
                    if let Some(rest) = t.strip_prefix("disabled") {
                        if let Some(val) = rest.trim().strip_prefix('=') {
                            if val.trim().eq_ignore_ascii_case("true") {
                                cfg.disabled = true;
                            }
                        }
                    }
                }
            }
        }

        self.cfg = cfg;
    }
}

pub fn is_lid_closed() -> bool {
    let lid_dir = Path::new("/proc/acpi/button/lid");
    let Ok(entries) = fs::read_dir(lid_dir) else {
        return false;
    };
    for entry in entries.flatten() {
        let state = entry.path().join("state");
        if let Ok(txt) = fs::read_to_string(state) {
            if txt.to_ascii_lowercase().contains("closed") {
                return true;
            }
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_partial_toml_with_defaults() {
        let parsed: Config = toml::from_str(
            r#"
            device_path = "/dev/video4"
            threshold = 0.45
            "#,
        )
        .expect("valid toml");
        assert_eq!(parsed.device_path, "/dev/video4");
        assert!((parsed.threshold - 0.45).abs() < 1e-6);
        assert_eq!(parsed.cpu_threads, 4);
        assert!(parsed.abort_if_lid_closed);
        assert!(parsed.auto_recover_ir);
    }
}
