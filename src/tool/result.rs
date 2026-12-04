use serde::Serialize;
use serde_json::Value;

use crate::tool::error::ToolError;

/// Structured result of one tool invocation. Serialized to JSON for the
/// `--json` CLI contract consumed by agents / MCP clients. A non-zero remote
/// exit is a *successful call* with `success=false` and `error` set, so the
/// caller always receives the full stdout/stderr/exit_code.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolResult {
    pub success: bool,
    pub tool: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub stdout: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub stderr: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<ToolError>,
    pub duration_ms: u64,
    pub truncated: bool,
    pub retry_count: u32,
}

impl ToolResult {
    pub fn ok(tool: &str) -> Self {
        Self {
            success: true,
            tool: tool.to_string(),
            exit_code: None,
            stdout: String::new(),
            stderr: String::new(),
            data: None,
            error: None,
            duration_ms: 0,
            truncated: false,
            retry_count: 0,
        }
    }

    pub fn fail(tool: &str, error: ToolError) -> Self {
        Self {
            success: false,
            tool: tool.to_string(),
            exit_code: None,
            stdout: String::new(),
            stderr: String::new(),
            data: None,
            error: Some(error),
            duration_ms: 0,
            truncated: false,
            retry_count: 0,
        }
    }

    pub fn with_stdout(mut self, stdout: impl Into<String>) -> Self {
        self.stdout = stdout.into();
        self
    }

    pub fn with_stderr(mut self, stderr: impl Into<String>) -> Self {
        self.stderr = stderr.into();
        self
    }

    pub fn with_exit_code(mut self, exit_code: i32) -> Self {
        self.exit_code = Some(exit_code);
        self
    }

    pub fn with_data(mut self, data: Value) -> Self {
        self.data = Some(data);
        self
    }

    pub fn with_duration(mut self, duration_ms: u64) -> Self {
        self.duration_ms = duration_ms;
        self
    }

    pub fn with_truncated(mut self, truncated: bool) -> Self {
        self.truncated = truncated;
        self
    }
}
