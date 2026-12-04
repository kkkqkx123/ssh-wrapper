use serde_json::Value;

use crate::config::Connection;
use crate::tool::error::{ErrorCode, ToolError};

/// Basic-framework authorization gate.
///
/// The built-in tool set (see [`crate::tool::definition::tool_definitions`])
/// is itself the tool-name whitelist. Shell-backed tools additionally pass
/// their final command through the connection's existing
/// `commandWhitelist` / `commandBlacklist` (regex), reusing
/// `config::validate_command`. Per-tool allow/deny and remote path-scope
/// policy are a later phase; this keeps today's behavior safe without a
/// config schema change.
pub struct ToolPolicy;

impl ToolPolicy {
    /// Validate a shell-backed tool's final remote command.
    pub fn check_command(connection: &Connection, command: &str) -> Result<(), ToolError> {
        crate::config::validate_command(connection, command)
            .map_err(|error| ToolError::new(ErrorCode::PolicyDenied, error.to_string()))
    }

    /// Tool-name / argument gate. Basic framework allows the built-in set;
    /// reserved as the hook for the future `toolPolicy` config block.
    pub fn check_invocation(
        _connection: &Connection,
        _tool: &str,
        _args: &Value,
    ) -> Result<(), ToolError> {
        Ok(())
    }
}
