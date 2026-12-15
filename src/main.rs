mod args;
mod bundle;
mod config;
mod daemon;
mod error;
mod forward;
mod known_hosts;
mod manifest;
mod mcp;
mod probe;
mod shell;
mod ssh;
mod sync;
mod tool;
mod transfer;
mod utils;

use args::{parse_execute_args, parse_transfer_args, resolve_execute_command};
use config::{find_connection, load_config, load_config_for_connection, prepare_connection_config};
use daemon::{request_daemon_execute, request_daemon_transfer, request_stop_daemon, run_daemon};
use error::{AppError, AppResult};
use std::env;
use std::fs;
use std::path::Path;
use transfer::{download_file, upload_file};
use utils::{path_absolute_from, resolve_pty};

const VERSION: &str = env!("CARGO_PKG_VERSION");

const HELP_SSH_WRAPPER: &str = "\
ssh-wrapper - SSH command/upload/download wrapper driven by a JSON config.

Usage:
  ssh-wrapper <command> [options]

Commands:
  init-config              Create the config file from the bundled example
  list (sshls)             List configured connections as JSON
  exec (sshx)              Execute a command on a remote host
  upload (sshupload)       Upload a local file/directory to a remote host (resumable)
  download (sshdownload)   Download a remote file/directory to the local machine
  shell                    Open an interactive remote shell session
  forward                  Local port forwarding (-L) to a remote host
  sync                     Project-level bundle/incremental/artifact sync
  tool                     Agent-callable remote tools (list / run, JSON output)
  mcp-serve                Serve remote tools over MCP (stdio or streamable HTTP)
  stop-daemon              Stop the background daemon bound to the config
  help [command]           Show help for a command
  version                  Show version

  sshls, sshx, sshupload and sshdownload are legacy aliases of the commands above.

Global options:
  --config <path>          Config file path (default: ~/.agent-ssh-cli/config.json,
                           or $AGENT_SSH_CONFIG)
  --no-cache               Bypass the daemon; open a fresh SSH connection per request
  --cache-ttl <ms>         Daemon connection pool TTL in milliseconds (default: 180000)
  --insecure-skip-host-key Skip host key verification (INSECURE, debugging only)
  -h, --help               Show help
  -v, --version            Show version

Notes:
  - Host keys are verified against <config dir>/known_hosts.json (trust on first use).
  - `list` always prints JSON; --json is accepted only by `tool` and `sync`.
  - For list/exec/upload/download/shell/forward/stop-daemon, global options must
    appear before positional arguments. tool, sync and mcp-serve accept them anywhere.
  - `--name=value` is accepted by every command; a field may be positional or
    named, but not both.

Exit codes:
  0 success   1 generic error   4 sync concurrency conflict (lock/lease/baseline)
  `shell` passes the remote exit code through. `tool run` exits 0 when the call
  itself succeeds; inspect the JSON `success` field for the tool outcome.

Run `ssh-wrapper help <command>` for command details.
";

const HELP_INIT_CONFIG: &str = "\
ssh-wrapper init-config - Create the config file from the bundled example.

Usage:
  ssh-wrapper init-config [options]

Options:
  --config <path>          Target config file (default: ~/.agent-ssh-cli/config.json,
                           or $AGENT_SSH_CONFIG)
  --force                  Overwrite an existing config file
  -h, --help               Show help
  -v, --version            Show version

Notes:
  - The example is embedded in the binary, so no source checkout is required.
  - An existing file is kept unless --force is passed.
";

const HELP_VERSION: &str = "\
ssh-wrapper version - Show the version.

Usage:
  ssh-wrapper version
  ssh-wrapper -v
";

const HELP_LIST: &str = "\
ssh-wrapper list - List configured connections as a JSON array.

Usage:
  ssh-wrapper list [options]

Options:
  --config <path>          Config file path
  -h, --help               Show help
  -v, --version            Show version

Output:
  A JSON array where each item contains: name, host, port, username.

