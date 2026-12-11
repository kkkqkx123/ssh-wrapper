use crate::error::{AppError, AppResult};
use sha2::{Digest, Sha256};
use std::env;
use std::fs::{File, OpenOptions};
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Stale remote scratch (manifest tmp, `.part*`, staging dirs) is only reclaimed
/// after this age. Kept deliberately larger than the default lease TTL so a slow
/// but still-lived transfer is never treated as garbage.
pub const REMOTE_SCRATCH_TTL_MS: u64 = 6 * 60 * 60 * 1000;
/// Local temp dirs and tool spill files left by crashed runs.
pub const LOCAL_TEMP_TTL_MS: u64 = 24 * 60 * 60 * 1000;

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

pub fn system_time_ms(time: SystemTime) -> u64 {
    time.duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Unique scratch suffix: pid + millis + monotonic serial. The serial keeps
/// names distinct even when two calls land in the same millisecond.
pub fn unique_tmp_tag() -> String {
    let serial = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("{}.{}.{}", std::process::id(), now_ms(), serial)
}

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

/// Builds the remote command for an exec call, prepending `cd -- '<dir>' &&`
/// when a directory is given. The directory is single-quoted so it cannot inject
/// shell syntax. Single source for the CLI, daemon and tool exec paths.
pub fn build_remote_exec(command: &str, directory: Option<&str>) -> String {
    match directory {
        Some(directory) => format!("cd -- {} && {}", shell_single_quote(directory), command),
        None => command.to_string(),
    }
}

/// Creates (or appends to) an owner-only file (unix mode 0600). Used for
/// sensitive scratch such as spilled command output that may contain secrets and
/// must not be world-readable in a shared temp dir.
pub fn create_private_append(path: &Path) -> std::io::Result<File> {
    let mut options = OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)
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

pub fn hash_bytes(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    format!("{:x}", hasher.finalize())
}

pub fn hash_file(path: &Path) -> AppResult<String> {
    let bytes = std::fs::read(path)?;
    Ok(hash_bytes(&bytes))
}

/// Deterministic per-process/per-tick scratch name used for atomic local writes.
pub fn local_scratch_path(path: &Path, tag: &str) -> PathBuf {
    let name = path
        .file_name()
        .map(|item| item.to_string_lossy().to_string())
        .unwrap_or_else(|| "file".to_string());
    path.with_file_name(format!("{}.{}.{}.tmp", name, tag, unique_tmp_tag()))
}

pub fn write_private_file(path: &Path, bytes: &[u8]) -> AppResult<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = local_scratch_path(path, "write");
    std::fs::write(&tmp, bytes)?;
    #[cfg(unix)]
    std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

/// Sanitizes a user supplied component (profile name, socket name) into a
/// filesystem-safe lock filename fragment.
pub fn sanitize_component(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
            out.push(ch);
        } else {
            out.push('-');
        }
    }
    if out.is_empty() {
        out.push_str("default");
    }
    out.truncate(96);
    out
}

/// True when `name` belongs to this tool's scratch namespace. Business files
/// are deliberately never matched. Covers bundle staging dirs and tool output
/// spill files so one sweeper reclaims both.
pub fn is_scratch_name(name: &str) -> bool {
    name.starts_with("ssh-wrapper-bundle-")
        || name.starts_with("ssh-wrapper-exec-")
        || name.starts_with("ssh-wrapper-tool-")
}

/// Pure staleness predicate used by the local temp sweeper and tests.
pub fn is_stale_scratch(name: &str, mtime_ms: u64, now_ms: u64, ttl_ms: u64) -> bool {
    is_scratch_name(name) && now_ms.saturating_sub(mtime_ms) > ttl_ms
}

/// Best-effort removal of stale local temp entries older than `ttl_ms`.
/// Returns the number of entries removed. Handles bundle staging dirs and
/// tool spill files alike.
pub fn sweep_stale_local_temp_dirs(now: u64, ttl_ms: u64) -> usize {
    let root = env::temp_dir();
    let Ok(entries) = std::fs::read_dir(&root) else {
        return 0;
    };
    let mut removed = 0;
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if !is_scratch_name(&name) {
            continue;
        }
        let Ok(metadata) = entry.metadata() else {
            continue;
        };
        let mtime_ms = metadata.modified().map(system_time_ms).unwrap_or(now);
        if is_stale_scratch(&name, mtime_ms, now, ttl_ms) {
            if entry.path().is_dir() {
                if std::fs::remove_dir_all(entry.path()).is_ok() {
                    removed += 1;
                }
            } else if std::fs::remove_file(entry.path()).is_ok() {
                removed += 1;
            }
        }
    }
    removed
}

