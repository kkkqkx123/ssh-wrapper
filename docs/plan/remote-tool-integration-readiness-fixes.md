# Remote Tool Integration Readiness Fixes

> Date: 2026-12-05
> Baseline: `ssh-wrapper` main `f702af7` (v0.5.0, tool framework + daemon tool channel + `mcp-serve` landed)
> Counterpart: `wf-agent` `docs/plan/remote-tool-integration-design.md`
> Prior docs: `docs/plan/remote-tool-execution-plan.md`, `docs/plan/wf-agent-integration-plan.md`, `docs/plan/remote-tool-remaining-plan.md`

This document describes the delta required to make `ssh-wrapper` safe to integrate, and is implemented in the same change. No `wf-agent` changes are included.

## 1. Goal

Make `tool list/run --json` a stable contract that `wf-agent` can call in explicit mode, with fail-closed authorization, correct `dry_run` behavior, and no poisoned pooled sessions. MCP stays available but remains an enhancement path; this change only fixes its error signalling, not its architecture.

## 2. Gaps fixed in this change

1. Dry run through the daemon actually executes. The CLI builds a dry run context for direct connections but the daemon request carries no dry run flag, so the daemon branch executes.
2. Authorization is fail-open. Empty allow and deny lists mean unrestricted, and relative paths bypass remote root checks. The design requires fail-closed.
3. Patch dry run never validates the patch. The generic dry run early return runs before dispatch, so the patch applicability check inside the patch tool is unreachable.
4. A timed out pooled tool call keeps the broken session. The execute path reconnects, the tool path reinserts the same session.
5. Output budget is fixed. The tool context always uses one mebibyte, with no CLI or daemon override.
6. Contract shape drifts. Empty `stdout`/`stderr` are omitted, so callers cannot rely on the fields being present.
7. MCP failure is invisible at the protocol level. Every tool call returns a success envelope even when the tool result reports failure.

## 3. Changes

### 3.1 Dry run and output budget propagation

* Daemon request gains two optional fields: dry run flag and output byte budget. Absent fields keep the previous defaults.
* `tool run` forwards its own dry run flag and output budget to the daemon request.
* The daemon tool branch builds the tool context from the request fields instead of defaults.
* `tool run` gains an output budget flag. When absent, the existing one mebibyte default applies. A per-call `timeout_ms` inside `--args` continues to override the `--timeout` flag, as before.

### 3.2 Fail-closed tool authorization

* An empty tool allow list now means no tool is allowed. A connection must explicitly list a tool to enable it. The deny list and remote roots further restrict the allowed set.
* When remote roots are configured, every path bearing argument must be an absolute or home relative path normalized under one of the roots. Bare relative paths (including explicit dot) are rejected because containment cannot be proved without a known remote working directory. Calls without a path argument are unaffected.
* Absolute and home relative paths are normalized for dot segments and duplicate separators before prefix comparison, so `..` escapes are rejected.
* The example config enables the full built-in tool set on the documented connection so the example remains usable under fail-closed semantics.

### 3.3 Patch dry run validation

* The generic dry run shortcut no longer applies to the patch tool. All other tools keep the lightweight dry run response. The patch tool runs its existing check path: upload the patch to a temporary file, run the remote dry run check, clean up, and report whether the patch applies, without applying it.

### 3.4 Pooled session hygiene for tool calls

* A timed out tool call disconnects the pooled session and does not return it to the pool. The next request establishes a fresh connection. Successful calls keep the existing reuse behavior.
* A short audit line (tool, connection, duration, success, error code when present) is emitted on the daemon standard error path for tool calls, matching the existing human readable logging style.

### 3.5 Stable result envelope

* `stdout` and `stderr` are always serialized, even when empty. Optional fields (`exit_code`, `data`, `error`, `output_path`) keep their existing omission behavior.
* Contract tests assert unknown tool, invalid parameters, denied policy, and non-zero remote exit all return a failure envelope with process exit zero.

### 3.6 MCP error signalling

* The MCP handler maps a failed tool outcome to a protocol level error envelope carrying the full tool result payload, so clients can branch on the error flag instead of parsing text. Successful outcomes keep the existing success shape.

## 4. Acceptance

* `tool run ... --dry-run` via daemon returns a dry run payload and changes nothing remotely.
* A connection without an explicit tool allow list rejects every `tool run` with `policy_denied`.
* Relative paths are rejected when remote roots are configured; absolute escapes with `..` are rejected.
* `tool run apply_patch --dry-run` reports patch applicability without applying.
* A timed out daemon tool call does not poison the next call on the same connection.
* `tool run --json` always contains `stdout` and `stderr` string fields.
* MCP `tools/call` failure sets the protocol error flag and preserves the stable error code.

## 5. Explicitly deferred

* Single sourcing MCP input schemas from the CLI tool definition table. A parity test guards the name sets; full unification stays future work.
* HTTP host header validation for streamable HTTP mode. The server still defaults to loopback binding.
* Full audit persistence and output spill reclamation. Spill files remain caller owned; only the inline audit line is added here.
* `tool schema` subcommand. `tool list --json` remains the single discovery surface.
* Persistent shell sessions and remote semantic indexing. Both stay downgraded per the prior remaining plan.

## 6. References

* `wf-agent` `docs/plan/remote-tool-integration-design.md`: explicit and proxy modes, path mapping, error mapping.
* `docs/plan/wf-agent-integration-plan.md`: CLI contract约定来源.
* `docs/plan/remote-tool-remaining-plan.md`: R1-R7 scope this change partially completes.
* `docs/plan/remote-tool-execution-plan.md`: tool layer overall design.
