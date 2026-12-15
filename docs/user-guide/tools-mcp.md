# Tools and MCP

`ssh-wrapper tool` exposes a fixed set of remote operations as structured JSON
calls so an agent can drive a host without hand-building SSH commands.
`mcp-serve` publishes the same operations over the Model Context Protocol.

## Tool surface

| Tool | Risk | Purpose |
|---|---|---|
| `exec` | execute | Run a shell command |
| `read_file` | read only | Read a remote file |
| `list_dir` | read only | List a remote directory |
| `stat` | read only | Show metadata for a path |
| `grep` | read only | Search files with `grep -rn` |
| `glob` | read only | Find files by name pattern |
| `write_file` | write | Write text to a file |
| `remove` | write | Remove a file or directory |
| `upload` | write | Upload a local file or directory |
| `download` | write | Download a remote file or directory |
| `apply_patch` | write | Apply a unified diff |

Shell-backed tools depend on programs on the remote host: `grep` needs `grep`
(GNU grep for `--include`), `glob` and `list_dir --recursive` need `find`, and
`apply_patch` needs `patch`. When such a program is missing the tool fails with
the `remote_tool_missing` error code (exit 126/127 under the hood) and a hint
naming the program, instead of a bare `non_zero_exit`. File tools (`read_file`,
`write_file`, `stat`, non-recursive `list_dir`, `upload`, `download`, removing a
single file) use SFTP and need nothing installed remotely.

The table is defined once in `src/tool/definition.rs`. The authoritative list of
arguments per tool is the binary's own output:

```
ssh-wrapper tool list --json        # every tool with its JSON input schema
ssh-wrapper tool schema <tool>      # one schema
```

## tool actions

| Action | Notes |
|---|---|
| `list` | Prints the tool table and input schemas |
| `run <tool>` | Executes one tool against a connection |
| `schema <tool>` | Prints one tool's input schema; unknown names are usage errors |

`run` options: `--conn`/`--connection`/`-c <name>` (required), `--args-stdin`,
`--json`, `--dry-run`, `-t/--timeout <ms>`, `--max-output-bytes <n>`,
`--config <path>`, `--insecure-skip-host-key`.

Tool arguments are accepted **only** through `--args-stdin` as a JSON object, so
payloads never appear in process tables. Empty or absent input means an empty
object.

Timeout precedence: `--timeout`, then the argument object's `timeout_ms`, then
`30000`. A timed-out pooled call drops its session instead of returning it to
the pool.

`--dry-run` validates the tool, the arguments, and the policy without executing.
For `apply_patch` it additionally checks whether the patch applies.

## Result contract

`tool run` exits `0` when the invocation itself succeeded — including when the
tool failed. Inspect `success` in the JSON result:

```
{ success, tool, exitCode, stdout, stderr, data, error,
  durationMs, truncated, retryCount, outputPath? }
```

`--json` returns that object; without it the CLI prints a readable rendering.
Output beyond `--max-output-bytes` (default 1 MiB) is truncated and preserved in
a spill file whose path is reported as `outputPath` (tool reads spill to
`ssh-wrapper-tool-*.log`, command output to `ssh-wrapper-exec-*.log`; spill files
are created owner-only on unix).

## Policy

A tool call is allowed only if the connection names it in `toolAllowlist`; an
empty or missing allowlist denies every tool. `toolDenylist` removes entries and
`toolRemoteRoots` restricts path arguments to the listed roots. When remote roots
are configured, path arguments must be absolute or `~/`-relative and normalise
inside a root; bare relative paths are rejected. Shell-backed tools (`exec`,
`grep`, `glob`) additionally pass through the connection's command policy.

## mcp-serve

| Option | Meaning |
|---|---|
| `--transport stdio\|http` | `stdio` (default) or streamable HTTP on `/mcp`; `streamable-http` and `streamable_http` are accepted spellings |
| `--host <host>` | HTTP bind host, default `127.0.0.1`; loopback only |
| `--port <port>` | HTTP bind port, default `9100` |
| `--profile readonly\|full` | `readonly` (default) exposes read-only tools; `full` exposes everything subject to `--allow-tools` |
| `--allow-tools <a,b,c>` | Intersected with the profile's tool set |
| `--config <path>` | Config file path |

The MCP surface is generated from the same tool table: each tool's input schema
gains the `connection` argument at runtime, and capability follows the tool's
risk level (`read` for read-only tools, `write` for write and execute tools).
There are no hand-written MCP argument types.

HTTP mode refuses non-loopback bind addresses and requires every request to
carry a loopback `Host` header. In stdio mode the protocol owns stdout and logs
go to stderr; `--host`/`--port` are ignored with a warning. Unknown
`--transport` and `--profile` values are rejected rather than silently falling
back.

MCP tool calls run through the same background daemon as `tool run`, so
repeated calls reuse pooled SSH connections instead of performing a fresh
handshake per call. When the daemon is unavailable the server falls back to a
dedicated connection for that call and logs a warning on stderr; tool
semantics, result shapes, and timeouts are identical on both paths.
