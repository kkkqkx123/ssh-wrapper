use serde::Serialize;
use serde_json::{json, Value};

/// Risk classification mirroring wf-agent's `ToolRiskLevel` subset used by
/// ssh-wrapper's built-in tools. Drives downstream approval decisions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolRiskLevel {
    ReadOnly,
    Write,
    Execute,
}

impl ToolRiskLevel {
    pub fn as_str(self) -> &'static str {
        match self {
            ToolRiskLevel::ReadOnly => "read_only",
            ToolRiskLevel::Write => "write",
            ToolRiskLevel::Execute => "execute",
        }
    }
}

/// Single-source tool definition. The same record feeds `tool list --json`
/// (agent-facing schema) and the CLI help, keeping the two in sync — the
/// same discipline wf-agent's `predefined/schema.rs` enforces.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolDefinition {
    pub name: &'static str,
    pub description: &'static str,
    pub risk_level: ToolRiskLevel,
    pub input_schema: Value,
}

impl ToolDefinition {
    /// Flat projection for `tool list --json`.
    pub fn to_list_json(&self) -> Value {
        json!({
            "name": self.name,
            "description": self.description,
            "inputSchema": self.input_schema,
            "riskLevel": self.risk_level.as_str(),
        })
    }
}

fn schema(properties: Value, required: Value) -> Value {
    json!({
        "type": "object",
        "properties": properties,
        "required": required,
        "additionalProperties": false,
    })
}

/// All built-in remote tools. This list *is* the tool whitelist for the basic
/// framework.
pub fn tool_definitions() -> Vec<ToolDefinition> {
    vec![
        ToolDefinition {
            name: "exec",
            description: "Run a shell command on the remote host and return structured output.",
            risk_level: ToolRiskLevel::Execute,
            input_schema: schema(
                json!({
                    "command": { "type": "string", "description": "Shell command to execute remotely" },
                    "directory": { "type": "string", "description": "Working directory (cd before running)" },
                    "pty": { "type": "boolean", "description": "Request a PTY (default false)" },
                    "timeout_ms": { "type": "integer", "description": "Execution timeout in milliseconds" }
                }),
                json!(["command"]),
            ),
        },
        ToolDefinition {
            name: "read_file",
            description: "Read a remote file and return its contents.",
            risk_level: ToolRiskLevel::ReadOnly,
            input_schema: schema(
                json!({
                    "path": { "type": "string", "description": "Remote file path" },
                    "max_bytes": { "type": "integer", "description": "Maximum bytes to read" }
                }),
                json!(["path"]),
            ),
        },
        ToolDefinition {
            name: "write_file",
            description: "Write text content to a remote file (creates or truncates).",
            risk_level: ToolRiskLevel::Write,
            input_schema: schema(
                json!({
                    "path": { "type": "string", "description": "Remote file path" },
                    "content": { "type": "string", "description": "Text content to write" },
                    "create_dirs": { "type": "boolean", "description": "Create parent directories if missing" }
                }),
                json!(["path", "content"]),
            ),
        },
        ToolDefinition {
            name: "list_dir",
            description: "List entries of a remote directory.",
            risk_level: ToolRiskLevel::ReadOnly,
            input_schema: schema(
                json!({
                    "path": { "type": "string", "description": "Remote directory path" },
                    "recursive": { "type": "boolean", "description": "List recursively (default false)" }
                }),
                json!(["path"]),
            ),
        },
        ToolDefinition {
            name: "stat",
            description: "Return metadata (size, type) for a remote path.",
            risk_level: ToolRiskLevel::ReadOnly,
            input_schema: schema(
                json!({ "path": { "type": "string", "description": "Remote path" } }),
                json!(["path"]),
            ),
        },
        ToolDefinition {
            name: "remove",
            description: "Remove a remote file (or directory when recursive).",
            risk_level: ToolRiskLevel::Write,
            input_schema: schema(
                json!({
                    "path": { "type": "string", "description": "Remote path" },
                    "recursive": { "type": "boolean", "description": "Remove a directory recursively" }
                }),
                json!(["path"]),
            ),
        },
        ToolDefinition {
            name: "grep",
            description: "Search remote files for a pattern (grep -rn).",
            risk_level: ToolRiskLevel::ReadOnly,
            input_schema: schema(
                json!({
                    "pattern": { "type": "string", "description": "Regular expression to search for" },
                    "path": { "type": "string", "description": "Directory or file to search (default .)" },
                    "glob": { "type": "string", "description": "Optional --include glob, e.g. '*.rs'" }
                }),
                json!(["pattern"]),
            ),
        },
        ToolDefinition {
            name: "glob",
            description: "Find remote files by name pattern (find -name).",
            risk_level: ToolRiskLevel::ReadOnly,
            input_schema: schema(
                json!({
                    "pattern": { "type": "string", "description": "Find -name pattern, e.g. '*.rs'" },
                    "path": { "type": "string", "description": "Root directory to search (default .)" }
                }),
                json!(["pattern"]),
            ),
        },
        ToolDefinition {
            name: "upload",
            description: "Upload a local file or directory to the remote host via SFTP.",
            risk_level: ToolRiskLevel::Write,
            input_schema: schema(
                json!({
                    "local_path": { "type": "string", "description": "Local file or directory path" },
                    "remote_path": { "type": "string", "description": "Remote destination path" }
                }),
                json!(["local_path", "remote_path"]),
            ),
        },
        ToolDefinition {
            name: "download",
            description: "Download a remote file or directory to the local machine via SFTP.",
            risk_level: ToolRiskLevel::Write,
            input_schema: schema(
                json!({
                    "remote_path": { "type": "string", "description": "Remote file or directory path" },
                    "local_path": { "type": "string", "description": "Local destination path" }
                }),
                json!(["remote_path", "local_path"]),
            ),
        },
        ToolDefinition {
            name: "apply_patch",
            description: "Apply a unified diff to the remote host (patch -p<n>). Path is the directory the patch applies in.",
            risk_level: ToolRiskLevel::Write,
            input_schema: schema(
                json!({
                    "path": { "type": "string", "description": "Remote directory the patch applies in" },
                    "patch": { "type": "string", "description": "Unified diff text (git diff format)" },
                    "strip": { "type": "integer", "description": "Strip level for patch -p (default 1)" }
                }),
                json!(["path", "patch"]),
            ),
        },
    ]
}

pub fn find_tool(name: &str) -> Option<ToolDefinition> {
    tool_definitions().into_iter().find(|tool| tool.name == name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn definitions_have_unique_names_and_schemas() {
        let definitions = tool_definitions();
        assert!(definitions.len() >= 11);
        let mut names: Vec<&str> = definitions.iter().map(|def| def.name).collect();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), definitions.len(), "tool names must be unique");
        for def in &definitions {
            assert_eq!(def.input_schema.get("type"), Some(&json!("object")));
            assert!(def.input_schema.get("required").is_some());
        }
    }

    #[test]
    fn find_tool_resolves_known_and_unknown() {
        assert!(find_tool("exec").is_some());
        assert!(find_tool("read_file").is_some());
        assert!(find_tool("upload").is_some());
        assert!(find_tool("download").is_some());
        assert!(find_tool("apply_patch").is_some());
        assert!(find_tool("does_not_exist").is_none());
    }
}
