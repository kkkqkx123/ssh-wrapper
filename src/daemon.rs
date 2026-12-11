use crate::config::{find_connection, load_config, Connection, ExecuteArgs, TransferArgs};
use crate::error::{AppError, AppResult};
use crate::ssh::{connect_russh, execute_remote_command_with_session_async, RusshClient};
use crate::transfer::{download_file_with_session_async, upload_file_with_session_async};
#[cfg(windows)]
use crate::utils::home_dir;
use crate::utils::{
    block_with_timeout, canonical_or_absolute, path_absolute, path_absolute_from, resolve_pty,
    ConfigSnapshot,
};
use russh::Disconnect;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::env;
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

const DEFAULT_CACHE_TTL_MS: u64 = 180_000;
const DAEMON_START_TIMEOUT_MS: u64 = 3_000;
const DAEMON_REQUEST_TIMEOUT_MS: u64 = 86_400_000;
/// Overall cap for pooled upload/download. Transfers must not borrow the 30 s
/// exec default (transfer requests carry no timeout field), but they still
/// need a bound so a hung remote cannot pin a pool entry forever.
const DAEMON_TRANSFER_TIMEOUT_MS: u64 = 86_400_000;
const DAEMON_RESPONSE_LENGTH_BYTES: usize = 8;

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DaemonRequest {
    pub operation: String,
    pub config_path: PathBuf,
    pub cwd: PathBuf,
    pub connection_name: String,
    pub command: Option<String>,
    pub directory: Option<String>,
    pub timeout: Option<u64>,
    pub local_path: Option<String>,
    pub remote_path: Option<String>,
    pub cache_ttl_ms: Option<u64>,
    pub insecure_skip_host_key: Option<bool>,
    pub pty: Option<bool>,
    pub tool: Option<String>,
    pub args: Option<serde_json::Value>,
    pub dry_run: Option<bool>,
    pub max_output_bytes: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DaemonResponse {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stdout: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_result: Option<serde_json::Value>,
    /// Protocol version handshake. Filled in by `write_daemon_response`;
    /// clients treat a missing or mismatched version as an unhealthy daemon
    /// so a stale daemon is replaced after a binary upgrade.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
}

pub(crate) struct PoolEntry {
    session: russh::client::Handle<RusshClient>,
    last_used_at: Instant,
    ttl_ms: u64,
}

pub struct DaemonState {
    pub runtime: Arc<tokio::runtime::Runtime>,
    pub config_snapshot: ConfigSnapshot,
    pub configs: Vec<Connection>,
    pub connections: HashMap<String, PoolEntry>,
}
/// Shared daemon state. Requests are served on per-connection threads; the
/// mutex guards pool mutation and config reload only — remote execution in
/// `execute_prepared` runs without holding it.
pub struct DaemonShared {
    pub state: DaemonState,
    pub last_activity_at: Instant,
    pub stop_requested: bool,
    /// Per-connection-key mutual exclusion. The sentinel is held across the
    /// whole checkout→execute→put-back cycle so requests for the same pooled
    /// connection serialize instead of each building a fresh one. The leaked
    /// per-key mutex keeps the guard type `'static`; the count of live keys
    /// is bounded by distinct connections in the config.
    pub per_key_guards: HashMap<String, Arc<KeyMutex>>,
}

type KeyMutex = &'static std::sync::Mutex<()>;

struct KeyGuard {
    sentinel: Arc<KeyMutex>,
    _lock: std::sync::MutexGuard<'static, ()>,
}

pub type SharedDaemonState = Arc<Mutex<DaemonShared>>;

fn lock_daemon(shared: &SharedDaemonState) -> MutexGuard<'_, DaemonShared> {
    shared.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl DaemonState {
    pub fn new(config_path: &Path) -> AppResult<Self> {
        Ok(Self {
            runtime: Arc::new(
                tokio::runtime::Runtime::new().map_err(|error| {
                    AppError::new(format!("Failed to create tokio runtime: {}", error))
                })?,
            ),
            config_snapshot: ConfigSnapshot::read(config_path)?,
            configs: load_config(config_path)?,
            connections: HashMap::new(),
        })
    }
}

fn cache_ttl(global: &crate::config::GlobalArgs) -> u64 {
    global.cache_ttl_ms.unwrap_or(DEFAULT_CACHE_TTL_MS)
}

pub fn request_stop_daemon(config_path: &Path) -> AppResult<()> {
    let config_path = path_absolute(config_path)?;
    let socket_path = get_socket_path(&config_path)?;
    let mut stream = connect_socket(&socket_path, DAEMON_REQUEST_TIMEOUT_MS)?;
    let request = serde_json::json!({
        "operation": "stop",
        "configPath": config_path,
        "cwd": env::current_dir()?,
        "connectionName": "__daemon__"
    });
    let line = format!("{}\n", serde_json::to_string(&request)?);
    stream.write_all(line.as_bytes())?;
    stream.flush()?;
    validate_daemon_response(read_daemon_response(&mut stream)?)?;
    Ok(())
}

pub fn request_daemon_execute(parsed: &ExecuteArgs, command: &str) -> AppResult<String> {
    let config_path = path_absolute(&parsed.global.config_path)?;
    let request = serde_json::json!({
        "operation": "execute",
        "configPath": config_path,
        "cwd": env::current_dir()?,
        "connectionName": parsed.connection_name,
        "command": command,
        "directory": parsed.directory,
        "timeout": parsed.timeout_ms,
        "cacheTtlMs": cache_ttl(&parsed.global),
        "insecureSkipHostKey": parsed.global.insecure_skip_host_key,
        "pty": parsed.pty,
    });
    let response = request_daemon(&config_path, &request)?;
    Ok(response.stdout.unwrap_or_default())
}

pub fn request_daemon_transfer(parsed: &TransferArgs, operation: &str) -> AppResult<()> {
    let config_path = path_absolute(&parsed.global.config_path)?;
    let request = serde_json::json!({
        "operation": operation,
        "configPath": config_path,
        "cwd": env::current_dir()?,
        "connectionName": parsed.connection_name,
        "localPath": parsed.local_path,
        "remotePath": parsed.remote_path,
        "cacheTtlMs": cache_ttl(&parsed.global),
        "insecureSkipHostKey": parsed.global.insecure_skip_host_key,
    });
    request_daemon(&config_path, &request)?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub fn request_daemon_tool(
    config_path: &Path,
    connection_name: &str,
    tool: &str,
    args: &serde_json::Value,
    timeout_ms: u64,
    cache_ttl_ms: Option<u64>,
    insecure_skip_host_key: bool,
    dry_run: bool,
    max_output_bytes: Option<usize>,
) -> AppResult<serde_json::Value> {
    let resolved = path_absolute(config_path)?;
    let request = serde_json::json!({
        "operation": "tool",
        "configPath": resolved,
        "cwd": env::current_dir()?,
        "connectionName": connection_name,
        "tool": tool,
        "args": args,
        "timeout": timeout_ms,
        "cacheTtlMs": cache_ttl_ms,
        "insecureSkipHostKey": insecure_skip_host_key,
        "dryRun": dry_run,
        "maxOutputBytes": max_output_bytes,
    });
    let response = request_daemon(&resolved, &request)?;
    response.tool_result.ok_or_else(|| AppError::new("Daemon tool response is missing tool_result"))
}

fn request_daemon(config_path: &Path, request: &serde_json::Value) -> AppResult<DaemonResponse> {
    let socket_path = get_socket_path(config_path)?;
    ensure_daemon(&socket_path, config_path)?;
    let mut stream = connect_socket(&socket_path, DAEMON_REQUEST_TIMEOUT_MS)?;
    let line = format!("{}\n", serde_json::to_string(request)?);
    stream.write_all(line.as_bytes())?;
    stream.flush()?;
    let response = read_daemon_response(&mut stream);
    if matches!(
        &response,
        Err(error) if error.is_daemon_connection_closed()
    ) {
        ensure_daemon(&socket_path, config_path)?;
        let mut retry_stream = connect_socket(&socket_path, DAEMON_REQUEST_TIMEOUT_MS)?;
        retry_stream.write_all(line.as_bytes())?;
        retry_stream.flush()?;
        let retry_response = read_daemon_response(&mut retry_stream)?;
        return validate_daemon_response(retry_response);
    }
    validate_daemon_response(response?)
}

fn validate_daemon_response(response: DaemonResponse) -> AppResult<DaemonResponse> {
    if !response.ok {
        return Err(AppError::new(response.message.unwrap_or_else(|| {
            "Daemon returned an empty response".to_string()
        })));
    }
    Ok(response)
}

struct DaemonStartLock {
    _guard: crate::utils::FileLockGuard,
}

impl DaemonStartLock {
    fn acquire(socket_path: &Path) -> AppResult<Self> {
        let lock_path = socket_path.with_extension("lock");
        let guard = crate::utils::FileLockGuard::acquire_blocking(&lock_path)?;
        Ok(Self { _guard: guard })
    }
}

fn daemon_is_healthy(socket_path: &Path) -> bool {
    let Ok(mut stream) = connect_socket(socket_path, 500) else {
        return false;
    };
    if stream.write_all(b"{\"operation\":\"ping\"}\n").is_err() {
        return false;
    }
    matches!(
        read_ping_version(&mut stream),
        Ok(version) if version == env!("CARGO_PKG_VERSION")
    )
}

/// Reads a ping reply through the framed protocol and returns the daemon
/// version. A missing version field (e.g. an older daemon) reads as empty and
/// counts as a mismatch, so a stale daemon is replaced after an upgrade.
fn read_ping_version<S: Read>(stream: &mut S) -> AppResult<String> {
    Ok(read_daemon_response(stream)?.version.unwrap_or_default())
}

fn ensure_daemon(socket_path: &Path, config_path: &Path) -> AppResult<()> {
    if daemon_is_healthy(socket_path) {
        return Ok(());
    }

    let _start_lock = DaemonStartLock::acquire(socket_path)?;
    if daemon_is_healthy(socket_path) {
        return Ok(());
    }

    unlink_socket_path(socket_path)?;
    let log_path = daemon_log_path(config_path)?;
    spawn_daemon(socket_path, config_path, &log_path)?;
    wait_for_daemon(socket_path, &log_path)
}

fn spawn_daemon(socket_path: &Path, config_path: &Path, log_path: &Path) -> AppResult<()> {
    let exe = env::current_exe()?;
    let _ = fs::remove_file(log_path);
    let stderr = OpenOptions::new()
        .create(true)
        .append(true)
        .open(log_path)
        .map_err(|error| {
            AppError::new(format!(
                "Failed to open daemon log file {}: {}",
                log_path.display(),
                error
            ))
        })?;
    let mut command = Command::new(exe);
    command
        .arg("__daemon")
        .arg("--socket")
        .arg(socket_path)
        .arg("--config")
        .arg(config_path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::from(stderr))
        .current_dir(crate::utils::project_root()?);
    command.spawn()?;
    Ok(())
}

fn wait_for_daemon(socket_path: &Path, log_path: &Path) -> AppResult<()> {
    let start = Instant::now();
    let mut last_error = None;
    while start.elapsed() < Duration::from_millis(DAEMON_START_TIMEOUT_MS) {
        match connect_socket(socket_path, 500).and_then(|mut stream| {
            stream.write_all(b"{\"operation\":\"ping\"}\n")?;
            stream.flush()?;
            let version = read_ping_version(&mut stream)?;
            if version != env!("CARGO_PKG_VERSION") {
                Err(AppError::new(format!(
                    "Daemon version mismatch: daemon reports '{}', client expects '{}'",
                    version,
                    env!("CARGO_PKG_VERSION")
                )))
            } else {
                Ok(())
            }
        }) {
            Ok(()) => return Ok(()),
            Err(error) => {
                last_error = Some(error.to_string());
                std::thread::sleep(Duration::from_millis(100));
            }
        }
    }
    let mut message = format!(
        "Timed out waiting for daemon to start: {}; log: {}",
        last_error.unwrap_or_else(|| "unknown error".to_string()),
        log_path.display()
    );
    if let Some(stderr) = read_daemon_log_tail(log_path) {
        message.push_str(&format!("，stderr: {}", stderr));
    }
    Err(AppError::new(message))
}

pub fn get_daemon_dir() -> AppResult<PathBuf> {
    #[cfg(unix)]
    let uid = unsafe { libc::getuid() }.to_string();
    #[cfg(not(unix))]
    let uid = "nouid".to_string();
    let dir = env::temp_dir().join(format!("agent-ssh-cli-{}", uid));
    fs::create_dir_all(&dir)?;
    #[cfg(unix)]
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))?;
    Ok(dir)
}