Examples:
  ssh-wrapper list
  ssh-wrapper list --config /path/to/config.json
";

const HELP_EXEC: &str = "\
ssh-wrapper exec - Execute a command on a remote host.

Usage:
  ssh-wrapper exec [global options] [options] [connectionName] [command]

Arguments:
  connectionName           Connection name defined in the config (or use --connection)
  command                  Command to execute (or use --command / --command-file)

Options:
  -c, --connection <name>  Connection name
      --command <cmd>      Command to execute
      --command-file <path> Read the command from a local file (multi-line supported)
  -d, --directory <dir>    Working directory on the remote host before executing
  -t, --timeout <ms>       Timeout in milliseconds (default: 30000)
      --pty                Request a PTY for this execution
      --no-pty             Do not request a PTY for this execution

Global options:
  --config, --no-cache, --cache-ttl, --insecure-skip-host-key,
  -h/--help, -v/--version
  Global options must appear before positional arguments.

Notes:
  - The command is validated against commandWhitelist/commandBlacklist if configured.
  - connectionName and command may each be positional or named, but not both.
    --help/--version are accepted anywhere.
  - A non-zero remote exit code fails with stdout/stderr and the exit code in the message.
  - With the daemon enabled (default), connections are pooled per config and TTL.
  - The connection config may set \"pty\": true to always request a PTY.

Examples:
  ssh-wrapper exec myserver \"uptime\"
  ssh-wrapper exec --connection myserver -d /var/log \"tail -n 20 app.log\"
  ssh-wrapper exec --no-cache --pty myserver \"top -b -n 1\"
  ssh-wrapper exec --command-file ./deploy.sh myserver
";

const HELP_UPLOAD: &str = "\
ssh-wrapper upload - Upload a local file or directory to a remote host via SFTP.

Usage:
  ssh-wrapper upload [global options] [options] [connectionName] [localPath] [remotePath]

Arguments:
  connectionName           Connection name defined in the config (or use --connection)
  localPath                Local file or directory path (or use --local)
  remotePath               Remote file or directory path (or use --remote)

Options:
  -c, --connection <name>  Connection name
  -l, --local <path>       Local file or directory path
  -r, --remote <path>      Remote file or directory path

Global options:
  --config, --no-cache, --cache-ttl, --insecure-skip-host-key,
  -h/--help, -v/--version
  Global options must appear before positional arguments.

Notes:
  - Directories are uploaded recursively (remote subdirectories are created);
    *.part / *.part.meta temp files are skipped.
  - Uploads are chunked (1 MiB) and resumable: data is written to \"<remotePath>.part\"
    first and renamed into place after a size verification.
  - Interrupted transfers resume from the transferred offset on retry.

Examples:
  ssh-wrapper upload myserver ./dist/app.zip /opt/app/app.zip
  ssh-wrapper upload --connection myserver --local ./app.zip --remote /opt/app/app.zip
  ssh-wrapper upload myserver ./dist /opt/app
";

const HELP_DOWNLOAD: &str = "\
ssh-wrapper download - Download a remote file or directory to the local machine via SFTP.

Usage:
  ssh-wrapper download [global options] [options] [connectionName] [remotePath] [localPath]

Arguments:
  connectionName           Connection name defined in the config (or use --connection)
  remotePath               Remote file or directory path (or use --remote)
  localPath                Local file or directory path (or use --local)

Options:
  -c, --connection <name>  Connection name
  -l, --local <path>       Local file or directory path
  -r, --remote <path>      Remote file or directory path

Global options:
  --config, --no-cache, --cache-ttl, --insecure-skip-host-key,
  -h/--help, -v/--version
  Global options must appear before positional arguments.

Notes:
  - Remote directories are downloaded recursively (local subdirectories are
    created automatically); missing local parent directories are created.
  - Downloads run without an overall timeout; progress is written to stderr.

Examples:
  ssh-wrapper download myserver /var/log/app.log ./app.log
  ssh-wrapper download --connection myserver --remote /var/log/app.log --local ./app.log
  ssh-wrapper download myserver /var/log/app ./logs
