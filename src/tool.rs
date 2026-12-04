//! Remote tool execution layer.
//!
//! Turns ssh-wrapper's command/file primitives into structured, agent-callable
//! tools. Design mirrors wf-agent's "registry + executor + structured result"
//! skeleton in the minimal form this CLI needs: a single-source tool
//! definition table, one `execute_tool` dispatcher (all tools execute
//! remotely over SSH/SFTP), and a stable `ToolResult` JSON contract.
//!
//! See `docs/plan/remote-tool-execution-plan.md` and
//! `docs/plan/wf-agent-integration-plan.md`.

pub mod cli;
pub mod context;
pub mod definition;
pub mod error;
pub mod executor;
pub mod policy;
pub mod result;
