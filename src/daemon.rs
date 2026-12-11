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
use std::time::{Duration, Instant};

const DEFAULT_CACHE_TTL_MS: u64 = 180_000;
const DAEMON_START_TIMEOUT_MS: u64 = 3_000;
const DAEMON_REQUEST_TIMEOUT_MS: u64 = 86_400_000;
const DAEMON_RESPONSE_LENGTH_BYTES: usize = 8;

#[derive(Debug, Deserialize)]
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

#[derive(Debug, Serialize, Deserialize)]
pub struct DaemonResponse {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stdout: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_result: Option<serde_json::Value>,
}

pub(crate) struct PoolEntry {
    session: russh::client::Handle<RusshClient>,
    last_used_at: Instant,
    ttl_ms: u64,
}

pub struct DaemonState {
    pub runtime: tokio::runtime::Runtime,
    pub config_snapshot: ConfigSnapshot,
    pub configs: Vec<Connection>,
    pub connections: HashMap<String, PoolEntry>,
}

impl DaemonState {
    pub fn new(config_path: &Path) -> AppResult<Self> {
        Ok(Self {
            runtime: tokio::runtime::Runtime::new().map_err(|error| {
                AppError::new(format!("Failed to create tokio runtime: {}", error))
            })?,
            config_snapshot: ConfigSnapshot::read(config_path)?,
            configs: load_config(config_path)?,
            connections: HashMap::new(),
        })
    }