pub fn daemon_log_path(config_path: &Path) -> AppResult<PathBuf> {
    let resolved = path_absolute(config_path)?;
    let parent = resolved
        .parent()
        .ok_or_else(|| AppError::new("Failed to determine config directory"))?;
    let mut hasher = Sha256::new();
    hasher.update(resolved.to_string_lossy().as_bytes());
    let digest = format!("{:x}", hasher.finalize());
    Ok(parent.join(format!("ssh-wrapper-daemon-{}.log", &digest[..12])))
}

fn read_daemon_log_tail(log_path: &Path) -> Option<String> {
    let raw = fs::read_to_string(log_path).ok()?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    const MAX_LOG_CHARS: usize = 1200;
    let tail: String = trimmed
        .chars()
        .rev()
        .take(MAX_LOG_CHARS)
        .collect::<String>()
        .chars()
        .rev()
        .collect();
    Some(tail)
}

pub fn get_socket_path(config_path: &Path) -> AppResult<PathBuf> {
    let resolved = path_absolute(config_path)?;
    let mut hasher = Sha256::new();
    hasher.update(resolved.to_string_lossy().as_bytes());
    let digest = format!("{:x}", hasher.finalize());
    #[cfg(windows)]
    {
        let user_key = env::var("USERPROFILE")
            .or_else(|_| env::var("USERNAME"))
            .unwrap_or_else(|_| {
                home_dir()
                    .unwrap_or_else(|| PathBuf::from("nouser"))
                    .display()
                    .to_string()
            });
        let mut user_hasher = Sha256::new();
        user_hasher.update(user_key.as_bytes());
        let user_digest = format!("{:x}", user_hasher.finalize());
        return Ok(PathBuf::from(format!(
            "agent-ssh-cli-{}-{}",
            &user_digest[..12],
            &digest[..24]
        )));
    }
    #[cfg(unix)]
    {
        Ok(get_daemon_dir()?.join(format!("{}.sock", &digest[..24])))
    }
}

