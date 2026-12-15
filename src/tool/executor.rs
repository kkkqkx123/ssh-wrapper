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
    if ctx.dry_run && tool != "apply_patch" {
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
        "upload" => upload_tool(configs, connection, host_key, args, ctx).await,
        "download" => download_tool(configs, connection, host_key, args, ctx).await,
        "apply_patch" => apply_patch_tool(configs, connection, host_key, args, ctx).await,
        other => ToolResult::fail(
            other,
            ToolError::new(ErrorCode::NotFound, format!("unknown tool: {other}")),
        ),
    };

    result.with_duration(started.elapsed().as_millis() as u64)
}

/// Session-reusing variant for the daemon pool: runs the same dispatcher
/// without opening a new SSH connection. File tools open short-lived SFTP
/// channels on the pooled session; shell tools reuse the session directly.
pub async fn execute_tool_with_session(
    session: &Session,
    connection: &Connection,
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
    if ctx.dry_run && tool != "apply_patch" {
        return ToolResult::ok(tool)
            .with_data(json!({
                "dryRun": true,
                "tool": tool,
                "connection": connection.name,
                "args": args,
            }))
            .with_duration(started.elapsed().as_millis() as u64);
    }
    let result = match tool {
        "exec" => {
            let command = match build_exec_command(args) {
                Ok(value) => value,
                Err(error) => return ToolResult::fail(tool, error).with_duration(started.elapsed().as_millis() as u64),
            };
            run_shell_on_session(session, connection, tool, &command, build_exec_pty(args, connection), ctx).await
        }
        "grep" => {
            let command = match build_grep_command(args) {
                Ok(value) => value,
                Err(error) => return ToolResult::fail(tool, error).with_duration(started.elapsed().as_millis() as u64),
            };
            run_shell_on_session(session, connection, tool, &command, false, ctx).await
        }
        "glob" => {
            let command = match build_glob_command(args) {
                Ok(value) => value,
                Err(error) => return ToolResult::fail(tool, error).with_duration(started.elapsed().as_millis() as u64),
            };
            run_shell_on_session(session, connection, tool, &command, false, ctx).await
        }
        "remove" if opt_bool(args, "recursive").unwrap_or(false) => {
            let path = match req_str(args, "path") {
                Ok(value) => value,
                Err(error) => return ToolResult::fail(tool, error).with_duration(started.elapsed().as_millis() as u64),
            };
            run_shell_on_session(session, connection, tool, &format!("rm -rf -- {}", shell_remote_path(&path)), false, ctx).await
        }
        "list_dir" if opt_bool(args, "recursive").unwrap_or(false) => {
            let path = opt_str(args, "path").unwrap_or_else(|| ".".to_string());
            run_shell_on_session(session, connection, tool, &format!("find {} -mindepth 1", shell_remote_path(&path)), false, ctx).await
        }
        "read_file" => read_file_on_session(session, connection, args, ctx).await,
        "write_file" => write_file_on_session(session, connection, args).await,
        "list_dir" => list_dir_on_session(session, connection, args).await,
        "stat" => stat_on_session(session, connection, args).await,
        "remove" => remove_on_session(session, connection, args).await,
        "upload" => upload_on_session(session, connection, args).await,
        "download" => download_on_session(session, connection, args).await,
        "apply_patch" => apply_patch_on_session(session, connection, args, ctx).await,
        other => ToolResult::fail(
            other,
            ToolError::new(ErrorCode::NotFound, format!("unknown tool: {other}")),
        ),
    };
    result.with_duration(started.elapsed().as_millis() as u64)
}

fn build_exec_command(args: &Value) -> Result<String, ToolError> {
    let command = req_str(args, "command")?;
    Ok(crate::utils::build_remote_exec(&command, opt_str(args, "directory").as_deref()))
}

fn build_exec_pty(args: &Value, connection: &Connection) -> bool {
    opt_bool(args, "pty").unwrap_or_else(|| connection.pty.unwrap_or(false))
}

