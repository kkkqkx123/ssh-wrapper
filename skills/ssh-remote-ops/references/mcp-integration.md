# MCP Service Integration

`ssh-wrapper mcp-serve` exposes remote tools through the Model Context Protocol so MCP-capable
Agents/clients can drive remote hosts directly. The MCP tool surface is generated from the same
tool table as `tool run`: each tool's input schema has `connection` injected at runtime; the
capability level follows the tool risk (`read_only` → read; write/execute → write). There are no
hand-written MCP parameter types.

## Options

| Option | Meaning |
|---|---|
| `--transport stdio\|http` | `stdio` (default) or streamable HTTP (`/mcp` endpoint); `streamable-http`/`streamable_http` are also accepted |
| `--host <host>` | HTTP bind address, default `127.0.0.1`; loopback only |
| `--port <port>` | HTTP bind port, default `9100` |
| `--profile readonly\|full` | `readonly` (default) exposes only read-only tools; `full` exposes all (subject to `--allow-tools`) |
| `--allow-tools <a,b,c>` | Intersected with the profile's tool set |
| `--config <path>` | Config file path |

Unknown `--transport`/`--profile` values error out directly; no silent fallback.

## Transport modes

### stdio (recommended, local Agent)

```bash
ssh-wrapper mcp-serve --transport stdio --config /path/to/config.json
```

- Protocol frames use stdout; logs go to stderr; `--host`/`--port` are ignored with a warning.
- Suitable for configuring the command directly as the client's MCP server command.

### streamable HTTP

```bash
ssh-wrapper mcp-serve --transport http --host 127.0.0.1 --port 9100
```

- Binds loopback only, and every request must carry a loopback `Host` header; non-loopback binds are rejected outright.
- Suitable for forwarding a local port to GUI clients or sharing across multiple clients.

## Agent integration examples

Claude-style client (stdio):

```json
{
  "mcpServers": {
    "ssh-wrapper": {
      "command": "ssh-wrapper",
      "args": ["mcp-serve", "--transport", "stdio",
               "--profile", "full", "--allow-tools", "exec,read_file,write_file,list_dir,grep,glob,upload,download,apply_patch,stat,remove"]
    }
  }
}
```

- Conservative start: the default `readonly` profile contains only read_only tools
  (`read_file`, `list_dir`, `stat`, `grep`, `glob`); switch to `full` and narrow with
  `--allow-tools` when writes are needed.
- Every MCP call is still subject to the connection's `toolAllowlist`/`toolDenylist`/
  `toolRemoteRoots` and command policy (fail-closed); MCP-layer admission ≠ connection-layer admission.

## Connection pool

MCP tool calls prefer the same background daemon connection pool as the CLI; repeated calls
reuse pooled SSH connections instead of re-handshaking each time; when the daemon is unavailable
the call falls back to a dedicated connection with a warning on stderr. Tool semantics, result
shape, and timeouts are identical across both paths.

## Troubleshooting

- stdio mode: client sees no output → confirm stderr is not mixed into the protocol stream; logs go to stderr.
- Tool list smaller than expected → check the `--profile`/`--allow-tools` intersection and the
  connection's `toolAllowlist`.
- On call failure, check stderr warnings; on policy rejection, adjust per connection config rather than bypassing.
