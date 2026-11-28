# ssh-wrapper

## Architecture

Single-crate Rust binary (`ssh-wrapper`, v0.4.0). All source lives in `src/`.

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
| `utils.rs` | Path helpers, timeouts, file locking, `ConfigSnapshot` |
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
- **Design docs**: Feature designs live in `docs/plan/` (`ssh-enhancement-plan.md` covers the v0.4.0 work).

## Maintenance

When project structure, build/test commands, architecture boundaries, development conventions, or other facts documented here change, update this file in the same change.