";

const HELP_STOP_DAEMON: &str = "\
ssh-wrapper stop-daemon - Stop the background daemon bound to the config.

Usage:
  ssh-wrapper stop-daemon [options]

Options:
  --config <path>          Config file path
  -h, --help               Show help
  -v, --version            Show version

Notes:
  - The daemon keeps pooled SSH connections alive and exits automatically
    after 180 seconds of inactivity with no active connections.
";

const HELP_SHELL: &str = "\
ssh-wrapper shell - Open an interactive remote shell session.

Usage:
  ssh-wrapper shell [global options] [options] [connectionName]

Arguments:
  connectionName           Connection name defined in the config (or use --connection)

Options:
  -c, --connection <name>  Connection name
  -d, --directory <dir>    Working directory to cd into after login

Global options:
  --config, --insecure-skip-host-key, -h/--help, -v/--version
  Global options must appear before positional arguments.

Notes:
  - Requires a local TTY; the terminal is put into raw mode and the remote
    PTY handles line editing, colors, and Ctrl-C.
  - Runs over a direct SSH connection (the daemon connection pool is not used).
  - commandWhitelist/commandBlacklist are not applied to interactive shells.
  - Window resize (SIGWINCH) is forwarded to the remote PTY.
  - The remote exit code becomes the local exit code.

Examples:
  ssh-wrapper shell myserver
  ssh-wrapper shell -d /var/www myserver
";

const HELP_FORWARD: &str = "\
ssh-wrapper forward - Local port forwarding to a remote host.

Usage:
  ssh-wrapper forward [global options] [options] -L <localPort>:[<targetHost>:]<targetPort> [connectionName]

Arguments:
  connectionName           Connection name defined in the config (or use --connection)

Options:
  -c, --connection <name>  Connection name
  -L <spec>                Forward spec; may be repeated.
                           `--local` is a compatibility alias of -L.
                           Two-part form \"localPort:targetPort\" targets localhost.
                           Three-part form \"localPort:targetHost:targetPort\" targets
                           an arbitrary host reachable from the remote host.

Global options:
  --config, --insecure-skip-host-key, -h/--help, -v/--version
  Global options must appear before positional arguments.

Notes:
  - Listens on 127.0.0.1:<localPort> and tunnels each accepted TCP connection
    through the SSH server to <targetHost>:<targetPort>.
  - Runs over a direct SSH connection (the daemon connection pool is not used).
  - Press Ctrl-C to stop forwarding and close the SSH session.
  - Remote forwarding (-R) and dynamic forwarding (-D) are not supported yet.

Examples:
  ssh-wrapper forward -L 15432:localhost:5432 mydb
  ssh-wrapper forward -L 8080:internal-service:80 myserver
  ssh-wrapper forward -L 5432:db:5432 -L 6379:cache:6379 bastion
";

const HELP_TOOL: &str = "\
ssh-wrapper tool - Agent-callable remote tools over SSH (structured JSON).

Usage:
  ssh-wrapper tool list [--json]
  ssh-wrapper tool run <tool> --conn <name> [--args-stdin] [--json] [--dry-run]
                            [--timeout <ms>] [--max-output-bytes <n>] [--config <path>] [--no-cache]
  ssh-wrapper tool schema <tool>

Actions:
  list                     List built-in tools and their JSON input schema
  run <tool>               Execute one tool on the remote host
  schema <tool>            Print the JSON input schema of one tool

Options:
  --conn, --connection -c  Connection name (required for run)
  --args-stdin             Read the JSON argument object from stdin (optional;
                           absent or empty input means an empty object)
  --json                   Emit structured JSON instead of human-readable text
  --dry-run                Validate tool + arguments without executing
  -t, --timeout <ms>       Overall timeout in milliseconds (default 30000)
  --max-output-bytes <n>   Retained output budget in bytes (default 1048576)
  --config <path>          Config file path
  --insecure-skip-host-key Skip host key verification (INSECURE, debugging only)
  -h, --help               Show help
  -v, --version            Show version

