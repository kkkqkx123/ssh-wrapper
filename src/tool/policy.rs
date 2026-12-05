use serde_json::Value;

use crate::config::Connection;
use crate::tool::error::{ErrorCode, ToolError};

/// Basic-framework authorization gate.
///
/// The built-in tool set is the tool-name whitelist. A connection enables
/// tools by listing them in `toolAllowlist`; an empty allow list denies every
/// tool. `toolDenylist` and `toolRemoteRoots` further restrict the allowed
/// set. Shell-backed tools additionally pass their final command through the
/// connection's `commandWhitelist` / `commandBlacklist` (regex).
pub struct ToolPolicy;

impl ToolPolicy {
    /// Validate a shell-backed tool's final remote command.
    pub fn check_command(connection: &Connection, command: &str) -> Result<(), ToolError> {
        crate::config::validate_command(connection, command)
            .map_err(|error| ToolError::new(ErrorCode::PolicyDenied, error.to_string()))
    }

    /// Tool-name / argument gate. An empty allow list denies every tool
    /// (fail-closed); a non-empty allow list enables exactly its members.
    /// Deny list and remote-root scoping apply on top of the allow list.
    /// Empty lists otherwise mean unrestricted only when an allow list is
    /// present; without an allow list nothing is allowed.
    pub fn check_invocation(
        connection: &Connection,
        tool: &str,
        args: &Value,
    ) -> Result<(), ToolError> {
        if connection.tool_allowlist.is_empty() {
            return Err(ToolError::new(
                ErrorCode::PolicyDenied,
                format!("tool '{tool}' is not enabled for this connection (empty toolAllowlist)"),
            ));
        }
        if !connection.tool_allowlist.iter().any(|item| item == tool) {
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
        if path.is_empty() {
            continue;
        }
        let is_absolute = path.starts_with('/');
        let is_home = path == "~" || path.starts_with("~/");
        if !is_absolute && !is_home {
            return Err(ToolError::new(
                ErrorCode::PolicyDenied,
                format!("remote path '{path}' must be absolute or home-relative when toolRemoteRoots is configured"),
            ));
        }
        if path == "." || path == "~" {
            return Err(ToolError::new(
                ErrorCode::PolicyDenied,
                format!("remote path '{path}' is not under toolRemoteRoots"),
            ));
        }
        let allowed = connection.tool_remote_roots.iter().any(|root| {
            path_under_root(&path, root)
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

fn path_under_root(path: &str, root: &str) -> bool {
    let Some(normal_path) = normalize_remote_path_str(path) else {
        return false;
    };
    let Some(normal_root) = normalize_remote_path_str(root) else {
        return false;
    };
    if normal_path == normal_root {
        return true;
    }
    let prefix = if normal_root.ends_with('/') {
        normal_root
    } else {
        format!("{normal_root}/")
    };
    normal_path.starts_with(&prefix)
}

fn normalize_remote_path_str(value: &str) -> Option<String> {
    if value == "~" {
        return Some("~".to_string());
    }
    let (prefix, rest) = if let Some(rest) = value.strip_prefix("~/") {
        ("~/", rest)
    } else {
        ("/", value.strip_prefix('/')?)
    };
    let mut parts: Vec<&str> = Vec::new();
    for segment in rest.split('/') {
        match segment {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            other => parts.push(other),
        }
    }
    let joined = parts.join("/");
    if prefix == "~/" {
        Some(format!("~/{joined}"))
    } else if joined.is_empty() {
        Some("/".to_string())
    } else {
        Some(format!("/{joined}"))
    }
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
        assert!(ToolPolicy::check_invocation(&conn, "read_file", &json!({"path": "/tmp/x"})).is_err());
        conn.tool_allowlist = vec!["read_file".to_string()];
        assert!(ToolPolicy::check_invocation(&conn, "read_file", &json!({"path": "/tmp/x"})).is_ok());
        assert!(ToolPolicy::check_invocation(&conn, "exec", &json!({"command": "ls"})).is_err());
        conn.tool_allowlist = vec!["read_file".to_string(), "exec".to_string()];
        conn.tool_denylist = vec!["exec".to_string()];
        assert!(ToolPolicy::check_invocation(&conn, "exec", &json!({"command": "ls"})).is_err());
        assert!(ToolPolicy::check_invocation(&conn, "read_file", &json!({"path": "/tmp/x"})).is_ok());
    }

    #[test]
    fn remote_roots_confine_absolute_paths() {
        let mut conn = test_connection();
        conn.tool_allowlist = vec!["read_file".to_string(), "grep".to_string(), "exec".to_string()];
        conn.tool_remote_roots = vec!["/data/repo".to_string()];
        assert!(ToolPolicy::check_invocation(&conn, "read_file", &json!({"path": "/data/repo/src/main.rs"})).is_ok());
        assert!(ToolPolicy::check_invocation(&conn, "read_file", &json!({"path": "/etc/passwd"})).is_err());
        assert!(ToolPolicy::check_invocation(&conn, "read_file", &json!({"path": "/data/repo/../etc/passwd"})).is_err());
        assert!(ToolPolicy::check_invocation(&conn, "read_file", &json!({"path": "src/main.rs"})).is_err());
        assert!(ToolPolicy::check_invocation(&conn, "read_file", &json!({"path": "."})).is_err());
        assert!(ToolPolicy::check_invocation(&conn, "grep", &json!({"pattern": "x"})).is_ok());
        assert!(ToolPolicy::check_invocation(&conn, "exec", &json!({"command": "ls", "directory": "relative/dir"})).is_err());
    }
}
