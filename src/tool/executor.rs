use std::time::Instant;

use russh::Disconnect;
use russh_sftp::client::SftpSession;
use serde_json::{json, Value};

use crate::config::Connection;
use crate::known_hosts::HostKeyContext;
use crate::ssh::{self, ExecOutcome, RusshClient};
use crate::tool::context::ToolContext;
use crate::tool::definition::find_tool;
use crate::tool::error::{ErrorCode, ToolError};
use crate::tool::policy::ToolPolicy;
use crate::tool::result::ToolResult;
use crate::transfer::upload_bytes_with_sftp_async;
use crate::utils::{shell_remote_path, shell_single_quote};

type Session = russh::client::Handle<RusshClient>;

/// Single dispatcher for every built-in remote tool. All tools execute over
/// the same SSH connection primitives; file tools use SFTP, shell-backed tools
/// use the structured exec primitive. Never returns `Err`: failures are
/// carried in [`ToolResult::error`] so callers always get the full envelope.
pub async fn execute_tool(
    configs: &[Connection],
    connection: &Connection,
    host_key: &HostKeyContext,
    tool: &str,
    args: &Value,
    ctx: &ToolContext,
) -> ToolResult {
    let started = Instant::now();

    if find_tool(tool).is_none() {
        return ToolResult::fail(
            tool,
            ToolError::new(ErrorCode::NotFound, format!("unknown tool: {tool}")),
        );
    }
    if let Err(error) = ToolPolicy::check_invocation(connection, tool, args) {
        return ToolResult::fail(tool, error);
    }
    if ctx.dry_run {
        return ToolResult::ok(tool).with_data(json!({
            "dryRun": true,
            "tool": tool,
            "connection": connection.name,
            "args": args,
        }));
    }

    let result = match tool {
        "exec" => exec_tool(configs, connection, host_key, args, ctx).await,
        "read_file" => read_file_tool(configs, connection, host_key, args, ctx).await,
        "write_file" => write_file_tool(configs, connection, host_key, args, ctx).await,
        "list_dir" => list_dir_tool(configs, connection, host_key, args, ctx).await,
        "stat" => stat_tool(configs, connection, host_key, args, ctx).await,
        "remove" => remove_tool(configs, connection, host_key, args, ctx).await,
        "grep" => grep_tool(configs, connection, host_key, args, ctx).await,
        "glob" => glob_tool(configs, connection, host_key, args, ctx).await,
        other => ToolResult::fail(
            other,
            ToolError::new(ErrorCode::NotFound, format!("unknown tool: {other}")),
        ),
    };

    result.with_duration(started.elapsed().as_millis() as u64)
}

async fn exec_tool(
    configs: &[Connection],
    connection: &Connection,
    host_key: &HostKeyContext,
    args: &Value,
    ctx: &ToolContext,
) -> ToolResult {
    let command = match req_str(args, "command") {
        Ok(value) => value,
        Err(error) => return ToolResult::fail("exec", error),
    };
    let remote_command = match opt_str(args, "directory") {
        Some(directory) => format!("cd -- {} && {}", shell_single_quote(&directory), command),
        None => command,
    };
    let pty = opt_bool(args, "pty").unwrap_or_else(|| connection.pty.unwrap_or(false));
    run_shell_tool(
        configs,
        connection,
        host_key,
        "exec",
        &remote_command,
        pty,
        ctx,
    )
    .await
}

async fn grep_tool(
    configs: &[Connection],
    connection: &Connection,
    host_key: &HostKeyContext,
    args: &Value,
    ctx: &ToolContext,
) -> ToolResult {
    let pattern = match req_str(args, "pattern") {
        Ok(value) => value,
        Err(error) => return ToolResult::fail("grep", error),
    };
    let path = opt_str(args, "path").unwrap_or_else(|| ".".to_string());
    let include = opt_str(args, "glob")
        .map(|glob| format!(" --include={}", shell_single_quote(&glob)))
        .unwrap_or_default();
    let command = format!(
        "grep -rn{} -- {} {}",
        include,
        shell_single_quote(&pattern),
        shell_remote_path(&path)
    );
    run_shell_tool(configs, connection, host_key, "grep", &command, false, ctx).await
}