pub fn unlink_socket_path(socket_path: &Path) -> AppResult<()> {
    #[cfg(windows)]
    {
        let _ = socket_path;
        return Ok(());
    }
    #[cfg(unix)]
    match fs::remove_file(socket_path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

#[cfg(unix)]
pub fn connect_socket(
    socket_path: &Path,
    timeout_ms: u64,
) -> AppResult<std::os::unix::net::UnixStream> {
    let stream = std::os::unix::net::UnixStream::connect(socket_path)?;
    let timeout = Some(Duration::from_millis(timeout_ms));
    stream.set_read_timeout(timeout)?;
    stream.set_write_timeout(timeout)?;
    Ok(stream)
}

#[cfg(windows)]
pub fn connect_socket(
    socket_path: &Path,
    _timeout_ms: u64,
) -> AppResult<interprocess::local_socket::Stream> {
    use interprocess::local_socket::prelude::*;
    use interprocess::local_socket::GenericNamespaced;
    let pipe_name = windows_pipe_name_from_path(socket_path);
    let name = pipe_name
        .as_str()
        .to_ns_name::<GenericNamespaced>()
        .map_err(|error| AppError::new(format!("Failed to create pipe name: {}", error)))?;
    interprocess::local_socket::Stream::connect(name)
        .map_err(|error| AppError::new(error.to_string()))
}

#[cfg(windows)]
fn windows_pipe_name_from_path(socket_path: &Path) -> String {
    socket_path
        .to_string_lossy()
        .replace('\\', "-")
        .replace(':', "")
        .replace('/', "-")
}

pub fn read_line_from_socket<S: Read>(stream: &mut S) -> AppResult<String> {
    let mut bytes = Vec::new();
    let mut one = [0_u8; 1];
    loop {
        let count = stream.read(&mut one)?;
        if count == 0 {
            break;
        }
        if one[0] == b'\n' {
            break;
        }
        bytes.push(one[0]);
    }
    String::from_utf8(bytes)
        .map_err(|error| AppError::new(format!("Failed to decode socket data as UTF-8: {}", error)))
}

pub fn read_daemon_response<S: Read>(stream: &mut S) -> AppResult<DaemonResponse> {
    let mut header = [0_u8; DAEMON_RESPONSE_LENGTH_BYTES];
    match stream.read_exact(&mut header) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::UnexpectedEof => {
            return Err(AppError::daemon_connection_closed());
        }
        Err(error) => return Err(error.into()),
    }
    let length_text = std::str::from_utf8(&header)
        .map_err(|error| AppError::new(format!("Invalid response header encoding: {}", error)))?;
    let length = usize::from_str_radix(length_text, 16)
        .map_err(|error| AppError::new(format!("Invalid response header: {}", error)))?;
    let mut body = vec![0_u8; length];
    stream
        .read_exact(&mut body)
        .map_err(|error| AppError::new(format!("Failed to read response body: {}", error)))?;
    serde_json::from_slice(&body)
        .map_err(|error| AppError::new(format!("Failed to parse response JSON: {}", error)))
}

pub fn write_daemon_response<S: Write>(stream: &mut S, response: &DaemonResponse) -> AppResult<()> {
    // Stamp the protocol version at the single write site so every daemon
    // response participates in the health-check handshake.
    let mut response = response.clone();
    if response.version.is_none() {
        response.version = Some(env!("CARGO_PKG_VERSION").to_string());
    }
    let body = serde_json::to_vec(&response)?;
    if body.len() > u32::MAX as usize {
        return Err(AppError::new("Daemon response is too large"));
    }
    let header = format!("{:08x}", body.len());
    stream.write_all(header.as_bytes())?;
    stream.write_all(&body)?;
    stream.flush()?;
    Ok(())
}

#[cfg(unix)]
pub fn run_daemon(argv: Vec<String>) -> AppResult<()> {
    let (socket_path, config_path) = parse_daemon_args(argv)?;
    let listener = std::os::unix::net::UnixListener::bind(&socket_path)?;
    fs::set_permissions(&socket_path, fs::Permissions::from_mode(0o600))?;
    let bound_config_path = path_absolute(&config_path)?;
    let shared: SharedDaemonState = Arc::new(Mutex::new(DaemonShared {
        state: DaemonState::new(&bound_config_path)?,
        last_activity_at: Instant::now(),
        stop_requested: false,
        per_key_guards: HashMap::new(),
    }));
    loop {
        let (wait_ms, stop_requested) = {
            let mut guard = lock_daemon(&shared);
            expire_connections(&mut guard.state.connections);
            let wait = next_daemon_wait_ms(&guard.state.connections, guard.last_activity_at);
            (wait, guard.stop_requested)
        };
        if stop_requested {
            break;
        }
        listener.set_nonblocking(true)?;
        match listener.accept() {
            Ok((mut stream, _)) => {
                lock_daemon(&shared).last_activity_at = Instant::now();
                stream.set_nonblocking(false)?;
                let worker_shared = Arc::clone(&shared);
                let worker_config_path = bound_config_path.clone();
                std::thread::spawn(move || {
                    serve_worker(&mut stream, worker_config_path, worker_shared)
                });
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(wait_ms.min(100)));
                let idle = {
                    let guard = lock_daemon(&shared);
                    guard.state.connections.is_empty()
                        && guard.last_activity_at.elapsed()
                            >= Duration::from_millis(DEFAULT_CACHE_TTL_MS)
                };
                if idle {
                    break;
                }
            }
            Err(error) => return Err(error.into()),
        }
    }
    unlink_socket_path(&socket_path)?;
    Ok(())
}

