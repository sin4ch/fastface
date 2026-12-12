//! Root-only, TPM2-encrypted face template store backed by `systemd-creds`.
//!
//! Files live in `/var/lib/fastface/models/<user>.cred` (mode 0600, root:root),
//! encrypted with the motherboard TPM2 chip + host key (`systemd-creds encrypt`).
//! Decrypted embeddings exist only in daemon RAM, never in plaintext on disk.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FaceEntry {
    pub id: u32,
    pub label: String,
    pub created_at: u64,
    pub embedding: Vec<f32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UserStoreFile {
    pub version: u32,
    pub user: String,
    pub entries: Vec<FaceEntry>,
}

pub struct TemplateStore {
    dir: PathBuf,
    use_tpm: bool,
    cache: HashMap<String, (Option<SystemTime>, Vec<FaceEntry>)>,
}

fn valid_username(u: &str) -> bool {
    !u.is_empty()
        && u.len() <= 64
        && u.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-' || b == b'.')
        && !u.contains("..")
}

fn pick_systemd_creds_key_mode() -> &'static str {
    let has_tpm = Path::new("/dev/tpmrm0").exists();
    let has_host = Path::new("/var/lib/systemd/credential.secret").exists();
    match (has_host, has_tpm) {
        (true, true) => "host+tpm2",
        (false, true) => "tpm2",
        (true, false) => "host",
        (false, false) => "auto",
    }
}

