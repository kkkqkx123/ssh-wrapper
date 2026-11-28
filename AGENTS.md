# ssh-wrapper

## Architecture

Single-crate Rust binary (`ssh-wrapper`). All source lives in `src/`.

| Module | Role |
|---|---|
| `main.rs` | CLI entrypoint, command dispatch, help strings |
| `args.rs` | Custom arg parser (no clap — hand-rolled for JSON-friendly output) |
| `config.rs` | JSON config loading/validation, encrypted secrets (ChaCha20Poly1305) |
| `ssh.rs` | russh-based SSH client, SOCKS5 proxy, SFTP |
| `daemon.rs` | Background daemon with connection pooling via IPC sockets |
| `transfer.rs` | Upload/download with resume support (chunked SFTP) |
| `utils.rs` | Path helpers, timeouts, file locking, `ConfigSnapshot` |
| `error.rs` | `AppError` newtype + `AppResult<T>` alias |

## Key Gotchas

- **Platform-conditional daemon**: `daemon.rs` has separate `#[cfg(unix)]` and `#[cfg(windows)]` `run_daemon` implementations. Unix uses `UnixListener`/`UnixStream`; Windows uses `interprocess::local_socket` named pipes. Socket path is derived by replacing `\\`, `/`, and `:` with `-` on Windows.
- **`--no-cache` flag**: Bypasses the daemon entirely, making a fresh SSH connection per command. Use this when debugging connection issues — it isolates from daemon state.
- **`interprocess` is Windows-only**: It's in `[target.'cfg(windows)'.dependencies]`. Do not import it unconditionally.
- **Encrypted secrets**: Passwords are stored in `secrets.json` (next to config), encrypted with a per-config `secret.key`. Passwords in the main config are auto-migrated to encrypted form on first access. `passwordRef` fields use the `ssh-wrapper:` prefix.
- **Command security**: `commandWhitelist` and `commandBlacklist` are validated as regexes against the command string. Both are optional; when present, the command must match whitelist AND not match blacklist.
- **Custom arg parsing**: `args.rs` manually parses CLI args — no external parser. Adding new flags requires updating `parse_global_args` or the subcommand-specific parsers.
- **Daemon auto-exit**: The daemon exits after 180s of inactivity with no active connections. It also reloads config on each request if the file changed.
- **Async runtime**: `tokio` runtime is created per-call via `utils::run_with_timeout` for blocking callers. The daemon runs its own async context.
- **Daemon retry sentinel**: `daemon.rs` matches the literal error string `"Daemon connection closed unexpectedly"` (produced by `read_daemon_response` on EOF) to decide whether to retry a request against a freshly spawned daemon. Keep both occurrences identical if you change it.
- **No `Cargo.lock` committed**: It's in `.gitignore`. Dependencies are pinned in `Cargo.toml` instead.

## Maintenance

When project structure, build/test commands, architecture boundaries, development conventions, or other facts documented here change, update this file in the same change.