#[cfg(windows)]
pub fn run_daemon(argv: Vec<String>) -> AppResult<()> {
    use interprocess::local_socket::prelude::*;
    use interprocess::local_socket::GenericNamespaced;
    let (socket_path, config_path) = parse_daemon_args(argv)?;
    let pipe_name = windows_pipe_name_from_path(&socket_path);
    let name = pipe_name
        .as_str()
        .to_ns_name::<GenericNamespaced>()
        .map_err(|error| AppError::new(format!("Failed to create pipe name: {}", error)))?;
    let listener = interprocess::local_socket::ListenerOptions::new()
        .name(name)
        .create_sync()?;
    let bound_config_path = path_absolute(&config_path)?;
    let shared: SharedDaemonState = Arc::new(Mutex::new(DaemonShared {
        state: DaemonState::new(&bound_config_path)?,
        last_activity_at: Instant::now(),
        stop_requested: false,
        per_key_guards: HashMap::new(),
    }));
    loop {
        {
            let mut guard = lock_daemon(&shared);
            expire_connections(&mut guard.state.connections);
            if guard.stop_requested {
                break;
            }
        }
        match listener.accept() {
            Ok(mut stream) => {
                lock_daemon(&shared).last_activity_at = Instant::now();
                let worker_shared = Arc::clone(&shared);
                let worker_config_path = bound_config_path.clone();
                std::thread::spawn(move || {
                    serve_worker(&mut stream, worker_config_path, worker_shared)
                });
            }
            Err(error) => return Err(AppError::new(error.to_string())),
        }
        let idle = {
            let guard = lock_daemon(&shared);
            guard.state.connections.is_empty()
                && guard.last_activity_at.elapsed() >= Duration::from_millis(DEFAULT_CACHE_TTL_MS)
        };
        if idle {
            break;
        }
    }
    Ok(())
}

fn parse_daemon_args(argv: Vec<String>) -> AppResult<(PathBuf, PathBuf)> {
    let mut socket_path = None;
    let mut config_path = None;
    let mut iter = argv.into_iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--socket" => socket_path = iter.next().map(PathBuf::from),
            "--config" => config_path = iter.next().map(PathBuf::from),
            _ => {}
        }
    }
    let socket_path =
        socket_path.ok_or_else(|| AppError::new("Missing --socket argument for daemon"))?;
    let config_path =
        config_path.ok_or_else(|| AppError::new("Missing --config argument for daemon"))?;
    Ok((socket_path, config_path))
}

