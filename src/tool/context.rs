/// Per-invocation execution context for the remote tool executor. Mirrors the
/// shape of wf-agent's ToolExecutionContext in the minimal form ssh-wrapper
/// needs: output budget and dry-run. Timeouts stay at the call layer
/// (`run_with_timeout` / daemon `timeout`), never inside the context.
#[derive(Debug, Clone)]
pub struct ToolContext {
    pub max_output_bytes: usize,
    pub dry_run: bool,
}

pub const DEFAULT_MAX_OUTPUT_BYTES: usize = 1024 * 1024;
pub const DEFAULT_TOOL_TIMEOUT_MS: u64 = 30_000;

impl ToolContext {
    pub fn new() -> Self {
        Self {
            max_output_bytes: DEFAULT_MAX_OUTPUT_BYTES,
            dry_run: false,
        }
    }

    pub fn with_dry_run(mut self, dry_run: bool) -> Self {
        self.dry_run = dry_run;
        self
    }

    pub fn with_max_output_bytes(mut self, max_output_bytes: usize) -> Self {
        if max_output_bytes > 0 {
            self.max_output_bytes = max_output_bytes;
        }
        self
    }
}
