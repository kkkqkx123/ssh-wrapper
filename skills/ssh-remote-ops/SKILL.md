---
name: ssh-remote-ops
description: |
  Use the ssh-wrapper binary to operate remote hosts safely: run remote commands, read/write and
  transfer files, search the remote filesystem, sync/deploy projects by profile, or expose remote
  tools to AI Agents as an MCP service.
  Trigger when the user needs to connect to or operate a remote server (SSH), upload/download files
  to a server, run remote commands, deploy/sync a project to a remote host, forward local ports,
  or configure/use ssh-wrapper.
  Trigger words: ssh-wrapper, remote exec, remote server, SSH command, upload to server, download
  remote file, remote file operations, sync deploy, remote deploy, mcp-serve.
allowed-tools: Bash(ssh-wrapper:*) Bash(echo:*) Bash(which:*)
---

# ssh-remote-ops

Operate remote hosts through `ssh-wrapper`. It is a JSON-config-driven SSH wrapper: credentials
live only in the config file and never appear on the command line; a background daemon pools
connections so repeated calls do not re-handshake.

## Authoritative source

When this Skill disagrees with the actual binary, the binary wins:

- `ssh-wrapper help <command>` — built-in command reference
- `ssh-wrapper tool list --json` — live tool table and input schemas
- `docs/user-guide/` in the repo plus `example.config.json` / `example.sync.json`

## Step 1: Environment check

1. Confirm the binary exists: `which ssh-wrapper` or `ssh-wrapper -v`.
   If absent: when inside the project source tree, build with `cargo build --release` and add
   `target/release/ssh-wrapper` to PATH or call it by full path; otherwise tell the user to install.
2. List available connections: `ssh-wrapper list` (always a JSON array with name/host/port/username).
3. No connections or empty list → guide configuration:
   - `ssh-wrapper init-config [--config <path>] [--force]` to generate an example config;
   - edit `<config dir>/config.json`, fill in host/port/username and an auth method
     (`privateKey` or `passwordRef` referencing encrypted secrets, no plaintext passwords);
   - full field and security-policy details in [references/cli-commands.md](references/cli-commands.md).

## Step 2: Choose an interface

| Need | Use |
|---|---|
| One-off command (status check, log tail, service restart) | `exec` |
| Single file/directory upload or download | `upload` / `download` |
| Multi-step structured remote ops (read/write/search/edit files, apply patches) | `tool run <tool> --args-stdin` |
| Project-level sync/deploy (bundle/incremental/artifact) | `sync` |
| Expose remote tools to an Agent as an MCP service long-term | `mcp-serve` |
| Local port forwarding | `forward` |
| Interactive manual debugging | `shell` (needs TTY; Agents must not invoke) |

Interface details: CLI in [references/cli-commands.md](references/cli-commands.md),
tool interface in [references/tool-interface.md](references/tool-interface.md),
sync in [references/sync-deploy.md](references/sync-deploy.md),
MCP in [references/mcp-integration.md](references/mcp-integration.md).

## Step 3: Execution and result reading

- `exec`: a non-zero remote exit code is reported as a local error (message includes
  stdout/stderr/exit code); exit code 0 = success.
- `tool run`: **exit code is always 0 as long as the invocation itself succeeds**; you must read
  the JSON `success` field to judge tool success/failure; when `truncated=true`, the full output
  is in the spill file pointed to by `outputPath`.
- `sync`: exit code `4` = concurrency conflict (local lock/remote lease/baseline change); run
  `status` or `--dry-run` to diagnose before retrying.
- `shell` passes through the remote exit code.

## Hard constraints

1. **Arguments never enter the process table**: `tool run` tool arguments can only be passed as a
   JSON object on stdin via `--args-stdin` (e.g.
   `echo '{"command":"uptime"}' | ssh-wrapper tool run exec -c <conn> --args-stdin --json`).
2. **Fail-closed**: a connection's `toolAllowlist` missing or empty = deny all tool calls.
   On rejection, inspect the config; do not reshape commands to bypass policy.
3. **Remote roots**: when `toolRemoteRoots` is configured, path arguments must be absolute or
   `~/`-relative; bare relative paths are rejected.
4. **Timeouts**: default 30 s; add `-t <ms>` (CLI) or `timeout_ms` (tool arg) for long tasks.
   Pooled uploads/downloads cap at 24 h; downloads under `--no-cache` have no total timeout.
5. **Output truncation**: default 1 MiB retained; the remainder is written to the spill file
   reported by `outputPath`; read that file when the complete output is needed.
6. **Dangerous deletes**: sync's `delete: mirror` deletes remote files not present locally
   (can clear bundle leftovers), requires explicit `--allow-delete`, and the delete prompt
   needs `--yes`; run `--dry-run` first to see the list. `dry-run` makes no remote changes
   and runs no hooks.
7. **Global option placement**: `tool`/`sync`/`mcp-serve` options may appear anywhere; other
   commands (`list`/`exec`/`upload`/`download`/`shell`/`forward`/`stop-daemon`) require global
   options before positional arguments.
8. **Quoting semantics**: JSON escaping is not shell escaping for remote commands; when building
   remote shell commands, wrap user values in single quotes to avoid injection and word splitting.
9. **Command policy**: `commandWhitelist` (regex, must match) and `commandBlacklist` (regex,
   must not match) apply to the whole command string; `exec` and shell-type tools
   (exec/grep/glob) are all subject to them. Rejected means rejected — do not try to reshape
   around it.
10. **First connection**: host keys are trust-on-first-use recorded in
    `<config dir>/known_hosts.json`; a key mismatch fails with handling guidance.
    `--insecure-skip-host-key` is debugging-only and must not be used in normal flow.

## Resource navigation

| File | Content |
|---|---|
| [references/cli-commands.md](references/cli-commands.md) | All CLI commands, global options, config file, exit codes, troubleshooting |
| [references/tool-interface.md](references/tool-interface.md) | `tool list/run/schema`, 11 tool schemas, result contract, policy |
| [references/sync-deploy.md](references/sync-deploy.md) | Sync modes, profile schema, delete/verify/concurrency, deploy recovery |
| [references/mcp-integration.md](references/mcp-integration.md) | `mcp-serve` stdio/HTTP, readonly/full profiles, Agent integration |
