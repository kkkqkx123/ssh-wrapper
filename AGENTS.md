# ssh-wrapper

## Architecture

Single-crate Rust binary (`ssh-wrapper`, v0.5.0). All source lives in `src/`.

| Module | Role |
|---|---|
| `main.rs` | CLI entrypoint, command dispatch, help strings |
| `args.rs` | Custom arg parser (no clap — hand-rolled for JSON-friendly output) |
| `config.rs` | JSON config loading/validation, encrypted secrets (ChaCha20Poly1305) |
| `ssh.rs` | russh-based SSH client, SOCKS5 proxy, SFTP, host-key callback |
| `known_hosts.rs` | Host-key verification (TOFU) persisted in `known_hosts.json` |
| `daemon.rs` | Background daemon with connection pooling via IPC sockets |
| `transfer.rs` | Upload/download (file + recursive directory) with resume support |
| `shell.rs` | Interactive remote shell (`shell` subcommand, unix only) |
| `forward.rs` | Local port forwarding (`forward -L`, direct connection) |
| `manifest.rs` | Sync manifest, glob filtering, local scan, git change set, manifest diff |
| `bundle.rs` | tar package build/deploy, archive safety scan, overlay/swap, BUILD_INFO |
| `sync.rs` | `sync` subcommand, profile config, incremental/artifact/status orchestration |
| `utils.rs` | Path helpers, timeouts, file locking, quoting, `ConfigSnapshot` |
| `error.rs` | `AppError` newtype + `AppResult<T>` alias |

## Key Gotchas