fn next_daemon_wait_ms(connections: &HashMap<String, PoolEntry>, last_activity_at: Instant) -> u64 {
    if connections.is_empty() {
        return DEFAULT_CACHE_TTL_MS
            .saturating_sub(last_activity_at.elapsed().as_millis() as u64)
            .max(100);
    }
    connections
        .values()
        .map(|entry| {
            entry
                .ttl_ms
                .saturating_sub(entry.last_used_at.elapsed().as_millis() as u64)
                .max(100)
        })
        .min()
        .unwrap_or(DEFAULT_CACHE_TTL_MS)
}

fn expire_connections(connections: &mut HashMap<String, PoolEntry>) {
    let expired: Vec<String> = connections
        .iter()
        .filter_map(|(key, entry)| {
            if entry.last_used_at.elapsed() >= Duration::from_millis(entry.ttl_ms) {
                Some(key.clone())
            } else {
                None
            }
        })
        .collect();
    for key in expired {
        connections.remove(&key);
    }
}

/// Serves one client connection on its own worker thread: stream handling,
/// execution, and the response write all happen outside the state lock.
fn serve_worker<S: Read + Write>(
    stream: &mut S,
    bound_config_path: PathBuf,
    shared: SharedDaemonState,
) {
    match serve_daemon_stream(stream, &bound_config_path, &shared) {
        Ok(response) => {
            let should_stop = response.stdout.as_deref() == Some("stop");
            if let Err(error) = write_daemon_response(stream, &response) {
                eprintln!("[daemon] failed to write response: {}", error);
            }
            if should_stop {
                #[cfg(unix)]
                {
                    lock_daemon(&shared).stop_requested = true;
                }
                #[cfg(windows)]
                {
                    // The Windows accept loop blocks on accept(), so a graceful
                    // flag would only be observed on the next connection. The
                    // named pipe disappears when the process exits; no unlink
                    // is needed.
                    std::process::exit(0);
                }
            }
        }
        Err(error) => {
            let response = DaemonResponse {
                ok: false,
                message: Some(error.to_string()),
                stdout: None,
                tool_result: None,
                version: None,
            };
            let _ = write_daemon_response(stream, &response);
        }
    }
}

fn serve_daemon_stream<S: Read + Write>(
    stream: &mut S,
    bound_config_path: &Path,
    shared: &SharedDaemonState,
) -> AppResult<DaemonResponse> {
    let line = read_line_from_socket(stream)?;
    let raw_value: serde_json::Value = serde_json::from_str(&line)?;
    if raw_value.get("operation").and_then(|item| item.as_str()) == Some("ping") {
        return Ok(DaemonResponse {
            ok: true,
            message: None,
            stdout: None,
            tool_result: None,
            version: None,
        });
    }
    if raw_value.get("operation").and_then(|item| item.as_str()) == Some("stop") {
        return Ok(DaemonResponse {
            ok: true,
            message: None,
            stdout: Some("stop".to_string()),
            tool_result: None,
            version: None,
        });
    }
    let request: DaemonRequest = serde_json::from_value(raw_value)?;
    let meta = prepare_daemon_request(&request, bound_config_path, shared)?;
    // Serialize requests for the same pooled connection key; different keys
    // stay concurrent. The guard is acquired without holding the global
    // state lock so a waiting worker cannot block pool mutations.
    let key_guard = acquire_key_guard(shared, &meta.key);
    let key = meta.key.clone();
    let outcome = execute_with_guard(shared, meta);
    release_key_guard(shared, &key, key_guard);
    outcome
}

/// Lock-free phase of a request (per-key guard held): pool checkout, remote
/// execution, and pool restore.
fn execute_with_guard(shared: &SharedDaemonState, meta: PreparedMeta) -> AppResult<DaemonResponse> {
    let key = meta.key.clone();
    let ttl_ms = meta.ttl_ms;
    let entry = checkout_entry(shared, &meta)?;
    let (response, restore) = execute_prepared(meta, entry)?;
    if let Some(entry) = restore {
        put_back_entry(shared, key, entry, ttl_ms);
    }
    Ok(response)
}

/// Takes the per-key sentinel from the registry without holding it, then
/// blocks on the per-key mutex outside the global state lock.
fn acquire_key_guard(shared: &SharedDaemonState, key: &str) -> KeyGuard {
    let sentinel = {
        let mut guard = lock_daemon(shared);
        guard
            .per_key_guards
            .entry(key.to_string())
            .or_insert_with(|| Arc::new(Box::leak(Box::new(std::sync::Mutex::new(())))))
            .clone()
    };
    let mutex: KeyMutex = *sentinel;
    let lock = mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    KeyGuard {
        sentinel,
        _lock: lock,
    }
}

/// Releases the per-key guard and drops the registry entry when no other
/// holder exists, so the registry does not grow with key churn.
fn release_key_guard(shared: &SharedDaemonState, key: &str, guard: KeyGuard) {
    // The guard holds the only non-registry sentinel clone; detect "last
    // holder" before dropping anything.
    let last_holder = Arc::strong_count(&guard.sentinel) == 2;
    drop(guard);
    if last_holder {
        lock_daemon(shared).per_key_guards.remove(key);
    }
}

/// Lock-held checkout: remove the pooled entry for the key, or build a fresh
/// connection (outside the global lock) when the pool is empty. The per-key
/// guard guarantees no other request for this key is in flight, so an empty
/// pool cannot race with another checkout of the same key.
fn checkout_entry(shared: &SharedDaemonState, meta: &PreparedMeta) -> AppResult<PoolEntry> {
    let existing = {
        let mut guard = lock_daemon(shared);
        guard.last_activity_at = Instant::now();
        guard.state.connections.remove(&meta.key)
    };
    if let Some(entry) = existing {
        return Ok(entry);
    }
    let session = block_with_timeout(
        &meta.runtime,
        meta.request.timeout.unwrap_or(30000),
        connect_russh(&meta.configs, &meta.connection, &meta.host_key),
    )?;
    Ok(PoolEntry {
        session,
        last_used_at: Instant::now(),
        ttl_ms: meta.ttl_ms,
    })
}