/// Write `bytes` to a uniquely named temp file for truncated tool output.
/// Returns the file path on success. Callers expose the path in the result
/// envelope so agents can read the full content back. Files are reclaimed by
/// the stale temp sweeper after the local temp TTL.
pub fn spill_bytes_to_temp(prefix: &str, bytes: &[u8]) -> Option<std::path::PathBuf> {
    let path = std::env::temp_dir().join(format!("{prefix}-{}.log", unique_tmp_tag()));
    match std::fs::write(&path, bytes) {
        Ok(()) => Some(path),
        Err(_) => None,
    }
}

pub fn run_with_timeout<T, F>(timeout_ms: u64, future: F) -> AppResult<T>
where
    F: std::future::Future<Output = AppResult<T>>,
{
    // A blocking caller only drives one future to completion, so a current-thread
    // runtime is sufficient and much cheaper to build than a multi-thread runtime
    // (no per-call worker-thread pool). It is still created per call and dropped
    // afterwards, preserving the "connection lives with the call" lifecycle.
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LockOutcome {
    Acquired,
    WouldBlock,
}

pub fn open_lock_file(path: &Path) -> AppResult<File> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    Ok(OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)?)
}

#[cfg(unix)]
pub fn try_lock_file_exclusive(file: &File) -> AppResult<LockOutcome> {
    let fd = std::os::fd::AsRawFd::as_raw_fd(file);
    let rc = unsafe { libc::flock(fd, libc::LOCK_EX | libc::LOCK_NB) };
    if rc == 0 {
        return Ok(LockOutcome::Acquired);
    }
    let error = std::io::Error::last_os_error();
    match error.raw_os_error() {
        Some(code) if code == libc::EWOULDBLOCK || code == libc::EAGAIN => {
            Ok(LockOutcome::WouldBlock)
        }
        _ => Err(AppError::new(format!(
            "Failed to acquire exclusive file lock: {}",
            error
        ))),
    }
}

