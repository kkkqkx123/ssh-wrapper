use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::tool::error::ToolError;

/// Structured result of one tool invocation. Serialized to JSON for the
/// `--json` CLI contract consumed by agents / MCP clients. A non-zero remote
/// exit is a *successful call* with `success=false` and `error` set, so the
/// caller always receives the full stdout/stderr/exit_code.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolResult {
    pub success: bool,
    pub tool: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<ToolError>,
    pub duration_ms: u64,
    pub truncated: bool,
    pub retry_count: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_path: Option<String>,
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
            output_path: None,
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
            output_path: None,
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

    pub fn with_output_path(mut self, path: impl Into<String>) -> Self {
        self.output_path = Some(path.into());
        self
    }
}

pub fn log_tool_audit(tool: &str, connection: &str, result: &ToolResult) {
    eprintln!(
        "[tool] {} conn={} success={} duration_ms={} truncated={}{}",
        tool,
        connection,
        result.success,
        result.duration_ms,
        result.truncated,
        result
            .error
            .as_ref()
            .map(|item| format!(" code={}", item.code.as_str()))
            .unwrap_or_default()
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_result_contract_fields_stay_stable() {
        let result = ToolResult::ok("exec")
            .with_exit_code(0)
            .with_stdout("hi")
            .with_truncated(false);
        let value = serde_json::to_value(&result).unwrap();
        assert_eq!(value["success"], true);
        assert_eq!(value["tool"], "exec");
        assert_eq!(value["exitCode"], 0);
        assert_eq!(value["stdout"], "hi");
        assert!(value.get("stderr").is_some());
        assert!(value.get("outputPath").is_none());
        let empty = ToolResult::ok("exec");
        let empty_value = serde_json::to_value(&empty).unwrap();
        assert_eq!(empty_value["stdout"], "");
        assert_eq!(empty_value["stderr"], "");
        let spilled = ToolResult::ok("exec").with_output_path("/tmp/full.log").with_truncated(true);
        let spilled_value = serde_json::to_value(&spilled).unwrap();
        assert_eq!(spilled_value["truncated"], true);
        assert_eq!(spilled_value["outputPath"], "/tmp/full.log");
    }

    #[test]
    fn tool_failures_stay_inside_the_envelope() {
        let cases = [
            crate::tool::error::ErrorCode::NotFound,
            crate::tool::error::ErrorCode::ParamInvalid,
            crate::tool::error::ErrorCode::PolicyDenied,
            crate::tool::error::ErrorCode::NonZeroExit,
        ];
        for code in cases {
            let result = ToolResult::fail("exec", crate::tool::error::ToolError::new(code, "demo"));
            assert!(!result.success);
            let value = serde_json::to_value(&result).unwrap();
            assert_eq!(value["success"], false);
            assert_eq!(value["stdout"], "");
            assert_eq!(value["stderr"], "");
            assert!(value.get("error").is_some());
        }
    }
}