Aliases:
  --conn is accepted as an alias of --connection; -c is the short form.

Tools (see `tool list --json` for full schemas):
  exec        Run a shell command (execute)
  read_file   Read a remote file (read_only)
  write_file  Write text to a remote file (write)
  list_dir    List a remote directory (read_only)
  stat        Show metadata for a remote path (read_only)
  remove      Remove a remote file/directory (write)
  grep        Search remote files with grep -rn (read_only)
  glob        Find remote files by name (read_only)
  upload      Upload a local file/directory (write)
  download    Download a remote file/directory (write)
  apply_patch Apply a unified diff on the remote host (write)

Contract:
  `tool run` exits 0 whenever the invocation itself succeeds, even if the tool
  fails; success/failure is reported in the JSON `success` field. The JSON shape
  is a ToolResult: {success, tool, exitCode, stdout, stderr, data, error,
  durationMs, truncated, retryCount, outputPath?}. `stdout`/`stderr` are always
  present. Tools are fail-closed: a connection without an explicit
  `toolAllowlist` entry denies every tool run.

Timeout precedence:
  --timeout wins when provided; otherwise the argument object's timeout_ms is
  used; otherwise the 30000 ms default applies.

Examples:
  ssh-wrapper tool list --json
  echo '{\"command\":\"uptime\"}' | ssh-wrapper tool run exec --conn myserver --args-stdin --json
  echo '{\"path\":\"~/.bashrc\"}' | ssh-wrapper tool run read_file --conn myserver --args-stdin --json
  echo '{\"command\":\"ls\"}' | ssh-wrapper tool run exec --conn myserver --args-stdin --dry-run
";

const HELP_MCP_SERVE: &str = "\
ssh-wrapper mcp-serve - Serve remote tools over MCP (stdio or streamable HTTP).

Usage:
  ssh-wrapper mcp-serve [--transport stdio|http] [--host <host>] [--port <port>]
                        [--profile readonly|full] [--allow-tools <a,b,c>]
                        [--config <path>]

Options:
  --transport <mode>       stdio (default) or http (streamable HTTP on /mcp)
  --host <host>            HTTP bind host (default 127.0.0.1, http mode only, loopback only)
  --port <port>            HTTP bind port (default 9100, http mode only)
  --profile <profile>      readonly (default) exposes read tools only;
                           full exposes all tools subject to --allow-tools
  --allow-tools <list>     Comma-separated tool allow-list intersected with
                           the profile (default: profile set)
  --config <path>          Config file path (default: ~/.agent-ssh-cli/config.json)
  -h, --help               Show help
  -v, --version            Show version

Notes:
  - The MCP surface derives from the same tool table as `tool list/run`.
  - HTTP binds loopback only and requires a loopback Host header.
  - Unknown --transport/--profile values are rejected instead of silently
    falling back; --host/--port are ignored in stdio mode (with a warning).
  - Protocol frames own stdout in stdio mode; logs go to stderr.
";

fn main() {
    let argv = args::expand_equals(env::args().skip(1).collect());
    if let Err(error) = run(argv) {
        if !error.is_suppressed() {
            eprintln!("{}", error);
        }
        std::process::exit(error.exit_code());
    }
}