#[cfg(unix)]
pub fn lock_file_exclusive(file: &File) -> AppResult<()> {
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
pub fn unlock_file(file: &File) -> AppResult<()> {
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

#[cfg(windows)]
mod win_lock {
    use std::ffi::c_void;
    use std::os::windows::io::AsRawHandle;

    type Handle = *mut c_void;

    #[repr(C)]
    struct Overlapped {
        internal: usize,
        internal_high: usize,
        offset: u32,
        offset_high: u32,
        h_event: *mut c_void,
    }

    const LOCKFILE_FAIL_IMMEDIATELY: u32 = 0x0000_0001;
    const LOCKFILE_EXCLUSIVE_LOCK: u32 = 0x0000_0002;
    const MAX_LOW: u32 = u32::MAX;
    const MAX_HIGH: u32 = u32::MAX;

    #[link(name = "kernel32")]
    extern "system" {
        fn LockFileEx(
            file: Handle,
            flags: u32,
            reserved: u32,
            bytes_low: u32,
            bytes_high: u32,
            overlapped: *mut Overlapped,
        ) -> i32;
        fn UnlockFileEx(
            file: Handle,
            reserved: u32,
            bytes_low: u32,
            bytes_high: u32,
            overlapped: *mut Overlapped,
        ) -> i32;
    }

    fn overlapped() -> Overlapped {
        Overlapped {
            internal: 0,
            internal_high: 0,
            offset: 0,
            offset_high: 0,
            h_event: std::ptr::null_mut(),
        }
    }

    pub fn lock(file: &std::fs::File, nonblocking: bool) -> bool {
        let mut ov = overlapped();
        let mut flags = LOCKFILE_EXCLUSIVE_LOCK;
        if nonblocking {
            flags |= LOCKFILE_FAIL_IMMEDIATELY;
        }
        let handle = file.as_raw_handle() as Handle;
        unsafe { LockFileEx(handle, flags, 0, MAX_LOW, MAX_HIGH, &mut ov) != 0 }
    }

    pub fn unlock(file: &std::fs::File) -> bool {
        let mut ov = overlapped();
        let handle = file.as_raw_handle() as Handle;
        unsafe { UnlockFileEx(handle, 0, MAX_LOW, MAX_HIGH, &mut ov) != 0 }
    }
}

#[cfg(windows)]
pub fn try_lock_file_exclusive(file: &File) -> AppResult<LockOutcome> {
    if win_lock::lock(file, true) {
        return Ok(LockOutcome::Acquired);
    }
    let error = std::io::Error::last_os_error();
    // ERROR_LOCK_VIOLATION == 33 when the lock is held elsewhere.
    match error.raw_os_error() {
        Some(33) => Ok(LockOutcome::WouldBlock),
        _ => Err(AppError::new(format!(
            "Failed to acquire exclusive file lock: {}",
            error
        ))),
    }
}

#[cfg(windows)]
pub fn lock_file_exclusive(file: &File) -> AppResult<()> {
    if win_lock::lock(file, false) {
        Ok(())
    } else {
        Err(AppError::new(format!(
            "Failed to acquire exclusive file lock: {}",
            std::io::Error::last_os_error()
        )))
    }
}

#[cfg(windows)]
pub fn unlock_file(file: &File) -> AppResult<()> {
    if win_lock::unlock(file) {
        Ok(())
    } else {
        Err(AppError::new(format!(
            "Failed to release file lock: {}",
            std::io::Error::last_os_error()
        )))
    }
}

#[cfg(not(any(unix, windows)))]
pub fn try_lock_file_exclusive(_file: &File) -> AppResult<LockOutcome> {
    Ok(LockOutcome::Acquired)
}

#[cfg(not(any(unix, windows)))]
pub fn lock_file_exclusive(_file: &File) -> AppResult<()> {
    Ok(())
}

#[cfg(not(any(unix, windows)))]
pub fn unlock_file(_file: &File) -> AppResult<()> {
    Ok(())
}

/// RAII exclusive file lock. The OS releases the lock when the handle is closed
/// (process exit included), which is exactly the crash-safety property we want.
pub struct FileLockGuard {
    file: File,
}

impl FileLockGuard {
    pub fn acquire_blocking(path: &Path) -> AppResult<Self> {
        let file = open_lock_file(path)?;
        lock_file_exclusive(&file)?;
        Ok(Self { file })
    }

    /// Returns `None` when another process currently holds the lock.
    pub fn try_acquire(path: &Path) -> AppResult<Option<Self>> {
        let file = open_lock_file(path)?;
        match try_lock_file_exclusive(&file)? {
            LockOutcome::Acquired => Ok(Some(Self { file })),
            LockOutcome::WouldBlock => Ok(None),
        }
    }

    pub fn is_locked_by_other(path: &Path) -> AppResult<bool> {
        if !path.exists() {
            return Ok(false);
        }
        Ok(Self::try_acquire(path)?.is_none())
    }
}

impl Drop for FileLockGuard {
    fn drop(&mut self) {
        let _ = unlock_file(&self.file);
    }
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
            tool_allowlist: Vec::new(),
            tool_denylist: Vec::new(),
            tool_remote_roots: Vec::new(),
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

    #[test]
    fn sanitize_component_keeps_only_safe_characters() {
        assert_eq!(sanitize_component("mtl-dev_1"), "mtl-dev_1");
        assert_eq!(sanitize_component("a/b\\c:d"), "a-b-c-d");
        assert_eq!(sanitize_component("../etc/passwd"), "---etc-passwd");
        assert_eq!(sanitize_component(""), "default");
        assert_eq!(sanitize_component("名字").len(), 2);
    }

    #[test]
    fn scratch_predicate_only_matches_our_namespace() {
        assert!(is_scratch_name("ssh-wrapper-bundle-123-456"));
        assert!(is_scratch_name("ssh-wrapper-exec-1.2.3.log"));
        assert!(is_scratch_name("ssh-wrapper-tool-1.2.3.log"));
        assert!(!is_scratch_name("bundle-123"));
        assert!(is_stale_scratch("ssh-wrapper-bundle-1", 1_000, 2_000, 500));
        assert!(!is_stale_scratch("ssh-wrapper-bundle-1", 1_000, 1_400, 500));
        assert!(!is_stale_scratch("important.txt", 0, 10_000_000, 1));
    }

    #[test]
    fn local_scratch_paths_are_unique_and_atomic_target_restored() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("config.json");
        let first = local_scratch_path(&target, "write");
        std::thread::sleep(std::time::Duration::from_millis(2));
        let second = local_scratch_path(&target, "write");
        assert_ne!(first, second);
        assert!(first
            .to_string_lossy()
            .contains(&std::process::id().to_string()));
        write_private_file(&target, b"payload").unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"payload");
    }

    #[cfg(unix)]
    #[test]
    fn file_lock_guard_reports_contention_and_releases_on_drop() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("locks").join("sync-demo.lock");
        let first = FileLockGuard::try_acquire(&path).unwrap().unwrap();
        assert!(FileLockGuard::try_acquire(&path).unwrap().is_none());
        assert!(FileLockGuard::is_locked_by_other(&path).unwrap());
        drop(first);
        assert!(!FileLockGuard::is_locked_by_other(&path).unwrap());
        let second = FileLockGuard::try_acquire(&path).unwrap().unwrap();
        drop(second);
    }

    #[test]
    fn build_remote_exec_quotes_directory() {
        assert_eq!(build_remote_exec("pwd", None), "pwd");
        assert_eq!(build_remote_exec("pwd", Some("/tmp/x")), "cd -- '/tmp/x' && pwd");
        assert_eq!(build_remote_exec("pwd", Some("a b")), "cd -- 'a b' && pwd");
    }

    #[cfg(unix)]
    #[test]
    fn create_private_append_uses_owner_only_permissions() {
        use std::io::Write as _;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("spill.log");
        {
            let mut file = create_private_append(&path).unwrap();
            file.write_all(b"secret").unwrap();
        }
        let mode = std::fs::metadata(&path)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
    }
}