    pub fn run_with_timeout<T, F>(&self, timeout_ms: u64, future: F) -> AppResult<T>
    where
        F: std::future::Future<Output = AppResult<T>>,
    {
        block_with_timeout(&self.runtime, timeout_ms, future)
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
    if matches_empty_daemon_response(&response) {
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

fn matches_empty_daemon_response(response: &AppResult<DaemonResponse>) -> bool {
    matches!(response, Err(error) if error.to_string() == "Daemon connection closed unexpectedly")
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
    matches!(read_line_from_socket(&mut stream), Ok(line) if !line.is_empty())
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
            let line = read_line_from_socket(&mut stream)?;
            if line.is_empty() {
                Err(AppError::new("Daemon ping returned an empty response"))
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
            return Err(AppError::new("Daemon connection closed unexpectedly"));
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
    let body = serde_json::to_vec(response)?;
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
    let mut state = DaemonState::new(&bound_config_path)?;
    let mut last_activity_at = Instant::now();
    loop {
        let wait_ms = next_daemon_wait_ms(&state.connections, last_activity_at);
        listener.set_nonblocking(true)?;
        match listener.accept() {
            Ok((mut stream, _)) => {
                stream.set_nonblocking(false)?;
                last_activity_at = Instant::now();
                let response =
                    match handle_daemon_stream(&mut stream, &bound_config_path, &mut state) {
                        Ok(response) => response,
                        Err(error) => DaemonResponse {
                            ok: false,
                            message: Some(error.to_string()),
                            stdout: None,
                            tool_result: None,
                        },
                    };
                let should_stop = response.stdout.as_deref() == Some("stop");
                write_daemon_response(&mut stream, &response)?;
                if should_stop {
                    break;
                }
                expire_connections(&mut state.connections);
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(wait_ms.min(100)));
                expire_connections(&mut state.connections);
                if state.connections.is_empty()
                    && last_activity_at.elapsed() >= Duration::from_millis(DEFAULT_CACHE_TTL_MS)
                {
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
    let mut state = DaemonState::new(&bound_config_path)?;
    let mut last_activity_at = Instant::now();
    loop {
        match listener.accept() {
            Ok(mut stream) => {
                last_activity_at = Instant::now();
                let response =
                    match handle_daemon_stream(&mut stream, &bound_config_path, &mut state) {
                        Ok(response) => response,
                        Err(error) => DaemonResponse {
                            ok: false,
                            message: Some(error.to_string()),
                            stdout: None,
                            tool_result: None,
                        },
                    };
                let should_stop = response.stdout.as_deref() == Some("stop");
                write_daemon_response(&mut stream, &response)?;
                if should_stop {
                    break;
                }
                expire_connections(&mut state.connections);
            }
            Err(error) => return Err(AppError::new(error.to_string())),
        }
        if state.connections.is_empty()
            && last_activity_at.elapsed() >= Duration::from_millis(DEFAULT_CACHE_TTL_MS)
        {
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

fn handle_daemon_stream<S: Read + Write>(
    stream: &mut S,
    bound_config_path: &Path,
    state: &mut DaemonState,
) -> AppResult<DaemonResponse> {
    let line = read_line_from_socket(stream)?;
    let raw_value: serde_json::Value = serde_json::from_str(&line)?;
    if raw_value.get("operation").and_then(|item| item.as_str()) == Some("ping") {
        return Ok(DaemonResponse {
            ok: true,
            message: None,
            stdout: None,
            tool_result: None,
        });
    }
    if raw_value.get("operation").and_then(|item| item.as_str()) == Some("stop") {
        return Ok(DaemonResponse {
            ok: true,
            message: None,
            stdout: Some("stop".to_string()),
            tool_result: None,
        });
    }
    let request: DaemonRequest = serde_json::from_value(raw_value)?;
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
    let host_key =
        crate::known_hosts::HostKeyContext::for_connection(bound_config_path, &connection, insecure)?;
    if !state.connections.contains_key(&key) {
        let session = state.run_with_timeout(
            request.timeout.unwrap_or(30000),
            connect_russh(&state.configs, &connection, &host_key),
        )?;
        state.connections.insert(
            key.clone(),
            PoolEntry {
                session,
                last_used_at: Instant::now(),
                ttl_ms,
            },
        );
    }
    let mut entry = state
        .connections
        .remove(&key)
        .ok_or_else(|| AppError::new("Connection pool entry disappeared"))?;
    entry.ttl_ms = ttl_ms;
    entry.last_used_at = Instant::now();
    if request.operation == "tool" {
        let tool = request.tool.clone().ok_or_else(|| AppError::new("Missing tool in tool request"))?;
        let args = request.args.clone().unwrap_or(serde_json::Value::Object(Default::default()));
        let timeout_ms = request.timeout.unwrap_or(30000);
        let mut ctx = crate::tool::context::ToolContext::new();
        if request.dry_run.unwrap_or(false) {
            ctx = ctx.with_dry_run(true);
        }
        if let Some(budget) = request.max_output_bytes.filter(|value| *value > 0) {
            ctx = ctx.with_max_output_bytes(budget);
        }
        if ctx.dry_run {
            let dry_result = match state.run_with_timeout(timeout_ms, async { Ok::<_, AppError>(crate::tool::executor::execute_tool_with_session(&entry.session, &connection, &tool, &args, &ctx).await) }) {
                Ok(result) => result,
                Err(error) => crate::tool::result::ToolResult::fail(&tool, crate::tool::error::ToolError::new(crate::tool::error::ErrorCode::Timeout, error.to_string())),
            };
            crate::tool::result::log_tool_audit(&tool, &connection.name, &dry_result);
            let value = serde_json::to_value(&dry_result)?;
            entry.last_used_at = Instant::now();
            state.connections.insert(key, entry);
            return Ok(DaemonResponse { ok: true, message: None, stdout: None, tool_result: Some(value) });
        }
        let tool_result = match state.run_with_timeout(timeout_ms, async { Ok::<_, AppError>(crate::tool::executor::execute_tool_with_session(&entry.session, &connection, &tool, &args, &ctx).await) }) {
            Ok(result) => result,
            Err(error) => crate::tool::result::ToolResult::fail(&tool, crate::tool::error::ToolError::new(crate::tool::error::ErrorCode::Timeout, error.to_string())),
        };
        let timed_out = tool_result.error.as_ref().is_some_and(|item| item.code == crate::tool::error::ErrorCode::Timeout);
        crate::tool::result::log_tool_audit(&tool, &connection.name, &tool_result);
        if timed_out {
            let _ = state.run_with_timeout(5000, async {
                entry.session.disconnect(Disconnect::ByApplication, "", "English").await.map_err(|error| AppError::new(format!("Failed to disconnect timed out session: {error}")))
            });
            return Ok(DaemonResponse { ok: true, message: None, stdout: None, tool_result: Some(serde_json::to_value(&tool_result)?) });
        }
        let value = serde_json::to_value(&tool_result)?;
        entry.last_used_at = Instant::now();
        state.connections.insert(key, entry);
        return Ok(DaemonResponse { ok: true, message: None, stdout: None, tool_result: Some(value) });
    }
    let result = match request.operation.as_str() {
        "execute" => {
            let command = request
                .command
                .ok_or_else(|| AppError::new("Missing command in execute request"))?;
            let remote_command =
                crate::utils::build_remote_exec(&command, request.directory.as_deref());
            let pty = resolve_pty(&connection, request.pty);
            let stdout_result = state.run_with_timeout(
                request.timeout.unwrap_or(30000),
                execute_remote_command_with_session_async(
                    &entry.session,
                    &connection,
                    &remote_command,
                    pty,
                ),
            );
            let stdout = match stdout_result {
                Ok(stdout) => stdout,
                Err(error) => {
                    let _ = state.run_with_timeout(request.timeout.unwrap_or(30000), async {
                        entry
                            .session
                            .disconnect(Disconnect::ByApplication, "", "English")
                            .await
                            .map_err(|error| {
                                AppError::new(format!("Failed to disconnect session: {}", error))
                            })
                    });
                    let session = state.run_with_timeout(
                        request.timeout.unwrap_or(30000),
                        connect_russh(&state.configs, &connection, &host_key),
                    )?;
                    let stdout = state
                        .run_with_timeout(
                            request.timeout.unwrap_or(30000),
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
            };
            DaemonResponse {
                ok: true,
                message: None,
                stdout: Some(stdout),
                tool_result: None,
            }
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
            state.runtime.block_on(upload_file_with_session_async(
                &entry.session,
                &connection,
                &local_path,
                &remote,
            ))?;
            DaemonResponse {
                ok: true,
                message: None,
                stdout: None,
                tool_result: None,
            }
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
            state.run_with_timeout(
                request.timeout.unwrap_or(30000),
                download_file_with_session_async(&entry.session, &connection, &remote, &local_path),
            )?;
            DaemonResponse {
                ok: true,
                message: None,
                stdout: None,
                tool_result: None,
            }
        }
        _ => {
            return Err(AppError::new(format!(
                "Unsupported daemon operation: {}",
                request.operation
            )))
        }
    };
    entry.last_used_at = Instant::now();
    state.connections.insert(key, entry);
    Ok(result)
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
        };
        let mut bytes = Vec::new();
        write_daemon_response(&mut bytes, &response).unwrap();
        let parsed = read_daemon_response(&mut bytes.as_slice()).unwrap();
        assert_eq!(parsed.stdout.as_deref(), response.stdout.as_deref());
    }

    #[cfg(unix)]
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