async fn glob_tool(
    configs: &[Connection],
    connection: &Connection,
    host_key: &HostKeyContext,
    args: &Value,
    ctx: &ToolContext,
) -> ToolResult {
    let pattern = match req_str(args, "pattern") {
        Ok(value) => value,
        Err(error) => return ToolResult::fail("glob", error),
    };
    let path = opt_str(args, "path").unwrap_or_else(|| ".".to_string());
    let command = format!(
        "find {} -name {}",
        shell_remote_path(&path),
        shell_single_quote(&pattern)
    );
    run_shell_tool(configs, connection, host_key, "glob", &command, false, ctx).await
}

async fn read_file_tool(
    configs: &[Connection],
    connection: &Connection,
    host_key: &HostKeyContext,
    args: &Value,
    ctx: &ToolContext,
) -> ToolResult {
    let path = match req_str(args, "path") {
        Ok(value) => value,
        Err(error) => return ToolResult::fail("read_file", error),
    };
    let max_bytes = opt_usize(args, "max_bytes")
        .filter(|value| *value > 0)
        .unwrap_or(ctx.max_output_bytes);

    let (session, sftp) = match open_sftp(configs, connection, host_key).await {
        Ok(pair) => pair,
        Err(error) => return ToolResult::fail("read_file", error),
    };
    let read = sftp.read(path.clone()).await;
    let _ = sftp.close().await;
    let _ = session.disconnect(Disconnect::ByApplication, "", "English").await;

    match read {
        Ok(bytes) => {
            let total = bytes.len();
            let truncated = max_bytes > 0 && total > max_bytes;
            let slice = if truncated { &bytes[..max_bytes] } else { &bytes[..] };
            let content = String::from_utf8_lossy(slice).to_string();
            ToolResult::ok("read_file")
                .with_data(json!({
                    "path": path,
                    "bytes": total,
                    "truncated": truncated,
                    "content": content,
                }))
                .with_truncated(truncated)
        }
        Err(error) => ToolResult::fail(
            "read_file",
            ToolError::new(ErrorCode::NotFound, format!("failed to read {path}: {error}")),
        ),
    }
}

async fn write_file_tool(
    configs: &[Connection],
    connection: &Connection,
    host_key: &HostKeyContext,
    args: &Value,
    _ctx: &ToolContext,
) -> ToolResult {
    let path = match req_str(args, "path") {
        Ok(value) => value,
        Err(error) => return ToolResult::fail("write_file", error),
    };
    let content = match get_str_allow_empty(args, "content") {
        Ok(value) => value,
        Err(error) => return ToolResult::fail("write_file", error),
    };
    let create_dirs = opt_bool(args, "create_dirs").unwrap_or(false);

    let (session, sftp) = match open_sftp(configs, connection, host_key).await {
        Ok(pair) => pair,
        Err(error) => return ToolResult::fail("write_file", error),
    };
    if create_dirs {
        ensure_remote_dirs(&sftp, &path).await;
    }
    let written = upload_bytes_with_sftp_async(&sftp, content.as_bytes(), &path).await;
    let _ = sftp.close().await;
    let _ = session.disconnect(Disconnect::ByApplication, "", "English").await;

    match written {
        Ok(()) => ToolResult::ok("write_file").with_data(json!({
            "path": path,
            "bytes": content.len(),
        })),
        Err(error) => ToolResult::fail(
            "write_file",
            ToolError::new(ErrorCode::IoError, format!("failed to write {path}: {error}")),
        ),
    }
}