fn run(argv: Vec<String>) -> AppResult<()> {
    let Some((command, args)) = argv.split_first() else {
        print_help("ssh-wrapper")?;
        return Ok(());
    };
    match command.as_str() {
        "--help" | "-h" => print_help("ssh-wrapper"),
        "--version" | "-v" | "version" => print_version(),
        "help" => print_help(args.first().map(String::as_str).unwrap_or("ssh-wrapper")),
        "init-config" => run_init_config(args.to_vec()),
        "list" | "sshls" => run_list(args.to_vec()),
        "exec" | "sshx" => run_exec(args.to_vec()),
        "upload" | "sshupload" => run_upload(args.to_vec()),
        "download" | "sshdownload" => run_download(args.to_vec()),
        "shell" => run_shell(args.to_vec()),
        "forward" => run_forward(args.to_vec()),
        "sync" => run_sync(args.to_vec()),
        "tool" => run_tool(args.to_vec()),
        "mcp-serve" => run_mcp_serve(args.to_vec()),
        "stop-daemon" => run_stop_daemon(args.to_vec()),
        "__daemon" => run_daemon(args.to_vec()),
        _ => Err(AppError::new(format!(
            "Unknown command: {}. Run `ssh-wrapper --help` to view the instructions",
            command
        ))),
    }
}

fn print_version() -> AppResult<()> {
    println!("{}", VERSION);
    Ok(())
}

fn help_text(name: &str) -> AppResult<&'static str> {
    Ok(match name {
        "ssh-wrapper" => HELP_SSH_WRAPPER,
        "init-config" => HELP_INIT_CONFIG,
        "version" => HELP_VERSION,
        "list" | "sshls" => HELP_LIST,
        "exec" | "sshx" => HELP_EXEC,
        "upload" | "sshupload" => HELP_UPLOAD,
        "download" | "sshdownload" => HELP_DOWNLOAD,
        "shell" => HELP_SHELL,
        "forward" => HELP_FORWARD,
        "sync" => sync::HELP_SYNC,
        "tool" => HELP_TOOL,
        "mcp-serve" => HELP_MCP_SERVE,
        "stop-daemon" => HELP_STOP_DAEMON,
        _ => {
            return Err(AppError::new(format!(
                "Unknown command: {}. Run `ssh-wrapper --help` to view the instructions",
                name
            )))
        }
    })
}

fn print_help(name: &str) -> AppResult<()> {
    println!("{}", help_text(name)?.trim());
    Ok(())
}

fn run_init_config(argv: Vec<String>) -> AppResult<()> {
    let parsed = args::parse_init_config_args(argv)?;
    if parsed.help {
        return print_help("init-config");
    }
    if parsed.version {
        return print_version();
    }
    config::init_config(&parsed.config_path, parsed.force)
}

fn run_list(argv: Vec<String>) -> AppResult<()> {
    let global = args::parse_global_args(argv)?;
    if global.help {
        return print_help("list");
    }
    if global.version {
        return print_version();
    }
    args::reject_unsupported_global("list", &global, false, false, false)?;
    if !global.args.is_empty() {
        return Err(AppError::new(format!(
            "Unexpected extra positional arguments: {}",
            global.args.join(" ")
        )));
    }
    let configs = load_config(&global.config_path)?;
    let output: Vec<serde_json::Value> = configs
        .iter()
        .map(|item| {
            serde_json::json!({
                "name": item.name,
                "host": item.host,
                "port": item.port,
                "username": item.username,
            })
        })
        .collect();
    println!("{}", serde_json::to_string_pretty(&output)?);
    Ok(())
}

fn run_sync(argv: Vec<String>) -> AppResult<()> {
    let cli = sync::parse_sync_args(argv)?;
    sync::run(cli)
}

fn run_stop_daemon(argv: Vec<String>) -> AppResult<()> {
    let global = args::parse_global_args(argv)?;
    if global.help {
        return print_help("stop-daemon");
    }
    if global.version {
        return print_version();
    }
    args::reject_unsupported_global("stop-daemon", &global, false, false, false)?;
    if !global.args.is_empty() {
        return Err(AppError::new(format!(
            "Unexpected extra positional arguments: {}",
            global.args.join(" ")
        )));
    }
    request_stop_daemon(&global.config_path)?;
    println!("Daemon stopped");
    Ok(())
}

