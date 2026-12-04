/// Per-invocation execution context for the remote tool executor. Mirrors the
/// shape of wf-agent's ToolExecutionContext in the minimal form ssh-wrapper
/// needs: which connection, output budget, dry-run, and timeout.
#[derive(Debug, Clone)]
pub struct ToolContext {
    pub connection_name: String,
    pub max_output_bytes: usize,
    pub dry_run: bool,
    pub timeout_ms: u64,
}

pub const DEFAULT_MAX_OUTPUT_BYTES: usize = 1024 * 1024;
pub const DEFAULT_TOOL_TIMEOUT_MS: u64 = 30_000;

impl ToolContext {
    pub fn new(connection_name: impl Into<String>) -> Self {
        Self {
            connection_name: connection_name.into(),
            max_output_bytes: DEFAULT_MAX_OUTPUT_BYTES,
            dry_run: false,
            timeout_ms: DEFAULT_TOOL_TIMEOUT_MS,
        }
    }

    pub fn with_max_output_bytes(mut self, bytes: usize) -> Self {
        self.max_output_bytes = bytes;
        self
    }

    pub fn with_dry_run(mut self, dry_run: bool) -> Self {
        self.dry_run = dry_run;
        self
    }

    pub fn with_timeout_ms(mut self, timeout_ms: u64) -> Self {
        self.timeout_ms = timeout_ms;
        self
    }
}