fn build_grep_command(args: &Value) -> Result<String, ToolError> {
    let pattern = req_str(args, "pattern")?;
    let path = opt_str(args, "path").unwrap_or_else(|| ".".to_string());
    let include = opt_str(args, "glob")
        .map(|glob| format!(" --include={}", shell_single_quote(&glob)))
        .unwrap_or_default();
    Ok(format!(
        "grep -rn{} -- {} {}",
        include,
        shell_single_quote(&pattern),
        shell_remote_path(&path)
    ))
}

fn build_glob_command(args: &Value) -> Result<String, ToolError> {
    let pattern = req_str(args, "pattern")?;
    let path = opt_str(args, "path").unwrap_or_else(|| ".".to_string());
    Ok(format!(
        "find {} -name {}",
        shell_remote_path(&path),
        shell_single_quote(&pattern)
    ))
}

async fn run_shell_on_session(
    session: &Session,
    connection: &Connection,
    tool_name: &str,
    command: &str,
    pty: bool,
    ctx: &ToolContext,
) -> ToolResult {
    if let Err(error) = ToolPolicy::check_command(connection, command) {
        return ToolResult::fail(tool_name, error);
    }
    match ssh::exec_capture(session, connection, command, pty, ctx.max_output_bytes).await {
        Ok(outcome) => from_outcome(tool_name, outcome),
        Err(error) => ToolResult::fail(
            tool_name,
            ToolError::new(ErrorCode::IoError, error.to_string()),
        ),
    }
}

async fn read_file_on_session(session: &Session, connection: &Connection, args: &Value, ctx: &ToolContext) -> ToolResult {
    let path = match req_str(args, "path") {
        Ok(value) => value,
        Err(error) => return ToolResult::fail("read_file", error),
    };
    let max_bytes = opt_usize(args, "max_bytes")
        .filter(|value| *value > 0)
        .unwrap_or(ctx.max_output_bytes);
    let sftp = match ssh::open_sftp_session(session, connection).await {
        Ok(sftp) => sftp,
        Err(error) => return ToolResult::fail("read_file", ToolError::new(ErrorCode::IoError, error.to_string())),
    };
    let read = sftp.read(path.clone()).await;
    let _ = sftp.close().await;
    match read {
        Ok(bytes) => {
            let total = bytes.len();
            let truncated = max_bytes > 0 && total > max_bytes;
            let slice = if truncated { &bytes[..max_bytes] } else { &bytes[..] };
            let mut result = ToolResult::ok("read_file")
                .with_data(json!({"path": path, "bytes": total, "truncated": truncated, "content": String::from_utf8_lossy(slice).to_string()}))
                .with_truncated(truncated);
            if truncated {
                if let Some(spill) = crate::utils::spill_bytes_to_temp("ssh-wrapper-tool", &bytes) {
                    result = result.with_output_path(spill.to_string_lossy().to_string());
                }
            }
            result
        }
        Err(error) => ToolResult::fail("read_file", ToolError::new(ErrorCode::NotFound, format!("failed to read {path}: {error}"))),
    }
}

async fn write_file_on_session(session: &Session, connection: &Connection, args: &Value) -> ToolResult {
    let path = match req_str(args, "path") {
        Ok(value) => value,
        Err(error) => return ToolResult::fail("write_file", error),
    };
    let content = match get_str_allow_empty(args, "content") {
        Ok(value) => value,
        Err(error) => return ToolResult::fail("write_file", error),
    };
    let create_dirs = opt_bool(args, "create_dirs").unwrap_or(false);
    let sftp = match ssh::open_sftp_session(session, connection).await {
        Ok(sftp) => sftp,
        Err(error) => return ToolResult::fail("write_file", ToolError::new(ErrorCode::IoError, error.to_string())),
    };
    if create_dirs {
        ensure_remote_dirs(&sftp, &path).await;
    }
    let written = upload_bytes_with_sftp_async(&sftp, content.as_bytes(), &path).await;
    let _ = sftp.close().await;
    match written {
        Ok(()) => ToolResult::ok("write_file").with_data(json!({"path": path, "bytes": content.len()})),
        Err(error) => ToolResult::fail("write_file", ToolError::new(ErrorCode::IoError, format!("failed to write {path}: {error}"))),
    }
}

