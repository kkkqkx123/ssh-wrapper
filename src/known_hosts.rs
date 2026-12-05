use crate::error::{AppError, AppResult};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

pub const KNOWN_HOSTS_FILE: &str = "known_hosts.json";
const KNOWN_HOSTS_VERSION: u8 = 1;

#[derive(Debug, Clone)]
pub struct HostKeyContext {
    pub label: String,
    pub address: String,
    pub store_path: PathBuf,
    pub skip: bool,
}

impl HostKeyContext {
    pub fn for_connection(
        config_path: &Path,
        connection: &crate::config::Connection,
        skip: bool,
    ) -> AppResult<Self> {
        let address = format!("{}:{}", connection.host, connection.port);
        Ok(Self {
            label: connection.name.clone(),
            address,
            store_path: known_hosts_path(config_path)?,
            skip,
        })
    }

    pub fn clone_for(&self, connection: &crate::config::Connection) -> Self {
        Self {
            label: connection.name.clone(),
            address: format!("{}:{}", connection.host, connection.port),
            store_path: self.store_path.clone(),
            skip: self.skip,
        }
    }
}

pub fn known_hosts_path(config_path: &Path) -> AppResult<PathBuf> {
    let absolute = crate::utils::path_absolute(config_path)?;
    let parent = absolute
        .parent()
        .ok_or_else(|| AppError::new("Failed to determine config directory"))?;
    Ok(parent.join(KNOWN_HOSTS_FILE))
}

#[derive(Debug, Serialize, Deserialize, Default, PartialEq, Eq)]
pub struct KnownHostsFile {
    version: u8,
    entries: HashMap<String, KnownHostEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct KnownHostEntry {
    pub fingerprint: String,
    #[serde(default)]
    pub added_at_ms: u64,
}

pub fn load_store(path: &Path) -> AppResult<KnownHostsFile> {
    if !path.exists() {
        return Ok(KnownHostsFile {
            version: KNOWN_HOSTS_VERSION,
            entries: HashMap::new(),
        });
    }
    let raw = std::fs::read_to_string(path)?;
    let file: KnownHostsFile = serde_json::from_str(&raw).map_err(|error| {
        AppError::new(format!(
            "Failed to parse known hosts file {}: {}",
            path.display(),
            error
        ))
    })?;
    if file.version != KNOWN_HOSTS_VERSION {
        return Err(AppError::new("Unsupported known hosts file version"));
    }
    Ok(file)
}

fn save_store(path: &Path, file: &KnownHostsFile) -> AppResult<()> {
    let raw = serde_json::to_vec_pretty(file)?;
    crate::utils::write_private_file(path, &raw)
}

pub fn fingerprint_of(public_key: &russh::keys::ssh_key::PublicKey) -> String {
    public_key
        .fingerprint(russh::keys::ssh_key::HashAlg::Sha256)
        .to_string()
}

pub fn verify_host_key(context: &HostKeyContext, fingerprint: &str) -> AppResult<()> {
    if context.skip {
        return Ok(());
    }
    let lock_path = context.store_path.with_extension("lock");
    let _lock = crate::utils::FileLockGuard::acquire_blocking(&lock_path)?;
    let mut store = load_store(&context.store_path)?;
    match store.entries.get(&context.address) {
        Some(entry) if entry.fingerprint == fingerprint => Ok(()),
        Some(entry) => Err(AppError::new(format!(
            "Host key mismatch for connection '{}' ({}): expected {}, got {}. This may indicate a man-in-the-middle attack or that the server was reinstalled. If you trust the new key, remove the entry for {} from {} and retry.",
            context.label, context.address, entry.fingerprint, fingerprint, context.address, context.store_path.display()
        ))),
        None => {
            eprintln!(
                "Trusting new host key for {}: {}",
                context.address, fingerprint
            );
            store.entries.insert(
                context.address.clone(),
                KnownHostEntry {
                    fingerprint: fingerprint.to_string(),
                    added_at_ms: SystemTime::now()
                        .duration_since(SystemTime::UNIX_EPOCH)
                        .map(|duration| duration.as_millis() as u64)
                        .unwrap_or(0),
                },
            );
            save_store(&context.store_path, &store)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn context(dir: &Path) -> HostKeyContext {
        HostKeyContext {
            label: "server".to_string(),
            address: "127.0.0.1:22".to_string(),
            store_path: dir.join(KNOWN_HOSTS_FILE),
            skip: false,
        }
    }

    #[test]
    fn tofu_records_and_trusts_new_host_key() {
        let dir = tempdir().unwrap();
        let context = context(dir.path());
        verify_host_key(&context, "SHA256:abc123").unwrap();
        let store = load_store(&context.store_path).unwrap();
        assert_eq!(
            store.entries.get("127.0.0.1:22").unwrap().fingerprint,
            "SHA256:abc123"
        );
        verify_host_key(&context, "SHA256:abc123").unwrap();
    }

    #[test]
    fn mismatched_host_key_is_rejected() {
        let dir = tempdir().unwrap();
        let context = context(dir.path());
        verify_host_key(&context, "SHA256:abc123").unwrap();
        let error = verify_host_key(&context, "SHA256:xyz789").unwrap_err();
        assert!(error.to_string().contains("Host key mismatch"));
        assert!(error.to_string().contains("SHA256:abc123"));
        assert!(error.to_string().contains("SHA256:xyz789"));
    }

    #[test]
    fn skip_flag_bypasses_verification() {
        let dir = tempdir().unwrap();
        let context = context(dir.path());
        verify_host_key(&context, "SHA256:abc123").unwrap();
        let mut skipped = context.clone();
        skipped.skip = true;
        assert!(verify_host_key(&skipped, "SHA256:totally-different").is_ok());
    }

    #[test]
    fn store_round_trips_entries() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("known_hosts.json");
        let mut file = KnownHostsFile {
            version: KNOWN_HOSTS_VERSION,
            entries: HashMap::new(),
        };
        file.entries.insert(
            "h1:22".to_string(),
            KnownHostEntry {
                fingerprint: "SHA256:f1".to_string(),
                added_at_ms: 42,
            },
        );
        save_store(&path, &file).unwrap();
        let loaded = load_store(&path).unwrap();
        assert_eq!(loaded, file);
    }
}
