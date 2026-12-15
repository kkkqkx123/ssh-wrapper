# ssh-wrapper

Single-crate Rust binary; all source lives in `src/`. User-facing surface —
commands, options, config fields, sync profile schema, tool schemas — is
documented in `docs/user-guide/`, and the binary's own help output is
authoritative for it. Do not restate command surfaces in this file.

## Architecture

| Module | Role |
|---|---|
| `main.rs` | Entrypoint, command dispatch, help strings |
| `args.rs` | Hand-rolled argument parsing shared by the commands |
| `config.rs` | Config loading/validation, encrypted secrets, command policy |
| `ssh.rs` | russh client, SOCKS5 proxy, SFTP, host-key callback |
| `known_hosts.rs` | Trust-on-first-use host key store |
| `daemon.rs` | Connection-pooling daemon over IPC sockets (unix/windows split) |
| `transfer.rs` | File and recursive directory transfer with resume |
| `shell.rs` | Interactive remote shell (unix only) |
| `forward.rs` | Local port forwarding |
| `manifest.rs` | Sync manifest, glob filter, local scan, git change set, diff |
| `bundle.rs` | Tar package build/deploy, archive safety scan, overlay/swap |
| `sync/` (`mod`, `profile`, `lock`, `remote`, `modes`, `hooks`, `summary`) | Sync entrypoint, profile config, lease protocol, remote file ops, mode orchestration |
| `tool.rs`, `tool/` | Tool table, policy, executor, CLI action, result rendering |
| `mcp.rs`, `mcp/` | MCP transport, handler, profile-to-capability mapping |
| `utils.rs` | Path helpers, timeouts, file locking, remote quoting |
| `error.rs` | `AppError` carrying a stable code and exit code |

## Rules

**Argument model**

- Parsing is hand-rolled; there is no argument framework. A new option needs a
  parser in `args.rs` or in the module that owns the command.
- Option/value normalization happens once at the entry, before dispatch. No
  subcommand re-implements it.
- A field is filled positionally or by name, never both and never twice.
- Commands reject switches they do not honour instead of ignoring them. Keep
  that behaviour when adding options.

**Security policy**

- Tool access is fail-closed: a missing or empty allowlist denies every tool,
  and the denylist plus remote-root restriction narrow it further. Never add a
  permissive default, and never let a tool bypass the command policy when it
  runs a shell command.
- Remote-root mode requires absolute or `~/`-relative, normalized path
  arguments; bare relative paths are rejected.
- Local paths touched by transfer and sync must pass
  `ensure_local_path_allowed`; an empty `allowedLocalPaths` means unrestricted.
- Command rules are regexes over the whole command string: a whitelist must
  match and the blacklist must not. They never apply to interactive sessions.
- The MCP server binds loopback only and requires a loopback `Host` header.
  Profile capability is derived from each tool's risk level.
- MCP tool calls go through the daemon connection pool first and only fall
  back to a dedicated connection when the daemon is unavailable.
- MCP tool schemas are generated from the tool table at runtime, including the
  injected connection argument. Do not hand-write them.
- Secrets encrypt with a key stored beside them in the config directory, so the
  protection is against casual plaintext inspection only — never describe it as
  strong at-rest encryption.

**Connections and daemon**

- Host keys are verified trust-on-first-use against the config directory store;
  fingerprints are SHA-256 via `public_key.fingerprint(HashAlg::Sha256)` because
  the vendored `ssh-key` requires the explicit algorithm. Unknown hosts are
  recorded, mismatches fail with mitigation instructions.
- The insecure host-key override must cross the daemon boundary through the
  request field; a hardcoded default silently defeats it.
- The daemon pools connections and reloads config when the file changes.
  Interactive shell, port forwarding, and sync always open a dedicated
  connection — they are TTY-bound or long-running and must not inherit pool
  timeouts. Do not route them through the pool.
- Daemon retry keys on the structured `daemon-connection-closed` error code
  produced by `read_daemon_response` (`AppError::is_daemon_connection_closed`);
  never match on the message text.
- Ping health checks read the framed response and require a matching daemon
  version; a stale daemon is replaced instead of reused.
- The daemon serves each client connection on its own thread; the state lock
  guards pool mutation, config reload, and entry checkout only, and never
  spans remote execution. Requests for the same connection key serialize on a
  per-key guard across checkout→execute→put-back; different keys stay
  concurrent. Never wait on a per-key guard while holding the state lock.