async fn list_dir_on_session(session: &Session, connection: &Connection, args: &Value) -> ToolResult {
    let path = match req_str(args, "path") {
        Ok(value) => value,
        Err(error) => return ToolResult::fail("list_dir", error),
    };
    let sftp = match ssh::open_sftp_session(session, connection).await {
        Ok(sftp) => sftp,
        Err(error) => return ToolResult::fail("list_dir", ToolError::new(ErrorCode::IoError, error.to_string())),
    };
    let read = sftp.read_dir(path.clone()).await;
    let _ = sftp.close().await;
    match read {
        Ok(entries) => {
            let mut items = Vec::new();
            for entry in entries {
                let file_type = entry.file_type();
                let kind = if file_type.is_dir() { "dir" } else if file_type.is_file() { "file" } else if file_type.is_symlink() { "symlink" } else { "other" };
                items.push(json!({"name": entry.file_name(), "path": entry.path(), "type": kind, "size": entry.metadata().size}));
            }
            ToolResult::ok("list_dir").with_data(json!({"path": path, "entries": items}))
        }
        Err(error) => ToolResult::fail("list_dir", ToolError::new(ErrorCode::NotFound, format!("failed to list {path}: {error}"))),
    }
}

async fn stat_on_session(session: &Session, connection: &Connection, args: &Value) -> ToolResult {
    let path = match req_str(args, "path") {
        Ok(value) => value,
        Err(error) => return ToolResult::fail("stat", error),
    };
    let sftp = match ssh::open_sftp_session(session, connection).await {
        Ok(sftp) => sftp,
        Err(error) => return ToolResult::fail("stat", ToolError::new(ErrorCode::IoError, error.to_string())),
    };
    let metadata = sftp.metadata(path.clone()).await;
    let _ = sftp.close().await;
    match metadata {
        Ok(attributes) => ToolResult::ok("stat").with_data(json!({"path": path, "size": attributes.size, "isDir": attributes.is_dir(), "isFile": attributes.file_type().is_file(), "permissions": attributes.permissions})),
        Err(error) => ToolResult::fail("stat", ToolError::new(ErrorCode::NotFound, format!("failed to stat {path}: {error}"))),
    }
}

async fn remove_on_session(session: &Session, connection: &Connection, args: &Value) -> ToolResult {
    let path = match req_str(args, "path") {
        Ok(value) => value,
        Err(error) => return ToolResult::fail("remove", error),
    };
    let sftp = match ssh::open_sftp_session(session, connection).await {
        Ok(sftp) => sftp,
        Err(error) => return ToolResult::fail("remove", ToolError::new(ErrorCode::IoError, error.to_string())),
    };
    let removed = match sftp.remove_file(path.clone()).await {
        Ok(()) => Ok(()),
        Err(_) => sftp.remove_dir(path.clone()).await,
    };
    let _ = sftp.close().await;
    match removed {
        Ok(()) => ToolResult::ok("remove").with_data(json!({"path": path, "removed": true})),
        Err(error) => ToolResult::fail("remove", ToolError::new(ErrorCode::IoError, format!("failed to remove {path}: {error}"))),
    }
}