/// Everything a worker thread needs to execute one request without touching
/// the shared daemon state.
struct PreparedMeta {
    key: String,
    ttl_ms: u64,
    runtime: Arc<tokio::runtime::Runtime>,
    configs: Vec<Connection>,
    connection: Connection,
    host_key: crate::known_hosts::HostKeyContext,
    request: DaemonRequest,
}

/// Lock-held phase of a request: config reload, policy validation, and key
/// resolution. Pool checkout happens afterwards under the per-key guard.
fn prepare_daemon_request(
    request: &DaemonRequest,
    bound_config_path: &Path,
    shared: &SharedDaemonState,
) -> AppResult<PreparedMeta> {
    let mut guard = lock_daemon(shared);
    let state = &mut guard.state;
    let request_config_path = path_absolute(&request.config_path)?;
    if request_config_path != bound_config_path {
        return Err(AppError::new(
            "Request config path does not match the daemon config path",
        ));
    }
    let ttl_ms = request.cache_ttl_ms.unwrap_or(DEFAULT_CACHE_TTL_MS);
    if ttl_ms == 0 {
        return Err(AppError::new("cacheTtlMs must be greater than 0"));
    }
    if !matches!(
        request.operation.as_str(),
        "execute" | "upload" | "download" | "tool"
    ) {
        return Err(AppError::new(format!(
            "Unsupported daemon operation: {}",
            request.operation
        )));
    }
    reload_daemon_config_if_changed(bound_config_path, state)?;
    crate::config::resolve_password_ref_for_connection(
        bound_config_path,
        &mut state.configs,
        &request.connection_name,
    )?;
    crate::config::resolve_jump_password_refs(
        bound_config_path,
        &mut state.configs,
        &request.connection_name,
    )?;
    crate::config::validate_jump_hosts(&state.configs)?;
    let connection = find_connection(&state.configs, &request.connection_name)?.clone();
    if request.operation == "execute" {
        let command = request
            .command
            .as_deref()
            .ok_or_else(|| AppError::new("Missing command in execute request"))?;
        crate::config::validate_command(&connection, command)?;
    }
    let key = build_connection_key(bound_config_path, &state.configs, &connection);
    let insecure = request.insecure_skip_host_key.unwrap_or(false);
    let host_key = crate::known_hosts::HostKeyContext::for_connection(
        bound_config_path,
        &connection,
        insecure,
    )?;
    Ok(PreparedMeta {
        key,
        ttl_ms,
        runtime: Arc::clone(&state.runtime),
        configs: state.configs.clone(),
        connection,
        host_key,
        request: request.clone(),
    })
}
/// Lock-free phase of a request: remote execution on the checked-out pool
/// entry. Returns the response plus the entry to restore; a discarded entry
/// (timeout) is disconnected instead of being returned to the pool.
fn execute_prepared(
    meta: PreparedMeta,
    mut entry: PoolEntry,
) -> AppResult<(DaemonResponse, Option<PoolEntry>)> {
    let PreparedMeta {
        runtime,
        configs,
        connection,
        host_key,
        request,
        ..
    } = meta;
    let operation = request.operation.clone();
    match operation.as_str() {
        "tool" => {
            let tool = request
                .tool
                .ok_or_else(|| AppError::new("Missing tool in tool request"))?;
            let args = request
                .args
                .unwrap_or(serde_json::Value::Object(Default::default()));
            let timeout_ms = request.timeout.unwrap_or(30000);
            let mut ctx = crate::tool::context::ToolContext::new();
            if request.dry_run.unwrap_or(false) {
                ctx = ctx.with_dry_run(true);
            }
            if let Some(budget) = request.max_output_bytes.filter(|value| *value > 0) {
                ctx = ctx.with_max_output_bytes(budget);
            }
            // dry_run only shapes the context; timeout mapping, auditing, and
            // pool-restore policy are shared with real execution.
            let tool_result = match block_with_timeout(&runtime, timeout_ms, async {
                Ok::<_, AppError>(crate::tool::executor::execute_tool_with_session(
                    &entry.session,
                    &connection,
                    &tool,
                    &args,
                    &ctx,
                )
                .await)
            }) {
                Ok(result) => result,
                Err(error) => crate::tool::result::ToolResult::fail(
                    &tool,
                    crate::tool::error::ToolError::new(
                        crate::tool::error::ErrorCode::Timeout,
                        error.to_string(),
                    ),
                ),
            };
            let timed_out = tool_result
                .error
                .as_ref()
                .is_some_and(|item| item.code == crate::tool::error::ErrorCode::Timeout);
            crate::tool::result::log_tool_audit(&tool, &connection.name, &tool_result);
            let response = DaemonResponse {
                ok: true,
                message: None,
                stdout: None,
                tool_result: Some(serde_json::to_value(&tool_result)?),
                version: None,
            };
            if timed_out {
                discard_entry(&runtime, entry);
                Ok((response, None))
            } else {
                Ok((response, Some(entry)))
            }
        }
        "execute" => {
            let command = request
                .command
                .ok_or_else(|| AppError::new("Missing command in execute request"))?;
            let remote_command =
                crate::utils::build_remote_exec(&command, request.directory.as_deref());
            let pty = resolve_pty(&connection, request.pty);
            let timeout = request.timeout.unwrap_or(30000);
            let stdout = match block_with_timeout(
                &runtime,
                timeout,
                execute_remote_command_with_session_async(
                    &entry.session,
                    &connection,
                    &remote_command,
                    pty,
                ),
            ) {
                Ok(stdout) => stdout,
                // Retry only when the session channel never opened: the
                // command is guaranteed not to have reached the remote side.
                // Failures after dispatch (PTY/exec request, output reading)
                // surface as-is — retrying could run a non-idempotent command
                // twice.
                Err(error) if error.is_exec_channel_open_failed() => {
                    let _ = block_with_timeout(&runtime, timeout, async {
                        entry
                            .session
                            .disconnect(Disconnect::ByApplication, "", "English")
                            .await
                            .map_err(|error| {
                                AppError::new(format!("Failed to disconnect session: {}", error))
                            })
                    });
                    let session = block_with_timeout(
                        &runtime,
                        timeout,
                        connect_russh(&configs, &connection, &host_key),
                    )?;
                    let stdout = block_with_timeout(
                        &runtime,
                        timeout,
                        execute_remote_command_with_session_async(
                            &session,
                            &connection,
                            &remote_command,
                            pty,
                        ),
                    )
                    .map_err(|retry_error| {
                        AppError::new(format!(
                            "Command failed after reconnect: {}; original error: {}",
                            error, retry_error
                        ))
                    })?;
                    entry.session = session;
                    stdout
                }
                Err(error) => return Err(error),
            };
            Ok((
                DaemonResponse {
                    ok: true,
                    message: None,
                    stdout: Some(stdout),
                    tool_result: None,
                    version: None,
                },
                Some(entry),
            ))
        }
        "upload" => {
            let local = request
                .local_path
                .ok_or_else(|| AppError::new("Missing localPath in upload request"))?;
            let remote = request
                .remote_path
                .ok_or_else(|| AppError::new("Missing remotePath in upload request"))?;
            let local_path = path_absolute_from(Path::new(&local), &request.cwd)?;
            crate::utils::ensure_local_path_allowed(&connection, &local_path)?;
            block_with_timeout(
                &runtime,
                DAEMON_TRANSFER_TIMEOUT_MS,
                upload_file_with_session_async(&entry.session, &connection, &local_path, &remote),
            )?;
            Ok((
                DaemonResponse {
                    ok: true,
                    message: None,
                    stdout: None,
                    tool_result: None,
                    version: None,
                },
                Some(entry),
            ))
        }
        "download" => {
            let local = request
                .local_path
                .ok_or_else(|| AppError::new("Missing localPath in download request"))?;
            let remote = request
                .remote_path
                .ok_or_else(|| AppError::new("Missing remotePath in download request"))?;
            let local_path = path_absolute_from(Path::new(&local), &request.cwd)?;
            crate::utils::ensure_local_path_allowed(&connection, &local_path)?;
            if let Some(parent) = local_path.parent() {
                fs::create_dir_all(parent)?;
            }
            block_with_timeout(
                &runtime,
                DAEMON_TRANSFER_TIMEOUT_MS,
                download_file_with_session_async(&entry.session, &connection, &remote, &local_path),
            )?;
            Ok((
                DaemonResponse {
                    ok: true,
                    message: None,
                    stdout: None,
                    tool_result: None,
                    version: None,
                },
                Some(entry),
            ))
        }
        _ => unreachable!("operation validated during prepare"),
    }
}

