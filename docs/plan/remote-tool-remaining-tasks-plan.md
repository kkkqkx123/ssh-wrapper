# Remote Tool Remaining Tasks Plan

> Date: 2026-12-06
> Baseline: `ssh-wrapper` main with integration readiness fixes landed (fail-closed policy, daemon dry run and budget propagation, stable envelope, MCP error signalling)
> Counterpart: `wf-agent` `docs/plan/remote-tool-integration-design.md`
> Prior docs: `docs/plan/remote-tool-remaining-plan.md`, `docs/plan/remote-tool-integration-readiness-fixes.md`

This document details the remaining tasks deferred by the readiness fixes and is implemented in the same change. Persistent shell sessions and remote semantic indexing stay out of scope and remain downgraded single-shot execution on the `wf-agent` side.

## 1. Goal

Close the four deferred items so the CLI contract is frozen and the MCP surface cannot drift from it. After this change a tool is added or renamed in exactly one table, the MCP schemas follow automatically, HTTP binding is loopback only with host checking, every tool call leaves a uniform audit line, truncated output is always recoverable, and single tool schemas are directly queryable.

## 2. Detailed tasks

### 2.1 Single source MCP tools from the CLI definition table

The CLI definition table becomes the only place that names tools, writes descriptions, and declares JSON schemas. The MCP layer derives its tool list from that table at runtime by cloning each schema and injecting the connection argument it needs for routing. Capability mapping follows risk level directly, so no second capability table can drift. Routing no longer depends on generated routers tied to handwritten argument structs. Call dispatch parses the incoming arguments as generic JSON, extracts the connection name, strips it before delegating to the shared executor, and applies the existing per-tool timeout policy. Acceptance is a name, description, and schema parity test between the CLI table and the MCP tool list, plus removal of the duplicated argument structs and capability table.

### 2.2 Loopback only HTTP with host checking

The streamable HTTP server binds loopback addresses only and rejects any other bind address before listening. All HTTP requests pass through a host checking layer that allows only loopback host values and the bound host and port combination. Missing or foreign host headers are rejected with a forbidden response and a clear message. Standard input mode is unchanged and continues to reserve standard output for protocol frames with logs on standard error. Acceptance is a refused non-loopback bind, a rejected foreign host header, and an accepted loopback host header.

### 2.3 Uniform audit and spill reclamation

Every tool execution path emits the same single line audit record with tool name, connection name, success flag, duration, truncation flag, and stable error code when present. The daemon path writes to its log via standard error, the direct CLI path writes to standard error, and the MCP path writes to standard error, all using one shared formatter so downstream log collection sees a stable shape. Large output handling is completed by spilling truncated file reads to temporary files and exposing the spill path in the result envelope, matching the existing command output spill behavior. Temporary spill files share a common filename namespace with a one day reclamation rule enforced by the existing local temp sweeper. Acceptance is an audit line on all three paths, a spill path on truncated reads, and sweeper coverage for the spill namespace.

### 2.4 Single tool schema query

The tool command gains a schema action that prints the input schema of one named tool. Unknown tool names return a usage error with a non-zero exit code, consistent with other CLI usage errors. Help text, argument parsing, and contract tests cover the new action. The list action remains the discovery surface for agents that need the whole table at once. Acceptance is a schema query that matches the corresponding list entry and an error on unknown tool names.

## 3. Explicitly out of scope

Persistent shell sessions and remote semantic indexing are not implemented. Command tools remain single-shot execution without cross-call environment retention, and symbol level queries remain grep based search. Any degraded markers for those capabilities belong on the `wf-agent` proxy layer, not in the `ssh-wrapper` result envelope.

## 4. References

* `wf-agent` `docs/plan/remote-tool-integration-design.md`
* `docs/plan/wf-agent-integration-plan.md`
* `docs/plan/remote-tool-remaining-plan.md`
* `docs/plan/remote-tool-integration-readiness-fixes.md`
* `docs/plan/remote-tool-execution-plan.md`