async fn upload_on_session(session: &Session, connection: &Connection, args: &Value) -> ToolResult {
    let local = match req_str(args, "local_path") {
        Ok(value) => value,
        Err(error) => return ToolResult::fail("upload", error),
    };
    let remote = match req_str(args, "remote_path") {
        Ok(value) => value,
        Err(error) => return ToolResult::fail("upload", error),
    };
    let local_path = std::path::Path::new(&local).to_path_buf();
    if let Err(error) = crate::utils::ensure_local_path_allowed(connection, &local_path) {
        return ToolResult::fail("upload", ToolError::new(ErrorCode::PolicyDenied, error.to_string()));
    }
    if local_path.is_dir() {
        let sftp = match ssh::open_sftp_session(session, connection).await {
            Ok(sftp) => sftp,
            Err(error) => return ToolResult::fail("upload", ToolError::new(ErrorCode::IoError, error.to_string())),
        };
        let result = crate::transfer::upload_directory_with_session_async(session, connection, &local_path, &remote).await;
        let _ = sftp.close().await;
        match result {
            Ok(()) => ToolResult::ok("upload").with_data(json!({"local_path": local, "remote_path": remote})),
            Err(error) => ToolResult::fail("upload", ToolError::new(ErrorCode::IoError, error.to_string())),
        }
    } else {
        let bytes = match std::fs::read(&local_path) {
            Ok(bytes) => bytes,
            Err(error) => return ToolResult::fail("upload", ToolError::new(ErrorCode::IoError, format!("failed to read local {local}: {error}"))),
        };
        let sftp = match ssh::open_sftp_session(session, connection).await {
            Ok(sftp) => sftp,
            Err(error) => return ToolResult::fail("upload", ToolError::new(ErrorCode::IoError, error.to_string())),
        };
        let written = crate::transfer::upload_bytes_atomic(&sftp, &bytes, &remote).await;
        let _ = sftp.close().await;
        match written {
            Ok(()) => ToolResult::ok("upload").with_data(json!({"local_path": local, "remote_path": remote, "bytes": bytes.len()})),
            Err(error) => ToolResult::fail("upload", ToolError::new(ErrorCode::IoError, error.to_string())),
        }
    }
}

async fn download_on_session(session: &Session, connection: &Connection, args: &Value) -> ToolResult {
    let remote = match req_str(args, "remote_path") {
        Ok(value) => value,
        Err(error) => return ToolResult::fail("download", error),
    };
    let local = match req_str(args, "local_path") {
        Ok(value) => value,
        Err(error) => return ToolResult::fail("download", error),
    };
    let local_path = std::path::Path::new(&local).to_path_buf();
    if let Err(error) = crate::utils::ensure_local_path_allowed(connection, &local_path) {
        return ToolResult::fail("download", ToolError::new(ErrorCode::PolicyDenied, error.to_string()));
    }
    if let Some(parent) = local_path.parent() {
        if !parent.as_os_str().is_empty() {
            let _ = std::fs::create_dir_all(parent);
        }
    }
    let sftp = match ssh::open_sftp_session(session, connection).await {
        Ok(sftp) => sftp,
        Err(error) => return ToolResult::fail("download", ToolError::new(ErrorCode::IoError, error.to_string())),
    };
    let is_dir = sftp.metadata(remote.clone()).await.map(|item| item.is_dir()).unwrap_or(false);
    let result = if is_dir {
        crate::transfer::download_directory_with_session_async(session, connection, &remote, &local_path).await.map(|_| 0u64)
    } else {
        crate::transfer::download_file_with_sftp_async(&sftp, connection, &remote, &local_path).await.map(|_| 0u64)
    };
    let _ = sftp.close().await;
    match result {
        Ok(_) => ToolResult::ok("download").with_data(json!({"remote_path": remote, "local_path": local})),
        Err(error) => ToolResult::fail("download", ToolError::new(ErrorCode::IoError, error.to_string())),
    }
}