async fn list_dir_tool(
    configs: &[Connection],
    connection: &Connection,
    host_key: &HostKeyContext,
    args: &Value,
    ctx: &ToolContext,
) -> ToolResult {
    let path = match req_str(args, "path") {
        Ok(value) => value,
        Err(error) => return ToolResult::fail("list_dir", error),
    };
    let recursive = opt_bool(args, "recursive").unwrap_or(false);
    if recursive {
        let command = format!("find {} -mindepth 1", shell_remote_path(&path));
        return run_shell_tool(configs, connection, host_key, "list_dir", &command, false, ctx)
            .await;
    }

    let (session, sftp) = match open_sftp(configs, connection, host_key).await {
        Ok(pair) => pair,
        Err(error) => return ToolResult::fail("list_dir", error),
    };
    let read = sftp.read_dir(path.clone()).await;
    let _ = sftp.close().await;
    let _ = session.disconnect(Disconnect::ByApplication, "", "English").await;

    match read {
        Ok(entries) => {
            let mut items = Vec::new();
            for entry in entries {
                let metadata = entry.metadata();
                let file_type = entry.file_type();
                let kind = if file_type.is_dir() {
                    "dir"
                } else if file_type.is_file() {
                    "file"
                } else if file_type.is_symlink() {
                    "symlink"
                } else {
                    "other"
                };
                items.push(json!({
                    "name": entry.file_name(),
                    "path": entry.path(),
                    "type": kind,
                    "size": metadata.size,
                }));
            }
            ToolResult::ok("list_dir").with_data(json!({
                "path": path,
                "entries": items,
            }))
        }
        Err(error) => ToolResult::fail(
            "list_dir",
            ToolError::new(ErrorCode::NotFound, format!("failed to list {path}: {error}")),
        ),
    }
}

async fn stat_tool(
    configs: &[Connection],
    connection: &Connection,
    host_key: &HostKeyContext,
    args: &Value,
    ctx: &ToolContext,
) -> ToolResult {
    let _ = ctx;
    let path = match req_str(args, "path") {
        Ok(value) => value,
        Err(error) => return ToolResult::fail("stat", error),
    };
    let (session, sftp) = match open_sftp(configs, connection, host_key).await {
        Ok(pair) => pair,
        Err(error) => return ToolResult::fail("stat", error),
    };
    let metadata = sftp.metadata(path.clone()).await;
    let _ = sftp.close().await;
    let _ = session.disconnect(Disconnect::ByApplication, "", "English").await;

    match metadata {
        Ok(attributes) => ToolResult::ok("stat").with_data(json!({
            "path": path,
            "size": attributes.size,
            "isDir": attributes.is_dir(),
            "isFile": attributes.file_type().is_file(),
            "permissions": attributes.permissions,
        })),
        Err(error) => ToolResult::fail(
            "stat",
            ToolError::new(ErrorCode::NotFound, format!("failed to stat {path}: {error}")),
        ),
    }
}

async fn remove_tool(
    configs: &[Connection],
    connection: &Connection,
    host_key: &HostKeyContext,
    args: &Value,
    ctx: &ToolContext,
) -> ToolResult {
    let path = match req_str(args, "path") {
        Ok(value) => value,
        Err(error) => return ToolResult::fail("remove", error),
    };
    let recursive = opt_bool(args, "recursive").unwrap_or(false);
    if recursive {
        let command = format!("rm -rf -- {}", shell_remote_path(&path));
        return run_shell_tool(configs, connection, host_key, "remove", &command, false, ctx).await;
    }

    let (session, sftp) = match open_sftp(configs, connection, host_key).await {
        Ok(pair) => pair,
        Err(error) => return ToolResult::fail("remove", error),
    };
    let removed = match sftp.remove_file(path.clone()).await {
        Ok(()) => Ok(()),
        Err(_) => sftp.remove_dir(path.clone()).await,
    };
    let _ = sftp.close().await;
    let _ = session.disconnect(Disconnect::ByApplication, "", "English").await;

    match removed {
        Ok(()) => ToolResult::ok("remove").with_data(json!({ "path": path, "removed": true })),
        Err(error) => ToolResult::fail(
            "remove",
            ToolError::new(ErrorCode::IoError, format!("failed to remove {path}: {error}")),
        ),
    }
}