/// Returns a checked-out entry to the pool, refreshing its activity stamps.
/// If a concurrent request for the same key inserted a newer connection, the
/// displaced one is disconnected outside the lock.
fn put_back_entry(
    shared: &SharedDaemonState,
    key: String,
    mut entry: PoolEntry,
    ttl_ms: u64,
) {
    entry.last_used_at = Instant::now();
    entry.ttl_ms = ttl_ms;
    let replaced = {
        let mut guard = lock_daemon(shared);
        guard.last_activity_at = Instant::now();
        guard.state.connections.insert(key, entry)
    };
    if let Some(old) = replaced {
        let runtime = {
            let guard = lock_daemon(shared);
            Arc::clone(&guard.state.runtime)
        };
        discard_entry(&runtime, old);
    }
}

/// Drops a timed-out or displaced pool entry, disconnecting the session so
/// the remote side does not keep it half-open.
fn discard_entry(runtime: &tokio::runtime::Runtime, entry: PoolEntry) {
    let _ = block_with_timeout(runtime, 5_000, async {
        entry
            .session
            .disconnect(Disconnect::ByApplication, "", "English")
            .await
            .map_err(|error| {
                AppError::new(format!("Failed to disconnect session: {}", error))
            })
    });
}

fn reload_daemon_config_if_changed(config_path: &Path, state: &mut DaemonState) -> AppResult<()> {
    if state.config_snapshot.metadata_matches(config_path)? {
        return Ok(());
    }
    let current_snapshot = ConfigSnapshot::read(config_path)?;
    if current_snapshot.hash == state.config_snapshot.hash {
        state.config_snapshot = current_snapshot;
        return Ok(());
    }
    let configs = load_config(config_path)?;
    state.config_snapshot = current_snapshot;
    state.configs = configs;
    state.connections.clear();
    Ok(())
}

