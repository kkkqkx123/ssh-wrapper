use crate::error::{AppError, AppResult};
use sha2::{Digest, Sha256};
use std::env;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

pub fn home_dir() -> Option<PathBuf> {
    env::var_os("HOME")
        .map(PathBuf::from)
        .or_else(|| env::var_os("USERPROFILE").map(PathBuf::from))
}

pub fn path_absolute(path: &Path) -> AppResult<PathBuf> {
    path_absolute_from(path, &env::current_dir()?)
}

pub fn path_absolute_from(path: &Path, base_cwd: &Path) -> AppResult<PathBuf> {
    if path.is_absolute() {
        Ok(path.to_path_buf())
    } else {
        Ok(base_cwd.join(path))
    }
}

pub fn canonical_or_absolute(path: PathBuf) -> PathBuf {
    path.canonicalize().unwrap_or(path)
}

pub fn project_root() -> AppResult<PathBuf> {
    let exe = env::current_exe()?;
    let mut current = exe.parent();
    while let Some(dir) = current {
        if dir.join("package.json").exists() && dir.join("example.config.json").exists() {
            return Ok(dir.to_path_buf());
        }
        current = dir.parent();
    }
    Ok(env::current_dir()?)
}

pub fn shell_single_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

pub fn shell_remote_path(value: &str) -> String {
    if let Some(rest) = value.strip_prefix("~/") {
        format!("\"$HOME\"/{}", shell_single_quote(rest))
    } else if value == "~" {
        "\"$HOME\"".to_string()
    } else {
        shell_single_quote(value)
    }
}

pub fn sftp_path(value: &str) -> String {
    value
        .strip_prefix("~/")
        .map(ToString::to_string)
        .unwrap_or_else(|| value.to_string())
}

pub fn is_safe_relative_path(value: &str) -> bool {
    if value.is_empty() || value.starts_with('/') || value.starts_with('~') {
        return false;
    }
    if value.contains('\0') || value.contains('\n') || value.contains('\r') {
        return false;
    }
    !value
        .split('/')
        .any(|segment| segment == ".." || segment.is_empty())
}

pub fn ensure_remote_relative(remote_root: &str, relative: &str) -> AppResult<String> {
    if !is_safe_relative_path(relative) {
        return Err(AppError::new(format!(
            "Unsafe relative path (absolute, empty or contains '..'): {}",
            relative
        )));
    }
    let root = remote_root.trim_end_matches('/');
    let target = format!("{}/{}", root, relative);
    let normalized = normalize_remote_path(&target)?;
    let normalized_root = normalize_remote_path(root)?;
    if normalized != normalized_root && !normalized.starts_with(&format!("{}/", normalized_root)) {
        return Err(AppError::new(format!(
            "Remote path escapes the configured root: {} not under {}",
            target, remote_root
        )));
    }
    Ok(target)
}

fn normalize_remote_path(value: &str) -> AppResult<String> {
    let (prefix, rest) = if let Some(rest) = value.strip_prefix("~/") {
        ("~/", rest)
    } else if let Some(rest) = value.strip_prefix('/') {
        ("/", rest)
    } else if value == "." || value.starts_with("./") {
        ("", value.strip_prefix("./").unwrap_or(""))
    } else {
        return Err(AppError::new(format!(
            "Remote path must be absolute, home-relative (~/) or explicitly relative (./): {}",
            value
        )));
    };
    let mut parts: Vec<&str> = Vec::new();
    for segment in rest.split('/') {
        match segment {
            "" | "." => {}
            ".." => {
                if parts.pop().is_none() {
                    return Err(AppError::new(format!(
                        "Remote path escapes its base: {}",
                        value
                    )));
                }
            }
            other => parts.push(other),
        }
    }
    let joined = parts.join("/");
    if prefix == "~/" {
        Ok(format!("~/{}", joined))
    } else if prefix.is_empty() {
        Ok(joined)
    } else {
        Ok(format!("/{}", joined))
    }
}