fn run_exec(argv: Vec<String>) -> AppResult<()> {
    let parsed = parse_execute_args(argv)?;
    if parsed.global.help {
        return print_help("exec");
    }
    if parsed.global.version {
        return print_version();
    }
    args::warn_if_insecure(&parsed.global);
    prepare_connection_config(&parsed.global.config_path, &parsed.connection_name)?;
    let configs = load_config_for_connection(&parsed.global.config_path, &parsed.connection_name)?;
    let connection = find_connection(&configs, &parsed.connection_name)?;
    let command = resolve_execute_command(&configs, &parsed)?;
    config::validate_command(connection, &command)?;
    let remote_command = utils::build_remote_exec(&command, parsed.directory.as_deref());
    let result = if parsed.global.no_cache {
        let host_key = known_hosts::HostKeyContext::for_connection(
            &parsed.global.config_path,
            connection,
            parsed.global.insecure_skip_host_key,
        )?;
        ssh::execute_remote_command(
            &configs,
            connection,
            &remote_command,
            parsed.timeout_ms,
            resolve_pty(connection, parsed.pty),
            &host_key,
        )?
    } else {
        request_daemon_execute(&parsed, &command)?
    };
    if !result.is_empty() {
        println!("{}", result);
    }
    Ok(())
}

fn run_tool(argv: Vec<String>) -> AppResult<()> {
    let cli = args::parse_tool_args(argv)?;
    if cli.global.help {
        return print_help("tool");
    }
    if cli.global.version {
        return print_version();
    }
    args::warn_if_insecure(&cli.global);
    tool::cli::run(cli)
}

fn run_mcp_serve(argv: Vec<String>) -> AppResult<()> {
    let cli = args::parse_mcp_serve_args(argv)?;
    if cli.help {
        return print_help("mcp-serve");
    }
    if cli.version {
        return print_version();
    }
    let is_stdio = !matches!(
        cli.transport.as_str(),
        "http" | "streamable-http" | "streamable_http"
    );
    if is_stdio && (cli.host != "127.0.0.1" || cli.port != 9100) {
        eprintln!("[warn] --host/--port are ignored when --transport stdio");
    }
    let policy = mcp::server::McpPolicy {
        profile: mcp::profile::McpProfile::parse(&cli.profile),
        enabled_tools: cli.allow_tools,
    };
    let runtime = tokio::runtime::Runtime::new()
        .map_err(|error| AppError::new(format!("Failed to create tokio runtime: {error}")))?;
    match mcp::server::McpTransport::parse(&cli.transport) {
        mcp::server::McpTransport::Stdio => {
            runtime.block_on(mcp::server::run_stdio(cli.config_path, policy))
                .map_err(|error| AppError::new(error.to_string()))?;
        }
        mcp::server::McpTransport::StreamableHttp => {
            let token = tokio_util::sync::CancellationToken::new();
            runtime.block_on(async {
                let shutdown_token = token.clone();
                tokio::spawn(async move {
                    let _ = tokio::signal::ctrl_c().await;
                    shutdown_token.cancel();
                });
                mcp::server::run_http(cli.config_path, cli.host, cli.port, policy, token).await
            })
            .map_err(|error| AppError::new(error.to_string()))?;
        }
    }
    Ok(())
}

fn run_upload(argv: Vec<String>) -> AppResult<()> {
    let parsed = parse_transfer_args(argv, "upload")?;
    if parsed.global.help {
        return print_help("upload");
    }
    if parsed.global.version {
        return print_version();
    }
    args::warn_if_insecure(&parsed.global);
    prepare_connection_config(&parsed.global.config_path, &parsed.connection_name)?;
    let configs = load_config_for_connection(&parsed.global.config_path, &parsed.connection_name)?;
    let connection = find_connection(&configs, &parsed.connection_name)?;
    if parsed.global.no_cache {
        let local_path = path_absolute_from(Path::new(&parsed.local_path), &env::current_dir()?)?;
        utils::ensure_local_path_allowed(connection, &local_path)?;
        let host_key = known_hosts::HostKeyContext::for_connection(
            &parsed.global.config_path,
            connection,
            parsed.global.insecure_skip_host_key,
        )?;
        upload_file(
            &configs,
            connection,
            &local_path,
            &parsed.remote_path,
            &host_key,
        )?;
    } else {
        request_daemon_transfer(&parsed, "upload")?;
    }
    println!("File uploaded successfully");
    Ok(())
}

