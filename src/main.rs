mod args;
mod config;
mod daemon;
mod error;
mod ssh;
mod transfer;
mod utils;

use args::{parse_execute_args, parse_transfer_args, resolve_execute_command};
use config::{
    find_connection, load_config, load_config_for_connection, prepare_connection_config,
};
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
  init-config              Create the default config file from example.config.json
  list (sshls)             List configured connections as a JSON array
  exec (sshx)              Execute a command on a remote host
  upload (sshupload)       Upload a local file to a remote host (resumable)
  download (sshdownload)   Download a remote file to the local machine
  stop-daemon              Stop the background daemon bound to the config
  help [command]           Show help for a command
  version                  Show version

Global options:
  --config <path>          Config file path (default: ~/.agent-ssh-cli/config.json,
                           or $AGENT_SSH_CONFIG)
  --no-cache               Bypass the daemon; open a fresh SSH connection per request
  --cache-ttl <ms>         Daemon connection pool TTL in milliseconds (default: 180000)
  --json                   Reserved for JSON output mode
  -h, --help               Show help
  -v, --version            Show version

Global options must appear before positional arguments.
Run `ssh-wrapper help <command>` for command details.
";

const HELP_LIST: &str = "\
ssh-wrapper list - List configured connections as a JSON array.

Usage:
  ssh-wrapper list [options]

Options:
  See global options (--config, --no-cache, --cache-ttl, -h/--help, -v/--version).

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
  --config, --no-cache, --cache-ttl, --json, -h/--help, -v/--version
  Global options must appear before positional arguments.

Notes:
  - The command is validated against commandWhitelist/commandBlacklist if configured.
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
ssh-wrapper upload - Upload a local file to a remote host via SFTP.

Usage:
  ssh-wrapper upload [global options] [options] [connectionName] [localPath] [remotePath]

Arguments:
  connectionName           Connection name defined in the config (or use --connection)
  localPath                Local file path (or use --local)
  remotePath               Remote file path (or use --remote)

Options:
  -c, --connection <name>  Connection name
  -l, --local <path>       Local file path
  -r, --remote <path>      Remote file path

Global options:
  --config, --no-cache, --cache-ttl, --json, -h/--help, -v/--version
  Global options must appear before positional arguments.

Notes:
  - Uploads are chunked (1 MiB) and resumable: data is written to \"<remotePath>.part\"
    first and renamed into place after a size verification.
  - Interrupted transfers resume from the transferred offset on retry.

Examples:
  ssh-wrapper upload myserver ./dist/app.zip /opt/app/app.zip
  ssh-wrapper upload --connection myserver --local ./app.zip --remote /opt/app/app.zip
";

const HELP_DOWNLOAD: &str = "\
ssh-wrapper download - Download a remote file to the local machine via SFTP.

Usage:
  ssh-wrapper download [global options] [options] [connectionName] [remotePath] [localPath]

Arguments:
  connectionName           Connection name defined in the config (or use --connection)
  remotePath               Remote file path (or use --remote)
  localPath                Local file path (or use --local)

Options:
  -c, --connection <name>  Connection name
  -l, --local <path>       Local file path
  -r, --remote <path>      Remote file path

Global options:
  --config, --no-cache, --cache-ttl, --json, -h/--help, -v/--version
  Global options must appear before positional arguments.

Notes:
  - Missing local parent directories are created automatically.

Examples:
  ssh-wrapper download myserver /var/log/app.log ./app.log
  ssh-wrapper download --connection myserver --remote /var/log/app.log --local ./app.log
";

const HELP_STOP_DAEMON: &str = "\
ssh-wrapper stop-daemon - Stop the background daemon bound to the config.

Usage:
  ssh-wrapper stop-daemon [options]

Global options:
  --config, --no-cache, --cache-ttl, --json, -h/--help, -v/--version

Notes:
  - The daemon keeps pooled SSH connections alive and exits automatically
    after 180 seconds of inactivity with no active connections.
";

