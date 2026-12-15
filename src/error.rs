use serde_json::Value;

pub const EXIT_GENERIC: i32 = 1;
pub const EXIT_CONFLICT: i32 = 4;

pub const CODE_GENERIC: &str = "error";
pub const CODE_SYNC_LOCK_HELD: &str = "sync-lock-held";
pub const CODE_SYNC_LEASE_HELD: &str = "sync-lease-held";
pub const CODE_SYNC_BASELINE_CHANGED: &str = "sync-baseline-changed";
pub const CODE_DAEMON_CONNECTION_CLOSED: &str = "daemon-connection-closed";
pub const CODE_EXEC_CHANNEL_OPEN_FAILED: &str = "exec-channel-open-failed";
pub const CODE_REMOTE_TOOL_MISSING: &str = "remote-tool-missing";

#[derive(Debug, Clone)]
pub struct AppError {
    code: String,
    message: String,
    exit_code: i32,
    details: serde_json::Map<String, Value>,
    suppressed: bool,
}

pub type AppResult<T> = Result<T, AppError>;

impl AppError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            code: CODE_GENERIC.to_string(),
            message: message.into(),
            exit_code: EXIT_GENERIC,
            details: serde_json::Map::new(),
            suppressed: false,
        }
    }

    pub fn coded(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            exit_code: EXIT_GENERIC,
            details: serde_json::Map::new(),
            suppressed: false,
        }
    }

    pub fn conflict(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self::coded(code, message).with_exit_code(EXIT_CONFLICT)
    }

    /// Single source of the daemon EOF condition. Retry logic keys on this
    /// code; never match on the message text.
    pub fn daemon_connection_closed() -> Self {
        Self::coded(
            CODE_DAEMON_CONNECTION_CLOSED,
            "Daemon connection closed unexpectedly",
        )
    }

    pub fn is_daemon_connection_closed(&self) -> bool {
        self.code == CODE_DAEMON_CONNECTION_CLOSED
    }

    /// Marks an exec failure that happened before the session channel was
    /// open, so the command is guaranteed not to have reached the remote
    /// side. Only such failures are safe to retry automatically.
    pub fn exec_channel_open_failed(message: impl Into<String>) -> Self {
        Self::coded(CODE_EXEC_CHANNEL_OPEN_FAILED, message)
    }

    pub fn is_exec_channel_open_failed(&self) -> bool {
        self.code == CODE_EXEC_CHANNEL_OPEN_FAILED
    }

    pub fn with_exit_code(mut self, exit_code: i32) -> Self {
        self.exit_code = exit_code;
        self
    }

    pub fn with_detail(mut self, key: impl Into<String>, value: impl Into<Value>) -> Self {
        self.details.insert(key.into(), value.into());
        self
    }

    /// Marks the error as already rendered (e.g. as JSON) so `main` only sets
    /// the exit code and does not print it a second time.
    pub fn suppressed(mut self) -> Self {
        self.suppressed = true;
        self
    }

    pub fn is_suppressed(&self) -> bool {
        self.suppressed
    }

    pub fn exit_code(&self) -> i32 {
        self.exit_code
    }

    pub fn to_json(&self) -> Value {
        let mut object = serde_json::Map::new();
        object.insert("error".to_string(), Value::String(self.code.clone()));
        object.insert("message".to_string(), Value::String(self.message.clone()));
        for (key, value) in &self.details {
            object.insert(key.clone(), value.clone());
        }
        Value::Object(object)
    }
}

impl std::fmt::Display for AppError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message)
    }
}

impl std::error::Error for AppError {}

impl From<std::io::Error> for AppError {
    fn from(error: std::io::Error) -> Self {
        Self::new(error.to_string())
    }
}

impl From<serde_json::Error> for AppError {
    fn from(error: serde_json::Error) -> Self {
        Self::new(error.to_string())
    }
}

impl From<url::ParseError> for AppError {
    fn from(error: url::ParseError) -> Self {
        Self::new(error.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generic_errors_exit_one_and_have_stable_code() {
        let error = AppError::new("boom");
        assert_eq!(error.exit_code(), EXIT_GENERIC);
        assert_eq!(error.to_json()["error"], "error");
        assert!(!error.is_suppressed());
    }

    #[test]
    fn conflict_errors_exit_four_and_carry_details() {
        let error = AppError::conflict(CODE_SYNC_LOCK_HELD, "held")
            .with_detail("profile", "mtl")
            .suppressed();
        assert_eq!(error.exit_code(), EXIT_CONFLICT);
        assert!(error.is_suppressed());
        let value = error.to_json();
        assert_eq!(value["error"], CODE_SYNC_LOCK_HELD);
        assert_eq!(value["profile"], "mtl");
        assert_eq!(value["message"], "held");
    }

    #[test]
    fn daemon_connection_closed_error_is_code_keyed() {
        let error = AppError::daemon_connection_closed();
        assert!(error.is_daemon_connection_closed());
        assert_eq!(error.to_json()["error"], CODE_DAEMON_CONNECTION_CLOSED);
        assert_eq!(error.to_string(), "Daemon connection closed unexpectedly");
        assert!(!AppError::new("other").is_daemon_connection_closed());
    }

    #[test]
    fn exec_channel_open_failed_is_code_keyed() {
        let error = AppError::exec_channel_open_failed("channel closed");
        assert!(error.is_exec_channel_open_failed());
        assert_eq!(error.to_json()["error"], CODE_EXEC_CHANNEL_OPEN_FAILED);
        // Non-zero exit code errors and generic failures must never match.
        assert!(!AppError::new("[exit code] 2").is_exec_channel_open_failed());
        assert!(!error.is_daemon_connection_closed());
    }

    #[test]
    fn json_preserves_non_string_details() {
        let error = AppError::coded("x", "m").with_detail("pid", 42_u32);
        assert_eq!(error.to_json()["pid"], 42);
        let _ = serde_json::json!({});
    }
}
