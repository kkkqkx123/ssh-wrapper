# Tool JSON Interface

`ssh-wrapper tool` exposes remote operations as structured JSON calls so Agents need not
hand-build SSH commands. `mcp-serve` publishes the same tools (see [mcp-integration.md](mcp-integration.md)).

## Actions

| Action | Description |
|---|---|
| `ssh-wrapper tool list [--json]` | List the tool table and input schemas (authoritative source) |
| `ssh-wrapper tool run <tool> -c <connection> [options]` | Run a tool |
| `ssh-wrapper tool schema <tool>` | Print a single tool's schema |

`run` options: `--conn/--connection/-c <name>` (required), `--args-stdin`, `--json`,
`--dry-run`, `-t/--timeout <ms>`, `--max-output-bytes <n>`, `--config <path>`,
`--insecure-skip-host-key`.

## Invocation

Tool arguments can **only** be passed as a JSON object on stdin via `--args-stdin`
(arguments never enter the process table); empty input = empty object. Always add `--json`
for programmatic reading:

```bash
echo '{"command":"uptime"}' | ssh-wrapper tool run exec -c myserver --args-stdin --json
echo '{"path":"/var/log/app.log"}' | ssh-wrapper tool run read_file -c myserver --args-stdin --json
```

Timeout precedence: `--timeout` > `timeout_ms` inside the argument object > default 30000 ms.
A pooled call that times out discards the session instead of returning it to the pool.

`--dry-run` validates the tool name, arguments, and policy without executing; for
`apply_patch` it also checks that the patch can be applied.

## Tool table (11 tools)

| Tool | Risk | Required params | Optional params |
|---|---|---|---|
| `exec` | execute | `command` | `directory`, `pty` (default false), `timeout_ms` |
| `read_file` | read_only | `path` | `max_bytes` |
| `write_file` | write | `path`, `content` | `create_dirs` |
| `list_dir` | read_only | `path` | `recursive` (default false) |
| `stat` | read_only | `path` | — |
| `remove` | write | `path` | `recursive` |
| `grep` | read_only | `pattern` | `path` (default `.`), `glob` (e.g. `*.rs`, --include) |
| `glob` | read_only | `pattern` | `path` (default `.`) |
| `upload` | write | `local_path`, `remote_path` | — |
| `download` | write | `remote_path`, `local_path` | — |
| `apply_patch` | write | `path`, `patch` | `strip` (`patch -p<n>`, default 1) |

- `grep` = remote `grep -rn`; `glob` = remote `find -name`. Both are shell-type tools and,
  like `exec`, are subject to the connection's command policy.
- `write_file` creates or truncates a file; `apply_patch` applies a unified diff (git diff
  format), with `path` being the directory where the patch is applied.
- The accurate schema is the live output of `ssh-wrapper tool schema <tool>`.

## Result contract

`tool run`'s exit code indicates only whether the **invocation itself** succeeded (always 0
on success, even if the tool failed internally); tool success/failure must be read from the
JSON `success` field:

```json
{ "success": true, "tool": "exec", "exitCode": 0, "stdout": "...", "stderr": "",
  "data": null, "error": null, "durationMs": 123, "truncated": false,
  "retryCount": 0, "outputPath": null }
```

- `stdout`/`stderr` are always present.
- When output exceeds `--max-output-bytes` (default 1 MiB), `truncated=true` and the full
  content is written to the spill file pointed to by `outputPath` (tool read spills are
  `ssh-wrapper-tool-*.log`, command output spills are `ssh-wrapper-exec-*.log`; owner-only
  on Unix). Read that file when the complete output is needed.
- Without `--json`, the CLI prints a human-readable rendering suited to manual inspection,
  not programmatic parsing.

## Policy (fail-closed)

| Config | Behaviour |
|---|---|
| `toolAllowlist` | **Missing or empty = deny all tool calls**; the tool must be in the list |
| `toolDenylist` | Removed from the allowlist on top of that |
| `toolRemoteRoots` | Restrict path arguments: must be absolute or `~/`-relative and, once normalized, fall under one of the roots; bare relative paths are rejected |
| Command policy | Shell-type tools (`exec`, `grep`, `glob`) additionally pass `commandWhitelist`/`commandBlacklist` checks |

When a call is rejected by policy: inspect the connection config and adjust the allowlist as
needed (this is a user decision); do not reshape the command to bypass it.

## Typical usage

- Explore remote structure: `list_dir` → `stat` → `read_file`; `stat` large files first, then set `max_bytes`.
- Search code/logs: `grep` (content) or `glob` (filenames), narrowing the directory with `glob`.
- Modify remote files: small changes via `write_file` (full overwrite); structured edits via
  `apply_patch` (validate first with `--dry-run`); binary or large files via `upload`.
- Delete: use `remove` with care; directory deletion requires `recursive: true`.
- Transfer files: single files/small directories via `upload`/`download`; whole project trees via `sync`
  (see [sync-deploy.md](sync-deploy.md)).
