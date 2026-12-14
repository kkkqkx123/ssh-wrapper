# CLI Command Reference

Run `ssh-wrapper help <command>` for the binary's built-in reference (the binary is authoritative when they disagree).

## Global options

| Option | Meaning |
|---|---|
| `--config <path>` | Config file path (default `~/.agent-ssh-cli/config.json`, or `$AGENT_SSH_CONFIG`) |
| `--no-cache` | Bypass the daemon, create a fresh SSH connection each time |
| `--cache-ttl <ms>` | Daemon connection-pool TTL (default 180000) |
| `--insecure-skip-host-key` | Skip host-key verification (insecure, debugging only) |
| `-h` / `--help`, `-v` / `--version` | Help / version |

- The `--name=value` form works everywhere; values may contain `=`.
- A field is filled either positionally or by name, never both and never twice.
- Commands reject switches they do not honour instead of ignoring them: `list`/`stop-daemon`
  reject `--no-cache`/`--cache-ttl`/`--insecure-skip-host-key`; `shell`/`forward` reject the
  first two; `sync` rejects `--no-cache`/`--cache-ttl` (sync always uses a dedicated connection).
- Legacy aliases: `sshls`/`sshx`/`sshupload`/`sshdownload` map to `list`/`exec`/`upload`/`download`.

## init-config

`ssh-wrapper init-config [--config <path>] [--force]`

Generate a config file from the embedded example (no source checkout needed). Existing files
are preserved unless `--force`.

## list

`ssh-wrapper list` — always prints a JSON array (name/host/port/username); does not accept `--json`.

## exec

```bash
ssh-wrapper exec [global options] -c <connection> [--command <cmd> | --command-file <path>]
                 [-d <remote dir>] [-t <ms>] [--pty|--no-pty] [command]
```

- The command may be positional or via `--command`; use `--command-file <local file>` for multi-line scripts.
- `-d` changes directory before execution; default timeout 30000 ms.
- A non-zero remote exit code is reported as a local error whose message includes stdout, stderr, and exit code.
- Subject to the connection's `commandWhitelist`/`commandBlacklist` regex policy.
- Examples:
  ```bash
  ssh-wrapper exec myserver "uptime"
  ssh-wrapper exec -c myserver -d /var/log "tail -n 20 app.log"
  ssh-wrapper exec --command-file ./deploy.sh myserver
  ```

## upload / download

```bash
ssh-wrapper upload   [global options] -c <connection> -l <local path> -r <remote path>
ssh-wrapper download [global options] -c <connection> -r <remote path> -l <local path>
```

- Recursive directory transfer; missing parent directories are created automatically.
- Uploads use 1 MiB chunks, first write `<remotePath>.part`, verify size, then atomically rename;
  interrupted uploads resume from the already-transferred offset on retry; uploads skip `*.part` and `*.part.meta`.
- Under the daemon path the transfer total cap is 24 h (not affected by exec's 30 s default timeout);
  pooled downloads report progress on stderr; downloads under `--no-cache` have no total timeout.
- Local paths must satisfy the connection's `allowedLocalPaths` (empty array = unrestricted).

## shell

`ssh-wrapper shell -c <connection> [-d <dir>]` — interactive session on a dedicated connection,
requires a local TTY; Unix only (explicit error on Windows); command policy does not apply;
passes through the remote exit code. Agents must not invoke this.

## forward

`ssh-wrapper forward -c <connection> -L <local port>:<target port>` (three-segment form
`-L <local port>:[<target host>:]<target port>` reaches any host on the remote side). `-L` may
repeat; alias `--local`; listens on 127.0.0.1; Ctrl-C stops. `-R`/`-D` are not supported.

## tool / mcp-serve

`ssh-wrapper tool` (`list` / `run` / `schema`) and `ssh-wrapper mcp-serve` are the
structured interfaces for Agents; see [tool-interface.md](tool-interface.md) and
[mcp-integration.md](mcp-integration.md).

## stop-daemon

`ssh-wrapper stop-daemon` — stop the background daemon bound to the resolved config path.

## Exit codes

| Code | Meaning |
|---|---|
| 0 | Success (`tool run` counts as success when the invocation itself succeeds; tool success/failure is in the JSON `success` field) |
| 1 | General error |
| 4 | Sync concurrency conflict (local lock, remote lease, or baseline change) |

## Config file

Path: `~/.agent-ssh-cli/config.json` (overridable via `--config` or `AGENT_SSH_CONFIG`).
One object per connection; common fields:

| Field | Description |
|---|---|
| `name` / `host` / `port` / `username` | Connection identity (`name` is the value passed to `-c`) |
| `privateKey` / `passphrase` | Key-based authentication |
| `password` / `passwordRef` | Password authentication; `passwordRef: "ssh-wrapper:<connection name>"` references an encrypted password in `<config dir>/secrets.json` (key stored alongside as `secret.key`). Encryption only guards against casual plaintext inspection, not strong at-rest encryption |
| `jumpHost` | Jump-host connection name (chainable) |
| `socksProxy` | e.g. `socks5://127.0.0.1:1080` |
| `pty` | Boolean, whether to request a PTY on every exec |
| `keepaliveIntervalSecs` | Keepalive interval |
| `allowedLocalPaths` | Local path allowlist touched by transfer/sync; empty = unrestricted |
| `commandWhitelist` / `commandBlacklist` | Remote-command regex allow/deny lists applied to the whole command string; whitelist must match and blacklist must not; does not apply to interactive shells |
| `toolAllowlist` / `toolDenylist` | Tool admission; **missing or empty allowlist = deny all tools** |
| `toolRemoteRoots` | Restrict tool path arguments to the listed roots; paths must be absolute or `~/`-relative |

Other files: `<config dir>/known_hosts.json` (TOFU host-key fingerprints, SHA-256),
`secrets.json` + `secret.key`, `sync.json` (sync profiles), `locks/` (local sync locks).

Host keys are recorded on first connection; a mismatch fails with mitigation guidance.
The daemon auto-reloads when the config file changes; no restart needed after edits.

## Common error troubleshooting

- `exec` errors include stderr/exit code → fix the command per the message; policy rejection states the reason explicitly.
- Interrupted transfers → retry the same command to resume (uploads).
- Connection timeout/hang → run `ssh-wrapper stop-daemon` then retry; on suspected host-key change,
  follow the `known_hosts.json` error guidance rather than casually adding `--insecure-skip-host-key`.