fn build_connection_key(
    config_path: &Path,
    configs: &[Connection],
    connection: &Connection,
) -> String {
    let auth = if let Some(private_key) = &connection.private_key {
        format!(
            "privateKey:{}:{}",
            private_key,
            sensitive_hash(connection.passphrase.as_deref().unwrap_or(""))
        )
    } else {
        format!(
            "password:{}",
            sensitive_hash(connection.password.as_deref().unwrap_or(""))
        )
    };
    let jump = connection
        .jump_host
        .as_deref()
        .and_then(|name| find_connection(configs, name).ok())
        .map(connection_fingerprint)
        .unwrap_or_else(|| "no-jump".to_string());
    let raw = format!(
        "{}|{}|{}|{}|{}|{:?}|{:?}|{}|{}",
        path_absolute(config_path)
            .unwrap_or_else(|_| canonical_or_absolute(config_path.to_path_buf()))
            .display(),
        connection.name,
        connection.host,
        connection.port,
        connection.username,
        connection.socks_proxy,
        connection.jump_host,
        jump,
        auth
    );
    let mut hasher = Sha256::new();
    hasher.update(raw.as_bytes());
    format!("{:x}", hasher.finalize())
}

fn connection_fingerprint(connection: &Connection) -> String {
    let auth = if let Some(private_key) = &connection.private_key {
        format!(
            "privateKey:{}:{}",
            private_key,
            sensitive_hash(connection.passphrase.as_deref().unwrap_or(""))
        )
    } else {
        format!(
            "password:{}",
            sensitive_hash(connection.password.as_deref().unwrap_or(""))
        )
    };
    format!(
        "{}|{}|{}|{}|{:?}|{}",
        connection.name,
        connection.host,
        connection.port,
        connection.username,
        connection.socks_proxy,
        auth
    )
}

fn sensitive_hash(value: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(value.as_bytes());
    format!("{:x}", hasher.finalize())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn daemon_response_frame_round_trips_large_stdout() {
        let response = DaemonResponse {
            ok: true,
            message: None,
            stdout: Some("A".repeat(200_000)),
            tool_result: None,
            version: None,
        };
        let mut bytes = Vec::new();
        write_daemon_response(&mut bytes, &response).unwrap();
        let parsed = read_daemon_response(&mut bytes.as_slice()).unwrap();
        assert_eq!(parsed.stdout.as_deref(), response.stdout.as_deref());
    }

    #[test]
    fn daemon_response_write_stamps_protocol_version() {
        let response = DaemonResponse {
            ok: true,
            message: None,
            stdout: None,
            tool_result: None,
            version: None,
        };
        let mut bytes = Vec::new();
        write_daemon_response(&mut bytes, &response).unwrap();
        let parsed = read_daemon_response(&mut bytes.as_slice()).unwrap();
        assert_eq!(parsed.version.as_deref(), Some(env!("CARGO_PKG_VERSION")));
    }

    #[test]
    fn ping_version_check_rejects_missing_and_foreign_versions() {
        // Missing version (older daemon) reads as empty and must not match.
        let legacy = DaemonResponse {
            ok: true,
            message: None,
            stdout: None,
            tool_result: None,
            version: None,
        };
        let body = serde_json::to_vec(&legacy).unwrap();
        let parsed: DaemonResponse = serde_json::from_slice(&body).unwrap();
        let reported = parsed.version.unwrap_or_default();
        assert_eq!(reported, "");
        assert_ne!(reported, env!("CARGO_PKG_VERSION"));
        // A foreign version string must not match either.
        let foreign = "9.9.9-other".to_string();
        assert_ne!(foreign, env!("CARGO_PKG_VERSION"));
    }

    #[test]
    fn transfer_timeout_is_independent_of_the_exec_default() {
        // Transfers must not borrow the 30 s exec default (P-1).
        assert_ne!(DAEMON_TRANSFER_TIMEOUT_MS, 30_000);
        assert!(DAEMON_TRANSFER_TIMEOUT_MS >= DAEMON_REQUEST_TIMEOUT_MS);
    }

    #[cfg(unix)]
    #[test]
    fn per_key_guard_serializes_same_key_and_cleans_registry() {
        let dir = tempdir().unwrap();
        let config_path = dir.path().join("config.json");
        std::fs::write(
            &config_path,
            r#"[{"name":"devs","host":"127.0.0.1","username":"root","password":"p"}]"#,
        )
        .unwrap();
        let shared: SharedDaemonState = Arc::new(Mutex::new(DaemonShared {
            state: DaemonState::new(&config_path).unwrap(),
            last_activity_at: Instant::now(),
            stop_requested: false,
            per_key_guards: HashMap::new(),
        }));
        let guard = acquire_key_guard(&shared, "conn-a");
        assert_eq!(lock_daemon(&shared).per_key_guards.len(), 1);
        // A second acquire for the same key blocks until the first releases;
        // it must not create a second registry entry or proceed early.
        let worker_shared = Arc::clone(&shared);
        let (proceed_tx, proceed_rx) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            let inner = acquire_key_guard(&worker_shared, "conn-a");
            proceed_tx.send(()).unwrap();
            release_key_guard(&worker_shared, "conn-a", inner);
        });
        assert!(proceed_rx.recv_timeout(Duration::from_millis(150)).is_err());
        release_key_guard(&shared, "conn-a", guard);
        proceed_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("second holder should proceed after the first releases");
        worker.join().unwrap();
        // Releasing the last guard removes the registry entry entirely.
        assert!(lock_daemon(&shared).per_key_guards.is_empty());
    }

    #[test]
    fn daemon_start_lock_serializes_concurrent_starters() {
        let dir = tempdir().unwrap();
        let socket_path = dir.path().join("daemon.sock");
        let first_lock = DaemonStartLock::acquire(&socket_path).unwrap();
        let (sender, receiver) = std::sync::mpsc::channel();

        let worker = std::thread::spawn(move || {
            let _second_lock = DaemonStartLock::acquire(&socket_path).unwrap();
            sender.send(()).unwrap();
        });

        assert!(receiver.recv_timeout(Duration::from_millis(100)).is_err());
        drop(first_lock);
        receiver.recv_timeout(Duration::from_secs(1)).unwrap();
        worker.join().unwrap();
    }
}
