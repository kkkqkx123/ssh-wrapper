use serde::{Deserialize, Serialize};

/// Stable failure class of a tool invocation. Mirrors the model-visible
/// error envelope so callers (CLI / agent / MCP) can branch on a code
/// instead of parsing prose.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    NotFound,
    ParamInvalid,
    PolicyDenied,
    HostKeyMismatch,
    AuthFailed,
    ConnectFailed,
    Timeout,
    NonZeroExit,
    Truncated,
    IoError,
    RemoteToolMissing,
    Internal,
}

impl ErrorCode {
    pub fn as_str(self) -> &'static str {
        match self {
            ErrorCode::NotFound => "not_found",
            ErrorCode::ParamInvalid => "param_invalid",
            ErrorCode::PolicyDenied => "policy_denied",
            ErrorCode::HostKeyMismatch => "host_key_mismatch",
            ErrorCode::AuthFailed => "auth_failed",
            ErrorCode::ConnectFailed => "connect_failed",
            ErrorCode::Timeout => "timeout",
            ErrorCode::NonZeroExit => "non_zero_exit",
            ErrorCode::Truncated => "truncated",
            ErrorCode::IoError => "io_error",
            ErrorCode::RemoteToolMissing => "remote_tool_missing",
            ErrorCode::Internal => "internal",
        }
    }

    fn transient(self) -> bool {
        matches!(self, ErrorCode::Timeout | ErrorCode::ConnectFailed)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolError {
    pub code: ErrorCode,
    pub message: String,
    pub retryable: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
}

impl ToolError {
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            retryable: code.transient(),
            hint: None,
        }
    }

    pub fn retryable(mut self, retryable: bool) -> Self {
        self.retryable = retryable;
        self
    }

    pub fn param(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::ParamInvalid, message)
    }
}

impl std::fmt::Display for ToolError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "[{}] {}", self.code.as_str(), self.message)
    }
}
