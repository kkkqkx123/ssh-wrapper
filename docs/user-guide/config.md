# Connection config

`config.json` holds a JSON array of connections. `ssh-wrapper` never hashes or
rewrites it except to migrate inline passwords into the encrypted secret store.

## Config location

Resolution order: `--config <path>`, then `$AGENT_SSH_CONFIG`, then
`<home>/.agent-ssh-cli/config.json`. Related files (`secrets.json`,
`secret.key`, `known_hosts.json`, `sync.json`, `locks/`) always live next to the
resolved config file. `ssh-wrapper init-config` writes the bundled example to
that location; it refuses to overwrite without `--force`.

## Connection fields

| Field | Type | Notes |
|---|---|---|
| `name` | string | Referenced by every command; unique |
| `host` | string | Hostname or IP |
| `port` | number | Default `22` |
| `username` | string | Login user |
| `password` | string | Migrated to the secret store on first access |
| `passwordRef` | string | `ssh-wrapper:<name>` reference into the secret store |
| `privateKey` | string | Path to a private key file |
| `passphrase` | string | Key passphrase |
| `socksProxy` | string | `socks5://host:port` for the SSH transport itself |
| `jumpHost` | string | Name of another configured connection to hop through |
| `pty` | bool | Always request a PTY for `exec` on this connection |
| `keepaliveIntervalSecs` | number | SSH keepalive interval, default `15` |
| `allowedLocalPaths` | string[] | Local paths upload/download/sync may touch; empty means unrestricted |
| `commandWhitelist` | string[] | Regexes the command string must match |
| `commandBlacklist` | string[] | Regexes the command string must not match |
| `toolAllowlist` | string[] | Tools `tool run` may invoke; empty denies everything |
| `toolDenylist` | string[] | Tools removed from the allowlist |
| `toolRemoteRoots` | string[] | Restricts tool path arguments to these roots |

`allowedLocalPaths` entries are resolved against the current working directory.

## Secrets

Passwords are stored in `secrets.json` as ChaCha20Poly1305 ciphertext, with a
per-config `secret.key` beside it (both owner-only). A plaintext `password` in
`config.json` is encrypted and removed on first access. Because the key lives in
the same directory, this protects against casual plaintext inspection, not
against an attacker who can read that directory.

## Host keys

Host keys are verified trust-on-first-use against `known_hosts.json` using
SHA-256 fingerprints. An unknown host is trusted and recorded; a mismatch fails
with mitigation instructions. `--insecure-skip-host-key` disables verification
for one invocation (debugging only) and prints a warning.

## Command policy

`commandWhitelist` and `commandBlacklist` are optional regex lists evaluated
against the whole command string: when a whitelist is present the command must
match it, and it must never match the blacklist. They gate `exec` and
shell-backed tools, and are not applied to interactive `shell` sessions.

## Daemon

By default `exec`/`upload`/`download` go through a per-config background daemon
that pools SSH connections for the configured cache TTL and reloads the config
when it changes. The daemon exits after 180 seconds of inactivity with no active
connections; `stop-daemon` stops it immediately. `--no-cache` bypasses it and
opens a fresh connection per invocation, which is the right tool when debugging
connection or credential problems.

`shell`, `forward`, and `sync` always open a dedicated connection: they are
long-running or TTY-bound and must not share the pool's timeouts.