fn run_shell(argv: Vec<String>) -> AppResult<()> {
    let parsed = shell::parse_shell_args(argv)?;
    if parsed.global.help {
        return print_help("shell");
    }
    if parsed.global.version {
        return print_version();
    }
    args::reject_unsupported_global("shell", &parsed.global, false, false, true)?;
    args::warn_if_insecure(&parsed.global);
    prepare_connection_config(&parsed.global.config_path, &parsed.connection_name)?;
    let configs = load_config_for_connection(&parsed.global.config_path, &parsed.connection_name)?;
    let connection = find_connection(&configs, &parsed.connection_name)?;
    let host_key = known_hosts::HostKeyContext::for_connection(
        &parsed.global.config_path,
        connection,
        parsed.global.insecure_skip_host_key,
    )?;
    let code = shell::run_shell_sync(&parsed, &configs, connection, &host_key)?;
    if code != 0 {
        std::process::exit(code);
    }
    Ok(())
}

fn run_forward(argv: Vec<String>) -> AppResult<()> {
    let parsed = forward::parse_forward_args(argv)?;
    if parsed.global.help {
        return print_help("forward");
    }
    if parsed.global.version {
        return print_version();
    }
    args::reject_unsupported_global("forward", &parsed.global, false, false, true)?;
    args::warn_if_insecure(&parsed.global);
    prepare_connection_config(&parsed.global.config_path, &parsed.connection_name)?;
    let configs = load_config_for_connection(&parsed.global.config_path, &parsed.connection_name)?;
    let connection = find_connection(&configs, &parsed.connection_name)?;
    let host_key = known_hosts::HostKeyContext::for_connection(
        &parsed.global.config_path,
        connection,
        parsed.global.insecure_skip_host_key,
    )?;
    forward::run_forward(&parsed, &configs, connection, &host_key)
}

fn run_download(argv: Vec<String>) -> AppResult<()> {
    let parsed = parse_transfer_args(argv, "download")?;
    if parsed.global.help {
        return print_help("download");
    }
    if parsed.global.version {
        return print_version();
    }
    args::warn_if_insecure(&parsed.global);
    prepare_connection_config(&parsed.global.config_path, &parsed.connection_name)?;
    let configs = load_config_for_connection(&parsed.global.config_path, &parsed.connection_name)?;
    let connection = find_connection(&configs, &parsed.connection_name)?;
    if parsed.global.no_cache {
        let local_path = path_absolute_from(Path::new(&parsed.local_path), &env::current_dir()?)?;
        utils::ensure_local_path_allowed(connection, &local_path)?;
        if let Some(parent) = local_path.parent() {
            fs::create_dir_all(parent)?;
        }
        let host_key = known_hosts::HostKeyContext::for_connection(
            &parsed.global.config_path,
            connection,
            parsed.global.insecure_skip_host_key,
        )?;
        download_file(
            &configs,
            connection,
            &parsed.remote_path,
            &local_path,
            &host_key,
        )?;
    } else {
        request_daemon_transfer(&parsed, "download")?;
    }
    println!("File downloaded successfully");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_public_command_has_help_text() {
        for name in [
            "ssh-wrapper",
            "init-config",
            "version",
            "list",
            "sshls",
            "exec",
            "sshx",
            "upload",
            "sshupload",
            "download",
            "sshdownload",
            "shell",
            "forward",
            "sync",
            "tool",
            "mcp-serve",
            "stop-daemon",
        ] {
            let text = help_text(name).unwrap_or_else(|error| panic!("{name}: {error}"));
            assert!(!text.trim().is_empty(), "{name} help is empty");
        }
    }

    #[test]
    fn help_text_rejects_unknown_command() {
        assert!(help_text("bogus").is_err());
    }
}