pub fn ensure_local_path_allowed(
    connection: &crate::config::Connection,
    path: &Path,
) -> AppResult<()> {
    if connection.allowed_local_paths.is_empty() {
        return Ok(());
    }
    let probe = if path.exists() {
        path.to_path_buf()
    } else {
        path.parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .map(Path::to_path_buf)
            .unwrap_or_else(|| path.to_path_buf())
    };
    let absolute = canonical_or_absolute(probe);
    for entry in &connection.allowed_local_paths {
        let root = canonical_or_absolute(path_absolute(Path::new(entry))?);
        if absolute.starts_with(&root) {
            return Ok(());
        }
    }
    Err(AppError::new(format!(
        "Local path {} is outside allowedLocalPaths {:?} for connection {}",
        path.display(),
        connection.allowed_local_paths,
        connection.name
    )))
}

pub fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut value = bytes as f64;
    let mut index = 0;
    while value >= 1024.0 && index + 1 < UNITS.len() {
        value /= 1024.0;
        index += 1;
    }
    if index == 0 {
        format!("{} {}", bytes, UNITS[index])
    } else {
        format!("{:.1} {}", value, UNITS[index])
    }
}

pub fn hash_file(path: &Path) -> AppResult<String> {
    let bytes = std::fs::read(path)?;
    let mut hasher = Sha256::new();
    hasher.update(&bytes);
    Ok(format!("{:x}", hasher.finalize()))
}

pub fn write_private_file(path: &Path, bytes: &[u8]) -> AppResult<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, bytes)?;
    #[cfg(unix)]
    std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))?;
    std::fs::rename(tmp, path)?;
    Ok(())
}

pub fn run_with_timeout<T, F>(timeout_ms: u64, future: F) -> AppResult<T>
where
    F: std::future::Future<Output = AppResult<T>>,
{
    let runtime = tokio::runtime::Runtime::new()
        .map_err(|error| AppError::new(format!("Failed to create tokio runtime: {}", error)))?;
    block_with_timeout(&runtime, timeout_ms, future)
}

pub fn block_with_timeout<T, F>(
    runtime: &tokio::runtime::Runtime,
    timeout_ms: u64,
    future: F,
) -> AppResult<T>
where
    F: std::future::Future<Output = AppResult<T>>,
{
    runtime.block_on(async {
        tokio::time::timeout(Duration::from_millis(timeout_ms), future)
            .await
            .map_err(|_| AppError::new(format!("Operation timed out after {} ms", timeout_ms)))?
    })
}

pub fn normalize_positive_u64(value: &str, message: &str) -> AppResult<u64> {
    let parsed = value.parse::<u64>().map_err(|_| AppError::new(message))?;
    if parsed == 0 {
        return Err(AppError::new(message));
    }
    Ok(parsed)
}

#[cfg(unix)]
pub fn lock_file_exclusive(file: &std::fs::File) -> AppResult<()> {
    let fd = std::os::fd::AsRawFd::as_raw_fd(file);
    let rc = unsafe { libc::flock(fd, libc::LOCK_EX) };
    if rc == 0 {
        Ok(())
    } else {
        Err(AppError::new(format!(
            "Failed to acquire exclusive file lock: {}",
            std::io::Error::last_os_error()
        )))
    }
}

#[cfg(unix)]
pub fn unlock_file(file: &std::fs::File) -> AppResult<()> {
    let fd = std::os::fd::AsRawFd::as_raw_fd(file);
    let rc = unsafe { libc::flock(fd, libc::LOCK_UN) };
    if rc == 0 {
        Ok(())
    } else {
        Err(AppError::new(format!(
            "Failed to release file lock: {}",
            std::io::Error::last_os_error()
        )))
    }
}

#[cfg(not(unix))]
pub fn lock_file_exclusive(_file: &std::fs::File) -> AppResult<()> {
    Ok(())
}