fn main() {
    if let Err(error) = run(env::args().skip(1).collect()) {
        eprintln!("{}", error);
        std::process::exit(1);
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
        "init-config" => config::init_config(),
        "list" => run_list(args.to_vec()),
        "exec" => run_exec(args.to_vec()),
        "upload" => run_upload(args.to_vec()),
        "download" => run_download(args.to_vec()),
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

fn print_help(name: &str) -> AppResult<()> {
    let help = match name {
        "ssh-wrapper" => HELP_SSH_WRAPPER,
        "list" | "sshls" => HELP_LIST,
        "exec" | "sshx" => HELP_EXEC,
        "upload" | "sshupload" => HELP_UPLOAD,
        "download" | "sshdownload" => HELP_DOWNLOAD,
        "stop-daemon" => HELP_STOP_DAEMON,
        _ => return Err(AppError::new(format!(
            "Unknown command: {}. Run `ssh-wrapper --help` to view the instructions",
            name
        ))),
    };
    println!("{}", help.trim());
    Ok(())
}

fn run_list(argv: Vec<String>) -> AppResult<()> {
    let global = args::parse_global_args(argv)?;
    if global.help {
        return print_help("list");
    }
    if global.version {
        return print_version();
    }
    if !global.args.is_empty() {
        return Err(AppError::new(format!(
            "There are redundant location parameters: {}",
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

fn run_stop_daemon(argv: Vec<String>) -> AppResult<()> {
    let global = args::parse_global_args(argv)?;
    if global.help {
        return print_help("stop-daemon");
    }
    if global.version {
        return print_version();
    }
    if !global.args.is_empty() {
        return Err(AppError::new(format!(
            "There are redundant location parameters: {}",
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
    prepare_connection_config(&parsed.global.config_path, &parsed.connection_name)?;
    let configs = load_config_for_connection(&parsed.global.config_path, &parsed.connection_name)?;
    let connection = find_connection(&configs, &parsed.connection_name)?;
    let command = resolve_execute_command(&configs, &parsed)?;
    config::validate_command(connection, &command)?;
    let remote_command = match parsed.directory {
        Some(ref directory) => {
            format!("cd -- {} && {}", utils::shell_json_quote(directory)?, command)
        }
        None => command.clone(),
    };
    let result = if parsed.global.no_cache {
        ssh::execute_remote_command(
            &configs,
            connection,
            &remote_command,
            parsed.timeout_ms,
            resolve_pty(connection, parsed.pty),
        )?
    } else {
        request_daemon_execute(&parsed, &command)?
    };
    if !result.is_empty() {
        println!("{}", result);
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
    prepare_connection_config(&parsed.global.config_path, &parsed.connection_name)?;
    let configs = load_config_for_connection(&parsed.global.config_path, &parsed.connection_name)?;
    let connection = find_connection(&configs, &parsed.connection_name)?;
    if parsed.global.no_cache {
        let local_path = path_absolute_from(Path::new(&parsed.local_path), &env::current_dir()?)?;
        upload_file(&configs, connection, &local_path, &parsed.remote_path)?;
    } else {
        request_daemon_transfer(&parsed, "upload")?;
    }
    println!("File uploaded successfully");
    Ok(())
}

fn run_download(argv: Vec<String>) -> AppResult<()> {
    let parsed = parse_transfer_args(argv, "download")?;
    if parsed.global.help {
        return print_help("download");
    }
    if parsed.global.version {
        return print_version();
    }
    prepare_connection_config(&parsed.global.config_path, &parsed.connection_name)?;
    let configs = load_config_for_connection(&parsed.global.config_path, &parsed.connection_name)?;
    let connection = find_connection(&configs, &parsed.connection_name)?;
    if parsed.global.no_cache {
        let local_path = path_absolute_from(Path::new(&parsed.local_path), &env::current_dir()?)?;
        if let Some(parent) = local_path.parent() {
            fs::create_dir_all(parent)?;
        }
        download_file(&configs, connection, &parsed.remote_path, &local_path, 30000)?;
    } else {
        request_daemon_transfer(&parsed, "download")?;
    }
    println!("File downloaded successfully");
    Ok(())
}