async fn apply_patch_on_session(session: &Session, connection: &Connection, args: &Value, ctx: &ToolContext) -> ToolResult {
    let path = match req_str(args, "path") {
        Ok(value) => value,
        Err(error) => return ToolResult::fail("apply_patch", error),
    };
    let patch = match req_str(args, "patch") {
        Ok(value) => value,
        Err(error) => return ToolResult::fail("apply_patch", error),
    };
    let strip = args.get("strip").and_then(Value::as_u64).unwrap_or(1) as i32;
    let temp = format!("/tmp/ssh-wrapper-patch-{}.diff", crate::utils::unique_tmp_tag());
    let sftp = match ssh::open_sftp_session(session, connection).await {
        Ok(sftp) => sftp,
        Err(error) => return ToolResult::fail("apply_patch", ToolError::new(ErrorCode::IoError, error.to_string())),
    };
    if let Err(error) = upload_bytes_with_sftp_async(&sftp, patch.as_bytes(), &temp).await {
        let _ = sftp.close().await;
        return ToolResult::fail("apply_patch", ToolError::new(ErrorCode::IoError, error.to_string()));
    }
    let _ = sftp.close().await;
    let check_cmd = format!("cd -- {} && patch -p{} --dry-run < {}", shell_single_quote(&path), strip, shell_single_quote(&temp));
    if let Err(error) = ToolPolicy::check_command(connection, &check_cmd) {
        return ToolResult::fail("apply_patch", error);
    }
    let dry_outcome = match ssh::exec_capture(session, connection, &check_cmd, false, ctx.max_output_bytes).await {
        Ok(outcome) => outcome,
        Err(error) => return ToolResult::fail("apply_patch", ToolError::new(ErrorCode::IoError, error.to_string())),
    };
    let cleanup = format!("rm -f -- {}", shell_single_quote(&temp));
    if dry_outcome.exit_code != 0 {
        let _ = ssh::exec_capture(session, connection, &cleanup, false, ctx.max_output_bytes).await;
        let mut result = from_outcome("apply_patch", dry_outcome);
        result.success = false;
        result.error = Some(ToolError::new(ErrorCode::ParamInvalid, "patch does not apply cleanly (dry-run failed)"));
        return result;
    }
    if ctx.dry_run {
        let _ = ssh::exec_capture(session, connection, &cleanup, false, ctx.max_output_bytes).await;
        return ToolResult::ok("apply_patch").with_data(json!({"path": path, "dryRun": true, "applies": true}));
    }
    let apply_cmd = format!("cd -- {} && patch -p{} < {}", shell_single_quote(&path), strip, shell_single_quote(&temp));
    let outcome = match ssh::exec_capture(session, connection, &apply_cmd, false, ctx.max_output_bytes).await {
        Ok(outcome) => outcome,
        Err(error) => return ToolResult::fail("apply_patch", ToolError::new(ErrorCode::IoError, error.to_string())),
    };
    let _ = ssh::exec_capture(session, connection, &cleanup, false, ctx.max_output_bytes).await;
    let exit_code = outcome.exit_code;
    let mut result = from_outcome("apply_patch", outcome);
    if exit_code == 0 {
        result = result.with_data(json!({"path": path, "applied": true}));
    } else {
        result.success = false;
        result.error = Some(ToolError::new(ErrorCode::NonZeroExit, format!("patch exited with code {exit_code}")));
    }
    result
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
    let remote_command = crate::utils::build_remote_exec(&command, opt_str(args, "directory").as_deref());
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
            let mut result = ToolResult::ok("read_file")
                .with_data(json!({
                    "path": path,
                    "bytes": total,
                    "truncated": truncated,
                    "content": content,
                }))
                .with_truncated(truncated);
            if truncated {
                if let Some(spill) = crate::utils::spill_bytes_to_temp("ssh-wrapper-tool", &bytes) {
                    result = result.with_output_path(spill.to_string_lossy().to_string());
                }
            }
            result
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

async fn upload_tool(
    configs: &[Connection],
    connection: &Connection,
    host_key: &HostKeyContext,
    args: &Value,
    _ctx: &ToolContext,
) -> ToolResult {
    let session = match ssh::connect_russh(configs, connection, host_key).await {
        Ok(session) => session,
        Err(error) => return ToolResult::fail("upload", map_connect_error(error.to_string())),
    };
    let result = upload_on_session(&session, connection, args).await;
    let _ = session.disconnect(Disconnect::ByApplication, "", "English").await;
    result.with_duration(0)
}

async fn download_tool(
    configs: &[Connection],
    connection: &Connection,
    host_key: &HostKeyContext,
    args: &Value,
    ctx: &ToolContext,
) -> ToolResult {
    let _ = ctx;
    let session = match ssh::connect_russh(configs, connection, host_key).await {
        Ok(session) => session,
        Err(error) => return ToolResult::fail("download", map_connect_error(error.to_string())),
    };
    let result = download_on_session(&session, connection, args).await;
    let _ = session.disconnect(Disconnect::ByApplication, "", "English").await;
    result
}

async fn apply_patch_tool(
    configs: &[Connection],
    connection: &Connection,
    host_key: &HostKeyContext,
    args: &Value,
    ctx: &ToolContext,
) -> ToolResult {
    let session = match ssh::connect_russh(configs, connection, host_key).await {
        Ok(session) => session,
        Err(error) => return ToolResult::fail("apply_patch", map_connect_error(error.to_string())),
    };
    let result = apply_patch_on_session(&session, connection, args, ctx).await;
    let _ = session.disconnect(Disconnect::ByApplication, "", "English").await;
    result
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
        .with_stderr(outcome.stderr.clone())
        .with_truncated(outcome.truncated)
        .with_duration(outcome.duration_ms);
    if let Some(path) = outcome.output_path {
        result = result.with_output_path(path);
    }
    if outcome.exit_code != 0 {
        result.success = false;
        // Built-in shell tools run a fixed program (grep/find/patch/rm), so a
        // 126/127 there means the remote program is missing, not that the user
        // command failed. `exec` is explicitly excluded: its 127 belongs to the
        // user's own command.
        if tool_name != "exec" && is_missing_tool_exit(outcome.exit_code, &outcome.stderr) {
            let tool = required_remote_tool(tool_name);
            result.error = Some(ToolError {
                code: ErrorCode::RemoteToolMissing,
                message: format!(
                    "remote tool '{}' is missing or not executable (exit {})",
                    tool, outcome.exit_code
                ),
                retryable: false,
                hint: Some(format!(
                    "install '{}' on the remote host, or use an SFTP-backed tool",
                    tool
                )),
            });
        } else {
            result.error = Some(
                ToolError::new(
                    ErrorCode::NonZeroExit,
                    format!("command exited with code {}", outcome.exit_code),
                )
                .retryable(false),
            );
        }
    }
    result
}

/// True when a shell-backed built-in tool failed because the remote program is
/// absent (127) or not executable (126), or the shell reported it missing.
pub(crate) fn is_missing_tool_exit(code: i32, stderr: &str) -> bool {
    if code == 126 || code == 127 {
        return true;
    }
    let lowered = stderr.to_ascii_lowercase();
    lowered.contains("command not found") || lowered.contains(": not found")
}

fn required_remote_tool(tool: &str) -> &'static str {
    match tool {
        "grep" => "grep",
        "glob" | "list_dir" => "find",
        "apply_patch" => "patch",
        "remove" => "rm",
        _ => "the required command",
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_tool_exit_is_detected() {
        assert!(is_missing_tool_exit(127, "sh: grep: not found"));
        assert!(is_missing_tool_exit(126, ""));
        assert!(is_missing_tool_exit(1, "grep: command not found"));
        assert!(is_missing_tool_exit(2, "find: not found"));
        assert!(!is_missing_tool_exit(1, "no matches"));
        assert!(!is_missing_tool_exit(0, ""));
    }

    #[test]
    fn required_remote_tool_maps_builtin_tools() {
        assert_eq!(required_remote_tool("grep"), "grep");
        assert_eq!(required_remote_tool("glob"), "find");
        assert_eq!(required_remote_tool("list_dir"), "find");
        assert_eq!(required_remote_tool("apply_patch"), "patch");
        assert_eq!(required_remote_tool("remove"), "rm");
    }
}
