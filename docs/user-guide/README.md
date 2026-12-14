# ssh-wrapper user guide

`ssh-wrapper` is an SSH command/upload/download wrapper driven by a JSON config.
Commands are available as a single binary; connections are described in a config
file and never passed as credentials on the command line.

## Contents

| Document | Covers |
|---|---|
| [commands.md](commands.md) | Every command, its options, and global switches |
| [config.md](config.md) | `config.json` schema, secrets, host keys, policy fields, daemon behaviour |
| [sync.md](sync.md) | `sync` modes, `sync.json` profile schema, delete/verify/bundle/concurrency rules |
| [tools-mcp.md](tools-mcp.md) | `tool list/run/schema`, tool result contract, policy, `mcp-serve` |

## Authoritative sources

When this guide and the binary disagree, the binary wins:

- `ssh-wrapper --help` and `ssh-wrapper help <command>` print the built-in
  option reference (`src/main.rs` and `src/sync.rs` hold those strings).
- `ssh-wrapper tool list --json` / `ssh-wrapper tool schema <tool>` print the
  live tool table and input schemas.
- `example.config.json` and `example.sync.json` are the bundled samples;
  `ssh-wrapper init-config` writes the former into the config directory.

## Install

Build, install, packaging, and uninstall scripts live in `deploy/`
(see `deploy/README.md`). Quick paths:

```bash
./deploy/install.sh          # local install to ~/.local/bin (builds if needed)
./deploy/package.sh          # release tarball in dist/ for download-and-install
```

## Where things live

| Path | Purpose |
|---|---|
| `~/.agent-ssh-cli/config.json` | Connection config (override with `--config` or `AGENT_SSH_CONFIG`) |
| `<config dir>/secrets.json`, `<config dir>/secret.key` | Encrypted passwords |
| `<config dir>/known_hosts.json` | Trusted host key fingerprints |
| `<config dir>/sync.json` | Sync profiles (override with `--sync-config`) |
| `<config dir>/locks/` | Local per-profile sync locks |

## Exit codes

| Code | Meaning |
|---|---|
| `0` | Success (also: `tool run` completed, even if the tool itself failed) |
| `1` | Generic error |
| `4` | Sync concurrency conflict (local lock, remote lease, or changed baseline) |

`shell` passes the remote exit code through. `tool run` reports tool failure in
the JSON `success` field instead of the exit code.
