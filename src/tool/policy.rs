use serde_json::Value;

use crate::config::Connection;
use crate::tool::error::{ErrorCode, ToolError};

/// Basic-framework authorization gate.
///
/// The built-in tool set is the tool-name whitelist. Per-connection
/// `toolAllowlist` / `toolDenylist` narrow it further, and
/// `toolRemoteRoots` constrains remote paths for file-oriented tools.
/// Shell-backed tools additionally pass their final command through the
/// connection's `commandWhitelist` / `commandBlacklist` (regex).
pub struct ToolPolicy;

impl ToolPolicy {
    /// Validate a shell-backed tool's final remote command.
    pub fn check_command(connection: &Connection, command: &str) -> Result<(), ToolError> {
        crate::config::validate_command(connection, command)
            .map_err(|error| ToolError::new(ErrorCode::PolicyDenied, error.to_string()))
    }

    /// Tool-name / argument gate. Enforces per-connection allow/deny lists
    /// and remote-root scoping for path-bearing arguments. Empty lists
    /// mean unrestricted.
    pub fn check_invocation(
        connection: &Connection,
        tool: &str,
        args: &Value,
    ) -> Result<(), ToolError> {
        if !connection.tool_allowlist.is_empty()
            && !connection.tool_allowlist.iter().any(|item| item == tool)
        {
            return Err(ToolError::new(
                ErrorCode::PolicyDenied,
                format!("tool '{tool}' is not in toolAllowlist"),
            ));
        }
        if connection.tool_denylist.iter().any(|item| item == tool) {
            return Err(ToolError::new(
                ErrorCode::PolicyDenied,
                format!("tool '{tool}' is blocked by toolDenylist"),
            ));
        }
        if !connection.tool_remote_roots.is_empty() {
            check_remote_roots(connection, tool, args)?;
        }
        Ok(())
    }
}

fn tool_path_args(tool: &str, args: &Value) -> Vec<String> {
    let mut out = Vec::new();
    let mut push = |key: &str| {
        if let Some(value) = args.get(key).and_then(Value::as_str) {
            if !value.is_empty() {
                out.push(value.to_string());
            }
        }
    };
    match tool {
        "read_file" | "write_file" | "list_dir" | "stat" | "remove" => push("path"),
        "grep" | "glob" => push("path"),
        "exec" => push("directory"),
        "apply_patch" => push("path"),
        "upload" | "download" => push("remote_path"),
        _ => {}
    }
    out
}

fn check_remote_roots(
    connection: &Connection,
    tool: &str,
    args: &Value,
) -> Result<(), ToolError> {
    for path in tool_path_args(tool, args) {
        if path == "." || path.is_empty() {
            continue;
        }
        if !path.starts_with('/') && !path.starts_with("~/") && path != "~" {
            continue;
        }
        let allowed = connection.tool_remote_roots.iter().any(|root| {
            let root = root.trim_end_matches('/');
            path == root || path.starts_with(&format!("{root}/"))
        });
        if !allowed {
            return Err(ToolError::new(
                ErrorCode::PolicyDenied,
                format!("remote path '{path}' escapes toolRemoteRoots"),
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn test_connection() -> Connection {
        crate::config::normalize_entry(
            serde_json::from_str(r#"{"name":"a","host":"127.0.0.1","username":"root","password":"p"}"#).unwrap(),
            0,
        )
        .unwrap()
    }

    #[test]
    fn allow_and_deny_lists_gate_tool_names() {
        let mut conn = test_connection();
        assert!(ToolPolicy::check_invocation(&conn, "read_file", &json!({"path": "/tmp/x"})).is_ok());
        conn.tool_allowlist = vec!["read_file".to_string()];
        assert!(ToolPolicy::check_invocation(&conn, "read_file", &json!({"path": "/tmp/x"})).is_ok());
        assert!(ToolPolicy::check_invocation(&conn, "exec", &json!({"command": "ls"})).is_err());
        conn.tool_allowlist.clear();
        conn.tool_denylist = vec!["exec".to_string()];
        assert!(ToolPolicy::check_invocation(&conn, "exec", &json!({"command": "ls"})).is_err());
    }

    #[test]
    fn remote_roots_confine_absolute_paths() {
        let mut conn = test_connection();
        conn.tool_remote_roots = vec!["/data/repo".to_string()];
        assert!(ToolPolicy::check_invocation(&conn, "read_file", &json!({"path": "/data/repo/src/main.rs"})).is_ok());
        assert!(ToolPolicy::check_invocation(&conn, "read_file", &json!({"path": "/etc/passwd"})).is_err());
        assert!(ToolPolicy::check_invocation(&conn, "grep", &json!({"pattern": "x"})).is_ok());
    }
}
