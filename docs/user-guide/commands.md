# Commands

Run `ssh-wrapper help <command>` for the built-in reference of any command.

## Global options

| Option | Meaning |
|---|---|
| `--config <path>` | Config file path |
| `--no-cache` | Skip the daemon; fresh SSH connection per invocation |
| `--cache-ttl <ms>` | Daemon connection pool TTL (default `180000`) |
| `--insecure-skip-host-key` | Skip host key verification (insecure, debugging only) |
| `-h`, `--help` | Show help |
| `-v`, `--version` | Show version |

`--name=value` is accepted everywhere; the value may itself contain `=`. A value
may be given positionally or by name, never both. For commands other than
`tool`, `sync`, and `mcp-serve`, global options must come before positionals.
`--json` is accepted only by `tool` and `sync`.

Each command rejects global switches it does not honour rather than ignoring
them: `list` and `stop-daemon` reject `--no-cache`, `--cache-ttl`, and
`--insecure-skip-host-key`; `shell` and `forward` reject the first two; `sync`
rejects `--no-cache` and `--cache-ttl`.

`sshls`, `sshx`, `sshupload`, `sshdownload` are legacy aliases of `list`,
`exec`, `upload`, `download`.

## init-config

Creates the config file from the example embedded in the binary, so no checkout
is needed. Options: `--config <path>`, `--force`.

## list

Prints the configured connections as JSON (`name`, `host`, `port`, `username`).
Always JSON — it does not take `--json`.

## exec

Runs one command on the remote host.

| Option | Meaning |
|---|---|
| `-c`, `--connection <name>` | Connection name |
| `--command <cmd>` | Command string |
| `--command-file <path>` | Read the command from a local file (multi-line allowed) |
| `-d`, `--directory <dir>` | Remote working directory before execution |
| `-t`, `--timeout <ms>` | Timeout (default `30000`) |
| `--pty` / `--no-pty` | Force PTY behaviour for this invocation |

A non-zero remote exit code is reported as an error containing stdout, stderr,
and the code. The command is checked against the connection's command policy.

## upload / download

| Option | Meaning |
|---|---|
| `-c`, `--connection <name>` | Connection name |
| `-l`, `--local <path>` | Local path |
| `-r`, `--remote <path>` | Remote path |

Directories are transferred recursively in both directions and missing parent
directories are created. Uploads move in 1 MiB chunks through
`<remotePath>.part`, verify the size, then rename into place, so an interrupted
transfer resumes from the transferred offset (the `.part` name is fixed).
Uploads skip `*.part` and `*.part.meta`. On the daemon path both transfers run
under a long overall cap (24 h) instead of the 30 s exec default, and pooled
downloads report progress on stderr; a `--no-cache` download has no overall
timeout. Local paths must satisfy `allowedLocalPaths`.

## shell

Opens an interactive session over a dedicated connection (no daemon).

| Option | Meaning |
|---|---|
| `-c`, `--connection <name>` | Connection name |
| `-d`, `--directory <dir>` | Directory to enter after login |

Requires a local TTY; the terminal is put in raw mode, window resizes are
forwarded to the remote PTY, and the remote exit code becomes the local one.
Unix only — Windows reports an explicit error. Command policy does not apply.

## forward

Local port forwarding over a dedicated connection (no daemon).

| Option | Meaning |
|---|---|
| `-c`, `--connection <name>` | Connection name |
| `-L <localPort>:<targetPort>` | Two-part form targets localhost on the remote side |
| `-L <localPort>:[<targetHost>:]<targetPort>` | Three-part form targets an arbitrary host reachable from the remote host |

`-L` may be repeated; `--local` is an alias. Listens on `127.0.0.1`, tunnels
each accepted TCP connection, and stops on Ctrl-C. Remote (`-R`) and dynamic
(`-D`) forwarding are not supported.

## sync

See [sync.md](sync.md).

## tool

See [tools-mcp.md](tools-mcp.md).

## mcp-serve

See [tools-mcp.md](tools-mcp.md).

## stop-daemon

Stops the daemon bound to the resolved config path.