- Daemon exec retry keys on the structured `exec-channel-open-failed` error
  code: only failures before the session channel opened are retried (the
  command cannot have reached the remote side). A failure after command
  dispatch — PTY/exec request or output reading — never retries, so
  non-idempotent commands cannot run twice.
- Pooled transfers run under `DAEMON_TRANSFER_TIMEOUT_MS`; they must not
  borrow the exec default timeout.
- Unix and Windows daemons are separate implementations; `interprocess` is a
  windows-only dependency and must not be imported unconditionally.
- Connections set a keepalive interval and no inactivity timeout. Do not
  reintroduce an inactivity timeout.

**Transfer and quoting**

- `utils::build_remote_exec` is the only place that builds the
  `cd -- '<dir>' && <cmd>` wrapper.
- Interpolate user-controlled values into remote commands only through the
  single-quote helper; use the tilde-preserving helper for `~/` paths and the
  SFTP path helper for SFTP calls. JSON quoting is not shell quoting.
- Uploads resume through a fixed `.part` name plus a size verification before
  rename; single-writer correctness comes from the locks, not from per-process
  temporary names.

**Sync**

- The remote manifest at the root drives incremental baselines and status and is
  excluded from scans and packages. Its mtime is milliseconds. Writes are atomic,
  and a corrupt manifest is an error with a rebuild hint — never an empty
  baseline.
- Excess-file deletion has three modes: none, git-tracked, and mirror. Mirror
  compares against the real remote tree, needs an explicit delete opt-in, skips
  preserved paths, and is the only mode that can remove bundle leftovers.
- Remote writes go through the atomic upload helper; the scratch predicate is
  the single source of truth for what scans and deletion must ignore. Stale
  scratch is reclaimed only while holding the remote lease, past its age limit.
- Mutating modes hold a local per-profile lock plus a remote lease; read-only
  modes hold neither. Baseline writes re-check the remote manifest fingerprint
  and abort on change. Conflicts exit `4` with a stable error code, and a
  timeout should be diagnosed with a read-only status run rather than a blind
  retry.
- Uploads are verified per the profile's verify mode; hooks run only after
  success, and dry-run performs no mutation and runs no hooks.
- `verified` in the sync summary is `true` only when the run actually performed
  the profile's verify step and it passed; `verify.mode=none` and `--dry-run`
  report `false` because nothing was verified.

**Bundle**

- `overlay` extracts into a scratch tree then merges into the live root, so a
  failed extraction never leaves the root half-overwritten; `swap` builds a new
  tree and renames it into place, carrying the lease and cleaning up a failed
  staging tree. `preserve` paths come from the old tree before a swap.
- Working-tree packaging applies tar excludes; ref packaging uses `git archive`,
  so untracked output never ships. Archive entry lists are validated before
  extraction.
- Building and deploying need `tar` on the remote host (plus `zstd`/`--zstd`
  support for `tar.zst`, which degrades `tar.zst -> tar.gz -> tar` when a
  compressor is missing on either end); build-time compression uses local
  `tar`/`gzip`/`zstd`. Post-deploy verification runs over SFTP metadata (or one
  `find | wc` for `verify.mode=count`), so it does not depend on remote
  `find`/`stat`/`awk`. A missing required remote tool fails with the structured
  `remote-tool-missing` error; a probe that cannot run reports a probe failure,
  never "tools missing". `delete=mirror` must fail hard when the remote lacks
  `find` rather than deleting nothing silently.

**Runtime and tooling**

- Blocking callers run async work through `utils::run_with_timeout`; the daemon
  and MCP server own their own runtimes. Windows file locking goes through the
  shared lock guard.
- Every tool path writes one audit line; oversized results spill to the tool or
  command temp prefix, and command spill files are created owner-only. The stale
  temp sweeper must keep matching those prefixes.
- Shell-backed built-in tools map remote exit 126/127 to the
  `remote_tool_missing` tool error so callers can distinguish "install it" from
  "your command failed"; `exec` is exempt because its 127 belongs to the user's
  own command.
- `Cargo.lock` is tracked; commit it with dependency changes.

## Maintenance

Record only invariants that are expensive to rediscover: silent-failure rules,
security policy, cross-module contracts, and platform constraints. Anything a
compiler or a single test reports does not belong here, and neither does
narrative about how a past bug was fixed. User-facing surface changes go to
`docs/user-guide/` in the same change.