async fn run_shell_tool(
    configs: &[Connection],
    connection: &Connection,
    host_key: &HostKeyContext,
    tool_name: &str,
    command: &str,
    pty: bool,
    ctx: &ToolContext,
) -> ToolResult {
    if let Err(error) = ToolPolicy::check_command(connection, command) {
        return ToolResult::fail(tool_name, error);
    }
    let session = match ssh::connect_russh(configs, connection, host_key).await {
        Ok(session) => session,
        Err(error) => return ToolResult::fail(tool_name, map_connect_error(error.to_string())),
    };
    let outcome = ssh::exec_capture(&session, connection, command, pty, ctx.max_output_bytes).await;
    let _ = session.disconnect(Disconnect::ByApplication, "", "English").await;
    match outcome {
        Ok(outcome) => from_outcome(tool_name, outcome),
        Err(error) => ToolResult::fail(
            tool_name,
            ToolError::new(ErrorCode::IoError, error.to_string()),
        ),
    }
}

async fn open_sftp(
    configs: &[Connection],
    connection: &Connection,
    host_key: &HostKeyContext,
) -> Result<(Session, SftpSession), ToolError> {
    let session = ssh::connect_russh(configs, connection, host_key)
        .await
        .map_err(|error| map_connect_error(error.to_string()))?;
    let sftp = ssh::open_sftp_session(&session, connection)
        .await
        .map_err(|error| ToolError::new(ErrorCode::IoError, error.to_string()))?;
    Ok((session, sftp))
}

async fn ensure_remote_dirs(sftp: &SftpSession, target: &str) {
    let normalized = crate::utils::sftp_path(target);
    let Some((parent, _)) = normalized.rsplit_once('/') else {
        return;
    };
    let mut current = String::new();
    for segment in parent.split('/') {
        if segment.is_empty() {
            if current.is_empty() {
                current.push('/');
            }
            continue;
        }
        if current.is_empty() || current == "/" {
            current.push_str(segment);
        } else {
            current.push('/');
            current.push_str(segment);
        }
        let _ = sftp.create_dir(current.clone()).await;
    }
}

fn from_outcome(tool_name: &str, outcome: ExecOutcome) -> ToolResult {
    let mut result = ToolResult::ok(tool_name)
        .with_exit_code(outcome.exit_code)
        .with_stdout(outcome.stdout)
        .with_stderr(outcome.stderr)
        .with_truncated(outcome.truncated)
        .with_duration(outcome.duration_ms);
    if outcome.exit_code != 0 {
        result.success = false;
        result.error = Some(
            ToolError::new(
                ErrorCode::NonZeroExit,
                format!("command exited with code {}", outcome.exit_code),
            )
            .retryable(false),
        );
    }
    result
}

fn map_connect_error(message: String) -> ToolError {
    let lowered = message.to_lowercase();
    let code = if lowered.contains("host key")
        || lowered.contains("known_hosts")
        || lowered.contains("fingerprint")
    {
        ErrorCode::HostKeyMismatch
    } else if lowered.contains("auth") {
        ErrorCode::AuthFailed
    } else {
        ErrorCode::ConnectFailed
    };
    ToolError::new(code, message)
}

fn req_str(args: &Value, key: &str) -> Result<String, ToolError> {
    match args.get(key).and_then(Value::as_str) {
        Some(value) if !value.is_empty() => Ok(value.to_string()),
        Some(_) => Err(ToolError::param(format!("'{key}' must not be empty"))),
        None => Err(ToolError::param(format!("missing required parameter '{key}'"))),
    }
}

fn get_str_allow_empty(args: &Value, key: &str) -> Result<String, ToolError> {
    match args.get(key).and_then(Value::as_str) {
        Some(value) => Ok(value.to_string()),
        None => Err(ToolError::param(format!("missing required parameter '{key}'"))),
    }
}

fn opt_str(args: &Value, key: &str) -> Option<String> {
    args.get(key)
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

fn opt_bool(args: &Value, key: &str) -> Option<bool> {
    args.get(key).and_then(Value::as_bool)
}

fn opt_usize(args: &Value, key: &str) -> Option<usize> {
    args.get(key)
        .and_then(Value::as_u64)
        .map(|value| value as usize)
}