- **Host-key verification (TOFU)**: `RusshClient::check_server_key` verifies fingerprints against `<config dir>/known_hosts.json`. Unknown hosts are trusted and recorded; mismatches fail with mitigation instructions. `--insecure-skip-host-key` (global flag) bypasses it. Fingerprints are SHA-256 via `public_key.fingerprint(HashAlg::Sha256)` — russh vendors a forked `ssh-key` crate that requires the explicit `HashAlg` argument.
- **russh `Error::IO` spelling**: The variant is `russh::Error::IO` (all caps), not `Io`.
- **russh `Handle` is not `Clone`**: `forward.rs` wraps the session in `Arc<Handle<RusshClient>>` and cannot call `disconnect` afterwards — forwarding exits without an explicit disconnect (the connection dies with the process).
- **Recursive async fn must be boxed**: `download_dir_recursive` in `transfer.rs` wraps its recursive call in `Box::pin(...).await`. Removing the pin breaks compilation (E0733).
- **Directory transfer**: `upload_path_async`/`download_path_async` dispatch on file vs directory. Uploads skip `*.part` / `*.part.meta`. Downloads have no overall timeout (progress goes to stderr); `download_file`'s `timeout_ms` parameter is kept for API compatibility but unused.
- **Platform-conditional daemon**: `daemon.rs` has separate `#[cfg(unix)]` and `#[cfg(windows)]` `run_daemon` implementations. Unix uses `UnixListener`/`UnixStream`; Windows uses `interprocess::local_socket` named pipes. Socket path is derived by replacing `\\`, `/`, and `:` with `-` on Windows.
- **`--no-cache` flag**: Bypasses the daemon entirely, making a fresh SSH connection per command. Use this when debugging connection issues — it isolates from daemon state.
- **`shell` and `forward` never use the daemon**: Both open a dedicated direct connection. `shell` requires a local TTY (raw mode via termios, unix only; Windows returns an explicit error) and forwards SIGWINCH via `channel.window_change`.
- **`interprocess` is Windows-only**: It's in `[target.'cfg(windows)'.dependencies]`. Do not import it unconditionally.
- **Encrypted secrets**: Passwords are stored in `secrets.json` (next to config), encrypted with a per-config `secret.key`. Passwords in the main config are auto-migrated to encrypted form on first access. `passwordRef` fields use the `ssh-wrapper:` prefix.
- **Command security**: `commandWhitelist` and `commandBlacklist` are validated as regexes against the command string. Both are optional; when present, the command must match whitelist AND not match blacklist. They are not applied to interactive shells.
- **Custom arg parsing**: `args.rs` manually parses CLI args — no external parser. Adding new flags requires updating `parse_global_args` or the subcommand-specific parsers (`shell.rs`/`forward.rs` reuse `args.rs` helpers).
- **Keepalive**: Connections set `keepalive_interval` (config key `keepaliveIntervalSecs`, default 15s) and no `inactivity_timeout` — long-running commands no longer get cut at 30s.
- **Daemon auto-exit**: The daemon exits after 180s of inactivity with no active connections. It also reloads config on each request if the file changed.
- **Async runtime**: `tokio` runtime is created per-call via `utils::run_with_timeout` for blocking callers. The daemon runs its own async context. tokio features include `macros`, `io-std`, and `signal` (needed by `shell.rs`).
- **Daemon retry sentinel**: `daemon.rs` matches the literal error string `"Daemon connection closed unexpectedly"` (produced by `read_daemon_response` on EOF) to decide whether to retry a request against a freshly spawned daemon. Keep both occurrences identical if you change it.
- **No `Cargo.lock` committed**: It's in `.gitignore`. Dependencies are pinned in `Cargo.toml` instead.
- **Design docs**: Feature designs live in `docs/plan/` (`ssh-enhancement-plan.md` covers v0.4.0 work, `project-sync-plan.md` covers the v0.5.0 sync layer, `sync-issues-and-fixes.md` is the merged sync fix review, `sync-concurrency-lock-design.md` is the next-phase concurrency/locking design).
- **Project sync profiles**: `sync` reads `<config dir>/sync.json` (override with `--sync-config`), not `config.json`. Profiles reference a connection by name and never store credentials. See `example.sync.json` and `docs/plan/project-sync-plan.md`.
- **`sync` never uses the daemon**: like `shell`/`forward`, it opens a dedicated connection because bundles are long-running and must not share pool TTL/timeouts.
- **Remote quoting**: use `utils::shell_single_quote` for any user-controlled value interpolated into a remote command. `shell_json_quote` was removed because JSON double quotes still allow `$()`/backtick expansion in the remote shell. Use `shell_remote_path` for `~/` paths (single quotes suppress tilde expansion) and `sftp_path` for SFTP calls (`~/x` becomes `x`, which SFTP resolves against the login home).
- **`allowedLocalPaths` is enforced** in `upload`/`download` (direct and daemon paths) and in `sync` via `ensure_local_path_allowed`. Empty list means unrestricted.
- **bundle strategies**: `overlay` extracts in place (keeps `target/` warm caches), `swap` builds a new tree then renames root to `root.prev` (board-style rebuild). `preserve` paths are copied from the old tree before the swap; when `preserve` is non-empty the post-swap check is `count >= expected` and size verification is skipped.
- **bundle ref**: `worktree` (default) packs the working tree with tar excludes; `HEAD`/any git ref uses `git archive` so untracked build artifacts never enter the package. Tar excludes are not applied in ref mode because the ref only contains tracked files.
- **Non-git bundles**: the package `sha` falls back to a 12-char hash of the generated tar contents, so package names remain unique.
- **Archive safety**: remote `tar -tf` output is validated before extraction; absolute paths, `..`, and `-`-prefixed entries are rejected.
- **incremental delete modes**: `none` (default), `tracked` (only git-recorded deletions), `mirror` (remote matches the local scan of the real remote tree; requires `--allow-delete` and skips `preserve` paths).
- **sync manifest**: `.ssh-wrapper-sync.json` lives at the remote root and is excluded from scans/bundles. It drives `incremental` manifest baselines and `status`. Writes are atomic (`.tmp` + SFTP rename, falling back to remove+rename for servers without POSIX overwrite rename); a corrupted manifest surfaces an error with rebuild instructions instead of silently degrading to an empty baseline. In git mode the written manifest is converged to `previous.keys ∪ puts` so it only claims files actually present remotely.
- **Legacy aliases**: `sshls`/`sshx`/`sshupload`/`sshdownload` are now registered in `main.rs` dispatch, matching the help text.
- **sync verification**: after `incremental`/`artifact` uploads every file is verified via SFTP `metadata` (`verify.mode`: `none` skips, `count` checks existence, `count+size` also compares sizes; failure aborts the sync). `SyncSummary.verification` reports the applied level; dry-run runs report `verified: false`. `verify.sample` hash sampling and rsync-style delta remain deferred. A failed sync can be repaired by re-running `incremental` (diff recomputes missing files); `post_commands` only run after all uploads succeed.
- **incremental remote hygiene**: after deletions, empty parent directories within `remoteRoot` are pruned bottom-up (non-empty dirs untouched). `ensure_remote_dirs` stats each level first and reports real creation failures instead of silently ignoring them. See `docs/plan/project-sync-fixes.md` for the full review findings.
- **sync dry-run**: `--dry-run` skips BOTH pre/post commands (`should_run_hooks`) and all mutating remote operations. Only reads (remote manifest fetch, zstd probe) still happen. See `docs/plan/sync-issues-and-fixes.md` for the fix rationale.
- **sync manifest precision**: manifest `mtime` is stored in **milliseconds**; `mtime_matches` in `manifest.rs` treats a millisecond value inside a legacy second value's one-second window as equal, so old remote manifests do not trigger a one-time full re-upload. Same-second edits with identical size are no longer missed.
- **sync globs are precompiled**: `PathFilter::new` returns `AppResult` and compiles include/exclude patterns once; `GlobSet` is used for `preserve`/`deny`. Empty patterns and `[`/`{` syntax (unsupported) fail validation in `SyncProfile::validate` before any execution — they are never silently ignored.
- **delete=mirror scans the real remote tree**: the delete set is computed from a remote `find . -type f` listing (`read_remote_file_set`) minus the local scan, skipping `preserve`, `.git`, `BUILD_INFO.txt`, `.ssh-wrapper-sync.json` and `*.tmp` — leftover files from overlay bundles are now deletable. It no longer requires an existing remote manifest baseline; it still requires `--allow-delete`. Warn users that files excluded locally but not preserved WILL be deleted.
- **SyncSummary.changed**: machine-readable "did anything change" flag (`--json`); incremental reports `changed=false` on an empty change set, `status` reports whether the diff is empty. `--if-changed` is the CI-friendly spelling.
- **sync CLI accepts `--opt=value`**: `parse_sync_args` splits `--opt=value` before parsing, so values starting with `-`/`--` have an escape hatch; `take_value` still rejects bare `--`-prefixed values to avoid swallowing flags.
- **swap failure cleanup**: if the remote extraction script fails, `deploy` removes the half-extracted `.ssh-wrapper-new.<sha>` staging dir before returning the error.
- **sync concurrency (local lock + remote lease + baseline CAS)**: `sync` holds `<config dir>/locks/sync-<profile>.lock` (non-blocking `flock` on unix, kernel32 `LockFileEx` on windows) for every mutating mode; a second process exits `4` with `{"error":"sync-lock-held",...}`. A remote lease `<remoteRoot>/.ssh-wrapper-sync.lock` (JSON `{holder,host,pid,tsMs,ttlSecs,nonce}`) covers cross-machine writers; it is acquired with `CREATE|EXCLUDE`, refreshed at checkpoints, TTL-preempted when stale (default 30 min, profile `lockTtlSecs`), and removable via `--break-lock`. `status` and `--dry-run` are read-only: they never take the local lock or the remote lease. Before writing a baseline, `incremental` re-reads the remote manifest and aborts with `{"error":"sync-baseline-changed",...}` (exit `4`) if its SHA-256 fingerprint changed. `AppError` carries a stable `code` + `exitCode`; `main` exits with `error.exit_code()` (1 generic, 4 conflict) and `--json` errors are printed as structured JSON on stderr. Local file locks are real on Windows (`utils::FileLockGuard`), so `MigrationLock`/`DaemonStartLock`/`known_hosts` are protected there too.
- **sync scratch namespace**: `write_remote_manifest` and bundle manifest/BUILD_INFO writes go through `transfer::upload_bytes_atomic` (`<target>.<pid>.<ms>.<serial>.tmp` + rename). `read_remote_file_set` uses `is_remote_scratch` to exclude `.ssh-wrapper-sync.json`, `BUILD_INFO.txt`, `.ssh-wrapper-sync.lock`, `*.tmp`, `*.part`, `*.part.meta`, `.ssh-wrapper-new.*`, `.ssh-wrapper-prev.*` and `.git`; mirror therefore never deletes an in-flight upload or the lease. Stale remote scratch (`*.part*`, manifest tmps) is reclaimed only while holding the lease and only past `REMOTE_SCRATCH_TTL_MS` (6 h); local `ssh-wrapper-bundle-*` temp dirs are swept after `LOCAL_TEMP_TTL_MS` (24 h). `.part` names stay fixed so resume survives crashed runs; single-writer correctness comes from the locks, not from per-process temp names.
- **agent retry guidance**: after a `sync` timeout, run `sync status <profile>` first. Exit `4` is a concurrency conflict (lock/lease/baseline) and should not be retried blindly; inspect `concurrency` in `status --json` (`localLockHeld`, `remoteLease{holder,expired}`, `staleScratch`). See `docs/plan/sync-concurrency-lock-design.md` for the finalized design.

## Maintenance

When project structure, build/test commands, architecture boundaries, development conventions, or other facts documented here change, update this file in the same change.