#[cfg(not(unix))]
pub fn unlock_file(_file: &std::fs::File) -> AppResult<()> {
    Ok(())
}

pub fn resolve_pty(connection: &crate::config::Connection, override_pty: Option<bool>) -> bool {
    override_pty.or(connection.pty).unwrap_or(false)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigSnapshot {
    pub modified: Option<SystemTime>,
    pub len: u64,
    pub hash: String,
}

impl ConfigSnapshot {
    pub fn read(path: &Path) -> AppResult<Self> {
        let metadata = std::fs::metadata(path)?;
        Ok(Self {
            modified: metadata.modified().ok(),
            len: metadata.len(),
            hash: hash_file(path)?,
        })
    }

    pub fn metadata_matches(&self, path: &Path) -> AppResult<bool> {
        let metadata = std::fs::metadata(path)?;
        Ok(self.modified == metadata.modified().ok() && self.len == metadata.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn connection(allowed_local_paths: Vec<String>) -> crate::config::Connection {
        crate::config::Connection {
            name: "test".to_string(),
            host: "127.0.0.1".to_string(),
            port: 22,
            username: "root".to_string(),
            password: Some("p".to_string()),
            password_ref: None,
            private_key: None,
            passphrase: None,
            socks_proxy: None,
            jump_host: None,
            pty: None,
            keepalive_interval_secs: None,
            allowed_local_paths,
            command_whitelist: Vec::new(),
            command_blacklist: Vec::new(),
        }
    }

    #[test]
    fn shell_single_quote_neutralizes_command_substitution() {
        let quoted = shell_single_quote("a $(rm -rf /) `id` 'b'");
        assert_eq!(quoted, "'a $(rm -rf /) `id` '\\''b'\\'''");
        assert!(!quoted.starts_with('"'));
    }

    #[test]
    fn safe_relative_paths_reject_escapes() {
        assert!(is_safe_relative_path("src/main.rs"));
        assert!(is_safe_relative_path("a/b/c.txt"));
        assert!(!is_safe_relative_path("../etc/passwd"));
        assert!(!is_safe_relative_path("/etc/passwd"));
        assert!(!is_safe_relative_path("a//b"));
        assert!(!is_safe_relative_path(""));
        assert!(!is_safe_relative_path("~/secret"));
    }

    #[test]
    fn remote_path_must_stay_within_root() {
        let ok = ensure_remote_relative("/data/repo", "src/main.rs").unwrap();
        assert_eq!(ok, "/data/repo/src/main.rs");
        assert!(ensure_remote_relative("/data/repo", "../evil").is_err());
        assert!(ensure_remote_relative("/data/repo", "/etc/passwd").is_err());
    }

    #[test]
    fn remote_path_helpers_handle_home_paths() {
        assert_eq!(sftp_path("~/code/dvw/src"), "code/dvw/src");
        assert_eq!(sftp_path("/data/repo"), "/data/repo");
        assert_eq!(shell_remote_path("~/code"), "\"$HOME\"/'code'");
        assert_eq!(shell_remote_path("/data/repo"), "'/data/repo'");
    }

    #[test]
    fn allowed_local_paths_are_enforced() {
        let dir = tempfile::tempdir().unwrap();
        let inside = dir.path().join("inside.txt");
        std::fs::write(&inside, b"x").unwrap();
        let allowed = vec![dir.path().to_string_lossy().to_string()];
        let conn = connection(allowed);
        assert!(ensure_local_path_allowed(&conn, &inside).is_ok());
        assert!(ensure_local_path_allowed(&conn, Path::new("/etc/hostname")).is_err());
    }

    #[test]
    fn empty_allow_list_permits_all_paths() {
        let conn = connection(Vec::new());
        assert!(ensure_local_path_allowed(&conn, Path::new("/etc/hostname")).is_ok());
    }
}