impl TemplateStore {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        let sandbox_plain = std::env::var("FASTFACE_SANDBOX_PLAIN")
            .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
            .unwrap_or(false);
        let is_root = unsafe { libc::geteuid() == 0 };
        Self {
            dir: dir.into(),
            use_tpm: is_root && !sandbox_plain,
            cache: HashMap::new(),
        }
    }

    pub fn is_tpm_enabled(&self) -> bool {
        self.use_tpm
    }

    pub fn set_dir(&mut self, dir: impl Into<PathBuf>) {
        let new_dir = dir.into();
        if new_dir != self.dir {
            self.dir = new_dir;
            self.cache.clear();
        }
    }

    fn user_path(&self, user: &str) -> Option<PathBuf> {
        if !valid_username(user) {
            return None;
        }
        let ext = if self.use_tpm { "cred" } else { "json" };
        Some(self.dir.join(format!("{user}.{ext}")))
    }

    pub fn preload_all(&mut self) {
        let Ok(rd) = fs::read_dir(&self.dir) else {
            return;
        };
        let ext = if self.use_tpm { "cred" } else { "json" };
        for entry in rd.flatten() {
            let p = entry.path();
            if p.extension().and_then(|s| s.to_str()) == Some(ext) {
                if let Some(stem) = p.file_stem().and_then(|s| s.to_str()) {
                    let _ = self.get(stem);
                }
            }
        }
    }

    pub fn loaded_user_summary(&self) -> Vec<(String, usize)> {
        let mut out: Vec<(String, usize)> = self
            .cache
            .iter()
            .map(|(u, (_, entries))| (u.clone(), entries.len()))
            .collect();
        out.sort_by(|a, b| a.0.cmp(&b.0));
        out
    }

    pub fn get(&mut self, user: &str) -> Option<&[FaceEntry]> {
        let path = self.user_path(user)?;
        let mtime = fs::metadata(&path).and_then(|m| m.modified()).ok();
        if mtime.is_none() {
            self.cache.remove(user);
            return None;
        }

        let needs_reload = match self.cache.get(user) {
            Some((cached_m, _)) => *cached_m != mtime,
            None => true,
        };

        if needs_reload {
            match self.read_file(user, &path) {
                Ok(parsed) => {
                    eprintln!(
                        "[fastface] Loaded {} {} face model(s) for '{}'",
                        parsed.entries.len(),
                        if self.use_tpm {
                            "TPM2-sealed"
                        } else {
                            "sandbox"
                        },
                        user
                    );
                    self.cache.insert(user.to_string(), (mtime, parsed.entries));
                }
                Err(e) => {
                    eprintln!("[fastface] WARN: failed to read models for '{user}': {e}");
                    self.cache.remove(user);
                    return None;
                }
            }
        }

        self.cache
            .get(user)
            .filter(|(_, e)| !e.is_empty())
            .map(|(_, e)| e.as_slice())
    }

    pub fn add_embedding(
        &mut self,
        user: &str,
        label: &str,
        embedding: Vec<f32>,
    ) -> Result<FaceEntry, String> {
        let path = self
            .user_path(user)
            .ok_or_else(|| "invalid username".to_string())?;
        fs::create_dir_all(&self.dir).map_err(|e| format!("create store dir: {e}"))?;
        let _ = fs::set_permissions(&self.dir, fs::Permissions::from_mode(0o700));

        let mut entries = self.get(user).map(|s| s.to_vec()).unwrap_or_default();
        let next_id = entries
            .iter()
            .map(|e| e.id)
            .max()
            .map(|m| m + 1)
            .unwrap_or(0);
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let clean_label: String = label
            .trim()
            .chars()
            .filter(|c| *c != '\t' && *c != '\n' && *c != '\r')
            .take(32)
            .collect();
        let final_label = if clean_label.is_empty() {
            format!("model-{next_id}")
        } else {
            clean_label
        };

        let new_entry = FaceEntry {
            id: next_id,
            label: final_label,
            created_at: now,
            embedding,
        };
        entries.push(new_entry.clone());

        let file_obj = UserStoreFile {
            version: 2,
            user: user.to_string(),
            entries: entries.clone(),
        };
        self.write_file(user, &path, &file_obj)?;

        let mtime = fs::metadata(&path).and_then(|m| m.modified()).ok();
        self.cache.insert(user.to_string(), (mtime, entries));
        Ok(new_entry)
    }

    pub fn remove_entry(&mut self, user: &str, id: u32) -> Result<bool, String> {
        let path = self
            .user_path(user)
            .ok_or_else(|| "invalid username".to_string())?;
        let mut entries = self.get(user).map(|s| s.to_vec()).unwrap_or_default();
        let before = entries.len();
        entries.retain(|e| e.id != id);
        if entries.len() == before {
            return Ok(false);
        }

        if entries.is_empty() {
            let _ = fs::remove_file(&path);
            self.cache.remove(user);
        } else {
            let file_obj = UserStoreFile {
                version: 2,
                user: user.to_string(),
                entries: entries.clone(),
            };
            self.write_file(user, &path, &file_obj)?;
            let mtime = fs::metadata(&path).and_then(|m| m.modified()).ok();
            self.cache.insert(user.to_string(), (mtime, entries));
        }
        Ok(true)
    }

    fn read_file(&self, user: &str, path: &Path) -> Result<UserStoreFile, String> {
        let plaintext = if self.use_tpm {
            let cred_name = format!("fastface-{user}");
            let out = Command::new("/usr/bin/systemd-creds")
                .args(["decrypt", "--name", &cred_name])
                .arg(path)
                .arg("-")
                .stdin(Stdio::null())
                .output()
                .map_err(|e| format!("spawn systemd-creds decrypt: {e}"))?;
            if !out.status.success() {
                return Err(format!(
                    "systemd-creds decrypt failed: {}",
                    String::from_utf8_lossy(&out.stderr).trim()
                ));
            }
            out.stdout
        } else {
            fs::read(path).map_err(|e| format!("read {}: {e}", path.display()))?
        };
        serde_json::from_slice(&plaintext).map_err(|e| format!("parse json: {e}"))
    }

    fn write_file(&self, user: &str, path: &Path, obj: &UserStoreFile) -> Result<(), String> {
        let json_bytes = serde_json::to_vec(obj).map_err(|e| format!("serialize: {e}"))?;
        let tmp_path = path.with_extension("tmp");

        if self.use_tpm {
            let cred_name = format!("fastface-{user}");
            let key_mode = pick_systemd_creds_key_mode();
            let mut child = Command::new("/usr/bin/systemd-creds")
                .args(["encrypt", "--with-key", key_mode, "--name", &cred_name, "-"])
                .arg(&tmp_path)
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .spawn()
                .map_err(|e| format!("spawn systemd-creds encrypt: {e}"))?;

            if let Some(mut stdin) = child.stdin.take() {
                stdin
                    .write_all(&json_bytes)
                    .map_err(|e| format!("write plaintext to systemd-creds: {e}"))?;
            }
            let out = child
                .wait_with_output()
                .map_err(|e| format!("wait systemd-creds encrypt: {e}"))?;
            if !out.status.success() {
                let _ = fs::remove_file(&tmp_path);
                return Err(format!(
                    "systemd-creds encrypt failed (hint: run `sudo systemd-creds setup` if host key is missing): {}",
                    String::from_utf8_lossy(&out.stderr).trim()
                ));
            }
            let _ = fs::set_permissions(&tmp_path, fs::Permissions::from_mode(0o600));
        } else {
            let mut f = OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(0o600)
                .open(&tmp_path)
                .map_err(|e| format!("create tmp {}: {e}", tmp_path.display()))?;
            f.write_all(&json_bytes)
                .map_err(|e| format!("write tmp: {e}"))?;
            f.sync_all().map_err(|e| format!("sync tmp: {e}"))?;
        }

        fs::rename(&tmp_path, path).map_err(|e| format!("rename to {}: {e}", path.display()))?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_usernames_safely() {
        assert!(valid_username("alice"));
        assert!(valid_username("bob_01-test.user"));
        assert!(!valid_username(""));
        assert!(!valid_username("../root"));
        assert!(!valid_username("a/b"));
        assert!(!valid_username("alice\troot"));
    }

    #[test]
    fn sandbox_store_add_reload_remove() {
        let dir = std::env::temp_dir().join(format!("fastface-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);

        let mut store = TemplateStore {
            dir: dir.clone(),
            use_tpm: false,
            cache: HashMap::new(),
        };
        let e0 = store
            .add_embedding("alice", "front", vec![0.5, 0.5, 0.5, 0.5])
            .expect("add 0");
        assert_eq!(e0.id, 0);
        let e1 = store
            .add_embedding("alice", "glasses", vec![1.0, 0.0, 0.0, 0.0])
            .expect("add 1");
        assert_eq!(e1.id, 1);

        let mut store2 = TemplateStore {
            dir: dir.clone(),
            use_tpm: false,
            cache: HashMap::new(),
        };
        store2.preload_all();
        let entries = store2.get("alice").expect("loaded");
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[1].label, "glasses");

        assert!(store2.remove_entry("alice", 0).expect("remove 0"));
        assert_eq!(store2.get("alice").unwrap().len(), 1);
        assert!(store2.remove_entry("alice", 1).expect("remove 1"));
        assert!(store2.get("alice").is_none());

        let _ = fs::remove_dir_all(&dir);
    }
}
