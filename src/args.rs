use crate::config::{default_config_path, ExecuteArgs, GlobalArgs, TransferArgs};
use crate::error::{AppError, AppResult};
use crate::utils::normalize_positive_u64;
use std::env;
use std::path::PathBuf;

/// Split `--name=value` into `--name` and `value` before parsing.
///
/// Only long options are split, and the value may itself contain `=`. Short
/// options such as `-x=y` are left untouched.
pub fn expand_equals(argv: Vec<String>) -> Vec<String> {
    argv.into_iter()
        .flat_map(|arg| {
            if arg.starts_with("--") {
                if let Some(eq) = arg.find('=') {
                    if eq > 2 {
                        return vec![arg[..eq].to_string(), arg[eq + 1..].to_string()];
                    }
                }
            }
            vec![arg]
        })
        .collect()
}

/// Extract `--help/-h/--version/-v` from anywhere in the remaining arguments.
///
/// `parse_global_args` only sees flags before the first positional value, so
/// subcommands call this helper to keep help reachable after positionals.
pub fn take_help_version(args: &mut Vec<String>) -> (bool, bool) {
    let mut help = false;
    let mut version = false;
    let mut kept = Vec::with_capacity(args.len());
    for item in args.drain(..) {
        match item.as_str() {
            "--help" | "-h" => help = true,
            "--version" | "-v" => version = true,
            _ => kept.push(item),
        }
    }
    *args = kept;
    (help, version)
}

/// Collect positional values and reject unknown options.
///
/// A single `-` is kept (stdin-style path); any other `-`/`--` prefix is an
/// unsupported option so a typo is not silently treated as a connection name.
pub fn take_positionals(args: &mut Vec<String>) -> AppResult<Vec<String>> {
    let values: Vec<String> = args.drain(..).collect();
    if let Some(unknown) = values
        .iter()
        .find(|item| item.starts_with('-') && item.as_str() != "-")
    {
        return Err(AppError::new(format!("Unsupported option: {}", unknown)));
    }
    Ok(values)
}

fn set_option_once<T>(slot: &mut Option<T>, value: T, name: &str) -> AppResult<()> {
    if slot.is_some() {
        return Err(AppError::new(format!(
            "{} was provided more than once",
            name
        )));
    }
    *slot = Some(value);
    Ok(())
}

pub fn parse_global_args(argv: Vec<String>) -> AppResult<GlobalArgs> {
    let mut args = argv.into_iter().peekable();
    let mut config_path: Option<PathBuf> = None;
    let mut help = false;
    let mut version = false;
    let mut no_cache = false;
    let mut insecure_skip_host_key = false;
    let mut cache_ttl_ms = None;
    let mut remaining = Vec::new();
    while let Some(current) = args.next() {
        match current.as_str() {
            "--help" | "-h" => help = true,
            "--version" | "-v" => version = true,
            "--json" => {
                return Err(AppError::new(
                    "--json is only supported by the tool and sync subcommands",
                ))
            }
            "--no-cache" => no_cache = true,
            "--insecure-skip-host-key" => insecure_skip_host_key = true,
            "--cache-ttl" => {
                let value = args
                    .next()
                    .ok_or_else(|| AppError::new("--cache-ttl is missing a value"))?;
                let ttl = normalize_positive_u64(
                    &value,
                    "cache-ttl must be a positive integer milliseconds value",
                )?;
                set_option_once(&mut cache_ttl_ms, ttl, "--cache-ttl")?;
            }
            "--config" => {
                let value = args
                    .next()
                    .ok_or_else(|| AppError::new("--config is missing a value"))?;
                set_option_once(&mut config_path, PathBuf::from(value), "--config")?;
            }
            _ => {
                remaining.push(current);
                remaining.extend(args);
                break;
            }
        }
    }
    if no_cache && cache_ttl_ms.is_some() {
        return Err(AppError::new(
            "--cache-ttl has no effect with --no-cache; keep only one",
        ));
    }
    Ok(GlobalArgs {
        config_path: config_path.unwrap_or_else(default_config_path),
        help,
        version,
        no_cache,
        insecure_skip_host_key,
        cache_ttl_ms,
        args: remaining,
    })
}

pub fn take_option(args: &mut Vec<String>, names: &[&str]) -> AppResult<Option<String>> {
    let indexes: Vec<usize> = args
        .iter()
        .enumerate()
        .filter_map(|(index, item)| names.contains(&item.as_str()).then_some(index))
        .collect();
    if indexes.len() > 1 {
        return Err(AppError::new(format!(
            "{} was provided more than once",
            names[0]
        )));
    }
    let Some(index) = indexes.first().copied() else {
        return Ok(None);
    };
    let Some(value) = args.get(index + 1).cloned() else {
        return Err(AppError::new(format!("{} is missing a value", args[index])));
    };
    if value.starts_with("--") {
        return Err(AppError::new(format!(
            "{} is missing a value (the following value starts with --)",
            args[index]
        )));
    }
    args.drain(index..=index + 1);
    Ok(Some(value))
}

/// Remove every occurrence of the given options and return their values.
///
/// Unlike [`take_option`], this is for flags that are intentionally
/// repeatable (for example `forward -L`). Values must not start with `--`
/// so a following flag is never swallowed as a value.
pub fn take_all_options(args: &mut Vec<String>, names: &[&str]) -> AppResult<Vec<String>> {
    let mut values = Vec::new();
    loop {
        let Some(index) = args.iter().position(|item| names.contains(&item.as_str())) else {
            break;
        };
        let Some(value) = args.get(index + 1).cloned() else {
            return Err(AppError::new(format!("{} is missing a value", args[index])));
        };
        if value.starts_with("--") {
            return Err(AppError::new(format!(
                "{} is missing a value (the following value starts with --)",
                args[index]
            )));
        }
        args.drain(index..=index + 1);
        values.push(value);
    }
    Ok(values)
}

/// Reject global options that have no effect for a given command.
///
/// The shared parser accepts the global flags for all commands; each command
/// then declares which ones it actually uses. This keeps the capability
/// matrix honest instead of silently ignoring an option.
pub fn reject_unsupported_global(
    command: &str,
    global: &GlobalArgs,
    allow_no_cache: bool,
    allow_cache_ttl: bool,
    allow_insecure_skip_host_key: bool,
) -> AppResult<()> {
    if !allow_no_cache && global.no_cache {
        return Err(AppError::new(format!(
            "--no-cache is not supported by {command}"
        )));
    }
    if !allow_cache_ttl && global.cache_ttl_ms.is_some() {
        return Err(AppError::new(format!(
            "--cache-ttl is not supported by {command}"
        )));
    }
    if !allow_insecure_skip_host_key && global.insecure_skip_host_key {
        return Err(AppError::new(format!(
            "--insecure-skip-host-key is not supported by {command}"
        )));
    }
    Ok(())
}

/// Emit a one-line warning when host-key verification is disabled.
pub fn warn_if_insecure(global: &GlobalArgs) {
    if global.insecure_skip_host_key {
        eprintln!(
            "[warn] host key verification is disabled (--insecure-skip-host-key); use only for debugging"
        );
    }
}

#[derive(Debug)]
pub struct InitConfigArgs {
    pub config_path: PathBuf,
    pub force: bool,
    pub help: bool,
    pub version: bool,
}

pub fn parse_init_config_args(argv: Vec<String>) -> AppResult<InitConfigArgs> {
    let mut config_path = default_config_path();
    let mut force = false;
    let mut help = false;
    let mut version = false;
    let mut iter = argv.into_iter();
    while let Some(current) = iter.next() {
        match current.as_str() {
            "--help" | "-h" => help = true,
            "--version" | "-v" => version = true,
            "--force" => force = true,
            "--config" => {
                config_path = PathBuf::from(
                    iter.next()
                        .ok_or_else(|| AppError::new("--config is missing a value"))?,
                );
            }
            other if other.starts_with('-') => {
                return Err(AppError::new(format!(
                    "Unsupported init-config option: {}",
                    other
                )))
            }
            other => {
                return Err(AppError::new(format!(
                    "Unexpected init-config argument: {}",
                    other
                )))
            }
        }
    }
    Ok(InitConfigArgs {
        config_path,
        force,
        help,
        version,
    })
}

pub fn parse_execute_args(argv: Vec<String>) -> AppResult<ExecuteArgs> {
    let mut global = parse_global_args(argv)?;
    let mut args = global.args.clone();
    let (help, version) = take_help_version(&mut args);
    global.help |= help;
    global.version |= version;
    if global.help || global.version {
        return Ok(ExecuteArgs {
            global,
            connection_name: String::new(),
            command: String::new(),
            command_file: None,
            directory: None,
            timeout_ms: 30000,
            pty: None,
        });
    }
    let connection_option = take_option(&mut args, &["--connection", "-c"])?;
    let command_option = take_option(&mut args, &["--command"])?;
    let command_file = take_option(&mut args, &["--command-file"])?;
    let directory = take_option(&mut args, &["--directory", "-d"])?;
    let timeout_value = take_option(&mut args, &["--timeout", "-t"])?;
    let pty = take_bool_flag_pair(&mut args, "--pty", "--no-pty")?;
    let positionals = take_positionals(&mut args)?;
    if command_option.is_some() && command_file.is_some() {
        return Err(AppError::new(
            "--command and --command-file are mutually exclusive; keep only one",
        ));
    }
    let mut remaining = positionals.into_iter();
    let connection_name = connection_option
        .or_else(|| remaining.next())
        .ok_or_else(|| {
            AppError::new(
                "connectionName is required (pass it as a positional argument or with --connection); \
                 see --help for details",
            )
        })?;
    let command = if command_option.is_some() || command_file.is_some() {
        String::new()
    } else {
        remaining.next().unwrap_or_default()
    };
    let extra: Vec<String> = remaining.collect();
    if !extra.is_empty() {
        return Err(AppError::new(format!(
            "Unexpected extra positional arguments: {}",
            extra.join(" ")
        )));
    }
    let command = command_option.unwrap_or(command);
    if command.is_empty() && command_file.is_none() {
        return Err(AppError::new(
            "command is required (pass it as a positional argument or with --command/--command-file). Run --help for details",
        ));
    }
    let timeout_ms = match timeout_value {
        Some(value) => normalize_positive_u64(
            &value,
            "timeout must be a positive integer value in milliseconds",
        )?,
        None => 30000,
    };
    Ok(ExecuteArgs {
        global,
        connection_name,
        command,
        command_file,
        directory,
        timeout_ms,
        pty,
    })
}

pub fn take_bool_flag_pair(
    args: &mut Vec<String>,
    true_name: &str,
    false_name: &str,
) -> AppResult<Option<bool>> {
    let true_count = args
        .iter()
        .filter(|item| item.as_str() == true_name)
        .count();
    let false_count = args
        .iter()
        .filter(|item| item.as_str() == false_name)
        .count();
    if true_count > 1 {
        return Err(AppError::new(format!(
            "{} was provided more than once",
            true_name
        )));
    }
    if false_count > 1 {
        return Err(AppError::new(format!(
            "{} was provided more than once",
            false_name
        )));
    }
    if true_count == 1 && false_count == 1 {
        return Err(AppError::new(format!(
            "only one of {} and {} can be used",
            true_name, false_name
        )));
    }
    if let Some(index) = args.iter().position(|item| item == true_name) {
        args.remove(index);
        return Ok(Some(true));
    }
    if let Some(index) = args.iter().position(|item| item == false_name) {
        args.remove(index);
        return Ok(Some(false));
    }
    Ok(None)
}

pub fn parse_transfer_args(argv: Vec<String>, mode: &str) -> AppResult<TransferArgs> {
    let mut global = parse_global_args(argv)?;
    let mut args = global.args.clone();
    let (help, version) = take_help_version(&mut args);
    global.help |= help;
    global.version |= version;
    if global.help || global.version {
        return Ok(TransferArgs {
            global,
            connection_name: String::new(),
            local_path: String::new(),
            remote_path: String::new(),
        });
    }
    let connection_option = take_option(&mut args, &["--connection", "-c"])?;
    let local_option = take_option(&mut args, &["--local", "-l"])?;
    let remote_option = take_option(&mut args, &["--remote", "-r"])?;
    let positionals = take_positionals(&mut args)?;
    let mut remaining = positionals.into_iter();
    let connection_name = connection_option
        .or_else(|| remaining.next())
        .ok_or_else(|| {
            AppError::new(
                "connectionName is required (pass it as a positional argument or with --connection); \
                 see --help for details",
            )
        })?;
    let (local_path, remote_path) = if mode == "upload" {
        (
            local_option.or_else(|| remaining.next()),
            remote_option.or_else(|| remaining.next()),
        )
    } else {
        let remote = remote_option.or_else(|| remaining.next());
        let local = local_option.or_else(|| remaining.next());
        (local, remote)
    };
    let extra: Vec<String> = remaining.collect();
    if !extra.is_empty() {
        return Err(AppError::new(format!(
            "Unexpected extra positional arguments: {}",
            extra.join(" ")
        )));
    }
    let Some(local_path) = local_path else {
        return Err(AppError::new(
            "localPath is required (pass it as a positional argument or with --local). Run --help for details",
        ));
    };
    let Some(remote_path) = remote_path else {
        return Err(AppError::new(
            "remotePath is required (pass it as a positional argument or with --remote). Run --help for details",
        ));
    };
    Ok(TransferArgs {
        global,
        connection_name,
        local_path,
        remote_path,
    })
}

pub fn resolve_execute_command(
    _configs: &[crate::config::Connection],
    parsed: &ExecuteArgs,
) -> AppResult<String> {
    let Some(command_file) = parsed.command_file.as_ref() else {
        return Ok(parsed.command.clone());
    };
    let path =
        crate::utils::path_absolute_from(std::path::Path::new(command_file), &env::current_dir()?)?;
    std::fs::read_to_string(&path).map_err(|error| {
        AppError::new(format!(
            "Failed to read command-file: {}, {}",
            path.display(),
            error
        ))
    })
}

#[derive(Debug)]
pub enum ToolAction {
    List,
    Run { tool: String },
    Schema { tool: String },
}

#[derive(Debug)]
pub struct ToolCli {
    pub global: GlobalArgs,
    pub action: ToolAction,
    pub connection_name: Option<String>,
    pub args_stdin: bool,
    pub json: bool,
    pub dry_run: bool,
    pub timeout_ms: Option<u64>,
    pub max_output_bytes: Option<usize>,
}

pub fn parse_tool_args(argv: Vec<String>) -> AppResult<ToolCli> {
    let mut config_path: Option<PathBuf> = None;
    let mut help = false;
    let mut version = false;
    let mut no_cache = false;
    let mut insecure_skip_host_key = false;
    let mut json = false;
    let mut dry_run = false;
    let mut timeout_ms = None;
    let mut max_output_bytes = None;
    let mut connection_name = None;
    let mut args_stdin = false;
    let mut positionals: Vec<String> = Vec::new();

    let mut iter = argv.into_iter();
    while let Some(current) = iter.next() {
        match current.as_str() {
            "--help" | "-h" => help = true,
            "--version" | "-v" => version = true,
            "--json" => json = true,
            "--no-cache" => no_cache = true,
            "--insecure-skip-host-key" => insecure_skip_host_key = true,
            "--dry-run" => dry_run = true,
            "--config" => {
                let value = iter
                    .next()
                    .ok_or_else(|| AppError::new("--config is missing a value"))?;
                set_option_once(&mut config_path, PathBuf::from(value), "--config")?;
            }
            "--conn" | "--connection" | "-c" => {
                let value = iter
                    .next()
                    .ok_or_else(|| AppError::new("--conn is missing a value"))?;
                set_option_once(&mut connection_name, value, "--conn")?;
            }
            "--args-stdin" => {
                args_stdin = true;
            }
            "--timeout" | "-t" => {
                let value = iter
                    .next()
                    .ok_or_else(|| AppError::new("--timeout is missing a value"))?;
                let parsed = normalize_positive_u64(
                    &value,
                    "timeout must be a positive integer value in milliseconds",
                )?;
                set_option_once(&mut timeout_ms, parsed, "--timeout")?;
            }
            "--max-output-bytes" => {
                let value = iter
                    .next()
                    .ok_or_else(|| AppError::new("--max-output-bytes is missing a value"))?;
                let parsed = normalize_positive_u64(
                    &value,
                    "max-output-bytes must be a positive integer byte count",
                )?;
                set_option_once(&mut max_output_bytes, parsed as usize, "--max-output-bytes")?;
            }
            other if other.starts_with("--") => {
                return Err(AppError::new(format!("Unsupported option: {other}")));
            }
            other => positionals.push(other.to_string()),
        }
    }

    let global = GlobalArgs {
        config_path: config_path.unwrap_or_else(default_config_path),
        help,
        version,
        no_cache,
        insecure_skip_host_key,
        cache_ttl_ms: None,
        args: Vec::new(),
    };

    if help || version {
        return Ok(ToolCli {
            global,
            action: ToolAction::List,
            connection_name,
            args_stdin,
            json,
            dry_run,
            timeout_ms,
            max_output_bytes,
        });
    }

    let action = match positionals.first().map(String::as_str) {
        Some("list") => ToolAction::List,
        Some("run") => {
            let tool = positionals.get(1).cloned().ok_or_else(|| {
                AppError::new("tool run requires a tool name: `tool run <tool> --conn <name> --args-stdin`")
            })?;
            if positionals.len() > 2 {
                return Err(AppError::new(format!(
                    "Unexpected extra positional arguments: {}",
                    positionals[2..].join(" ")
                )));
            }
            ToolAction::Run { tool }
        }
        Some("schema") => {
            let tool = positionals.get(1).cloned().ok_or_else(|| {
                AppError::new("tool schema requires a tool name: `tool schema <tool> --json`")
            })?;
            if positionals.len() > 2 {
                return Err(AppError::new(format!(
                    "Unexpected extra positional arguments: {}",
                    positionals[2..].join(" ")
                )));
            }
            ToolAction::Schema { tool }
        }
        Some(other) => {
            return Err(AppError::new(format!(
                "Unknown tool action: {other}. Use `tool list` or `tool run <tool>`"
            )))
        }
        None => {
            return Err(AppError::new(
                "tool requires an action: `tool list` or `tool run <tool>`",
            ))
        }
    };

    Ok(ToolCli {
        global,
        action,
        connection_name,
        args_stdin,
        json,
        dry_run,
        timeout_ms,
        max_output_bytes,
    })
}

#[derive(Debug)]
pub struct McpServeCli {
    pub config_path: PathBuf,
    pub help: bool,
    pub version: bool,
    pub transport: String,
    pub host: String,
    pub port: u16,
    pub profile: String,
    pub allow_tools: Option<Vec<String>>,
}

pub fn parse_mcp_serve_args(argv: Vec<String>) -> AppResult<McpServeCli> {
    let mut config_path = default_config_path();
    let mut help = false;
    let mut version = false;
    let mut transport = "stdio".to_string();
    let mut host = "127.0.0.1".to_string();
    let mut port: u16 = 9100;
    let mut profile = "readonly".to_string();
    let mut allow_tools: Option<Vec<String>> = None;
    let mut iter = argv.into_iter();
    while let Some(current) = iter.next() {
        match current.as_str() {
            "--help" | "-h" => help = true,
            "--version" | "-v" => version = true,
            "--transport" => {
                transport = iter
                    .next()
                    .ok_or_else(|| AppError::new("--transport is missing a value"))?;
            }
            "--host" => {
                host = iter
                    .next()
                    .ok_or_else(|| AppError::new("--host is missing a value"))?;
            }
            "--port" => {
                let raw = iter
                    .next()
                    .ok_or_else(|| AppError::new("--port is missing a value"))?;
                port = raw
                    .parse::<u16>()
                    .map_err(|_| AppError::new("--port must be a valid port number"))?;
            }
            "--profile" => {
                profile = iter
                    .next()
                    .ok_or_else(|| AppError::new("--profile is missing a value"))?;
            }
            "--allow-tools" => {
                let raw = iter
                    .next()
                    .ok_or_else(|| AppError::new("--allow-tools is missing a value"))?;
                let list: Vec<String> = raw
                    .split(',')
                    .map(|item| item.trim().to_string())
                    .filter(|item| !item.is_empty())
                    .collect();
                allow_tools = Some(list);
            }
            "--config" => {
                config_path = PathBuf::from(
                    iter.next()
                        .ok_or_else(|| AppError::new("--config is missing a value"))?,
                );
            }
            other if other.starts_with("--") => {
                return Err(AppError::new(format!("Unsupported option: {other}")));
            }
            other => {
                return Err(AppError::new(format!(
                    "Unexpected extra positional arguments: {other}"
                )));
            }
        }
    }
    if !help && !version {
        if !matches!(
            transport.as_str(),
            "stdio" | "http" | "streamable-http" | "streamable_http"
        ) {
            return Err(AppError::new(format!(
                "Invalid --transport: {}; expected stdio, http, streamable-http or streamable_http",
                transport
            )));
        }
        if !matches!(profile.as_str(), "readonly" | "full") {
            return Err(AppError::new(format!(
                "Invalid --profile: {}; expected readonly or full",
                profile
            )));
        }
    }
    Ok(McpServeCli {
        config_path,
        help,
        version,
        transport,
        host,
        port,
        profile,
        allow_tools,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_exec_allows_cache_mode() {
        let parsed = parse_execute_args(vec!["server".into(), "pwd".into()]).unwrap();
        assert!(!parsed.global.no_cache);
        assert_eq!(parsed.connection_name, "server");
        assert_eq!(parsed.command, "pwd");
    }

    #[test]
    fn parse_exec_supports_named_arguments() {
        let parsed = parse_execute_args(vec![
            "--no-cache".into(),
            "--pty".into(),
            "--connection".into(),
            "server".into(),
            "--command".into(),
            "pwd".into(),
            "--timeout".into(),
            "1000".into(),
        ])
        .unwrap();
        assert_eq!(parsed.connection_name, "server");
        assert_eq!(parsed.command, "pwd");
        assert_eq!(parsed.timeout_ms, 1000);
        assert_eq!(parsed.pty, Some(true));
    }

    #[test]
    fn parse_exec_rejects_conflicting_pty_flags() {
        let err = parse_execute_args(vec![
            "--pty".into(),
            "--no-pty".into(),
            "server".into(),
            "pwd".into(),
        ])
        .unwrap_err();
        assert!(err.to_string().contains("only one of --pty and --no-pty"));
    }

    #[test]
    fn parse_exec_supports_command_file() {
        let parsed = parse_execute_args(vec![
            "--connection".into(),
            "server".into(),
            "--command-file".into(),
            "script.sh".into(),
        ])
        .unwrap();
        assert_eq!(parsed.connection_name, "server");
        assert_eq!(parsed.command_file.as_deref(), Some("script.sh"));
        assert_eq!(parsed.command, "");
    }

    #[test]
    fn parse_exec_rejects_mixed_command_sources() {
        let err = parse_execute_args(vec![
            "--connection".into(),
            "server".into(),
            "--command".into(),
            "pwd".into(),
            "--command-file".into(),
            "script.sh".into(),
        ])
        .unwrap_err();
        assert!(err
            .to_string()
            .contains("--command and --command-file are mutually exclusive"));
    }

    #[test]
    fn resolve_exec_reads_multiline_command_file() {
        let original_dir = env::current_dir().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let command_file = dir.path().join("script.sh");
        std::fs::write(&command_file, "echo start\necho end\n").unwrap();
        env::set_current_dir(dir.path()).unwrap();
        let connection = crate::config::normalize_entry(
            serde_json::from_str(
                r#"{"name":"server","host":"127.0.0.1","username":"root","password":"p"}"#,
            )
            .unwrap(),
            0,
        )
        .unwrap();
        let parsed = parse_execute_args(vec![
            "--connection".into(),
            "server".into(),
            "--command-file".into(),
            "script.sh".into(),
        ])
        .unwrap();
        let command = resolve_execute_command(&[connection], &parsed).unwrap();
        env::set_current_dir(original_dir).unwrap();
        assert_eq!(command, "echo start\necho end\n");
    }

    #[test]
    fn parse_global_rejects_json_for_shared_commands() {
        let error = parse_global_args(vec!["--json".into()]).unwrap_err();
        assert!(error.to_string().contains("tool and sync"));
    }

    #[test]
    fn take_all_options_collects_repeated_values() {
        let mut args = vec![
            "-L".to_string(),
            "15432:localhost:5432".to_string(),
            "--connection".to_string(),
            "db".to_string(),
            "-L".to_string(),
            "8080:web:80".to_string(),
        ];
        let values = take_all_options(&mut args, &["--local", "-L"]).unwrap();
        assert_eq!(values, vec!["15432:localhost:5432", "8080:web:80"]);
        assert_eq!(args, vec!["--connection", "db"]);
    }

    #[test]
    fn take_all_options_rejects_missing_value() {
        let mut args = vec!["-L".to_string(), "--connection".to_string()];
        let error = take_all_options(&mut args, &["-L"]).unwrap_err();
        assert!(error.to_string().contains("-L is missing a value"));
    }

    #[test]
    fn reject_unsupported_global_reports_first_unused_flag() {
        let mut global = empty_global_args();
        global.no_cache = true;
        let error = reject_unsupported_global("list", &global, false, false, false).unwrap_err();
        assert!(error.to_string().contains("--no-cache is not supported by list"));

        let mut global = empty_global_args();
        global.cache_ttl_ms = Some(1000);
        let error = reject_unsupported_global("shell", &global, true, false, true).unwrap_err();
        assert!(error.to_string().contains("--cache-ttl is not supported by shell"));

        let mut global = empty_global_args();
        global.insecure_skip_host_key = true;
        let error = reject_unsupported_global("list", &global, true, true, false).unwrap_err();
        assert!(error
            .to_string()
            .contains("--insecure-skip-host-key is not supported by list"));

        let mut global = empty_global_args();
        global.insecure_skip_host_key = true;
        reject_unsupported_global("shell", &global, false, false, true).unwrap();
    }

    #[test]
    fn parse_init_config_supports_config_and_force() {
        let parsed = parse_init_config_args(vec![
            "--config".into(),
            "/tmp/custom.json".into(),
            "--force".into(),
        ])
        .unwrap();
        assert_eq!(parsed.config_path, PathBuf::from("/tmp/custom.json"));
        assert!(parsed.force);
        assert!(!parsed.help);
    }

    #[test]
    fn parse_init_config_accepts_help_without_positionals() {
        let parsed = parse_init_config_args(vec!["--help".into()]).unwrap();
        assert!(parsed.help);
    }

    #[test]
    fn parse_tool_list_sets_json_flag() {
        let cli = parse_tool_args(vec!["list".into(), "--json".into()]).unwrap();
        assert!(cli.json);
        assert!(matches!(cli.action, ToolAction::List));
    }

    #[test]
    fn parse_tool_run_collects_tool_connection_and_args() {
        let cli = parse_tool_args(vec![
            "run".into(),
            "exec".into(),
            "--conn".into(),
            "box".into(),
            "--args-stdin".into(),
            "--json".into(),
            "--dry-run".into(),
        ])
        .unwrap();
        assert_eq!(cli.connection_name.as_deref(), Some("box"));
        assert!(cli.json && cli.dry_run);
        assert!(cli.args_stdin);
        match cli.action {
            ToolAction::Run { tool } => assert_eq!(tool, "exec"),
            _ => panic!("expected run action"),
        }
    }

    #[test]
    fn parse_tool_run_accepts_output_budget() {
        let cli = parse_tool_args(vec![
            "run".into(),
            "exec".into(),
            "--conn".into(),
            "box".into(),
            "--args-stdin".into(),
            "--max-output-bytes".into(),
            "1024".into(),
        ])
        .unwrap();
        assert_eq!(cli.max_output_bytes, Some(1024));
    }

    #[test]
    fn parse_tool_run_without_stdin_defaults_to_empty_args() {
        let cli = parse_tool_args(vec![
            "run".into(),
            "exec".into(),
            "--conn".into(),
            "box".into(),
            "--json".into(),
        ])
        .unwrap();
        assert!(!cli.args_stdin);
    }

    #[test]
    fn parse_tool_schema_collects_tool_name() {
        let cli = parse_tool_args(vec!["schema".into(), "exec".into()]).unwrap();
        match cli.action {
            ToolAction::Schema { tool } => assert_eq!(tool, "exec"),
            _ => panic!("expected schema action"),
        }
    }

    #[test]
    fn parse_tool_rejects_unknown_action() {
        assert!(parse_tool_args(vec!["bogus".into()]).is_err());
    }

    #[test]
    fn parse_exec_allows_named_connection_with_positional_command() {
        let parsed = parse_execute_args(vec![
            "--connection".into(),
            "server".into(),
            "uptime".into(),
        ])
        .unwrap();
        assert_eq!(parsed.connection_name, "server");
        assert_eq!(parsed.command, "uptime");
    }

    #[test]
    fn parse_exec_rejects_unknown_short_option() {
        let error =
            parse_execute_args(vec!["-z".into(), "server".into(), "cmd".into()]).unwrap_err();
        assert!(error.to_string().contains("Unsupported option: -z"));
    }

    #[test]
    fn parse_exec_accepts_help_after_positionals() {
        let parsed = parse_execute_args(vec!["server".into(), "--help".into()]).unwrap();
        assert!(parsed.global.help);
    }

    #[test]
    fn parse_exec_rejects_extra_positional() {
        let error = parse_execute_args(vec![
            "--connection".into(),
            "server".into(),
            "pwd".into(),
            "extra".into(),
        ])
        .unwrap_err();
        assert!(error
            .to_string()
            .contains("Unexpected extra positional arguments: extra"));
    }

    #[test]
    fn parse_upload_fills_positional_after_named_remote() {
        let parsed = parse_transfer_args(
            vec![
                "--connection".into(),
                "box".into(),
                "--remote".into(),
                "/b".into(),
                "./a".into(),
            ],
            "upload",
        )
        .unwrap();
        assert_eq!(parsed.connection_name, "box");
        assert_eq!(parsed.local_path, "./a");
        assert_eq!(parsed.remote_path, "/b");
    }

    #[test]
    fn parse_download_fills_positional_after_named_local() {
        let parsed = parse_transfer_args(
            vec![
                "--connection".into(),
                "box".into(),
                "--local".into(),
                "./a".into(),
                "/b".into(),
            ],
            "download",
        )
        .unwrap();
        assert_eq!(parsed.remote_path, "/b");
        assert_eq!(parsed.local_path, "./a");
    }

    #[test]
    fn expand_equals_splits_long_option_values() {
        assert_eq!(
            expand_equals(vec!["--since=a=b".into(), "x".into()]),
            vec!["--since".to_string(), "a=b".to_string(), "x".to_string()]
        );
        assert_eq!(
            expand_equals(vec!["-x=y".into()]),
            vec!["-x=y".to_string()]
        );
    }

    #[test]
    fn parse_global_rejects_duplicate_config() {
        let error = parse_global_args(vec![
            "--config".into(),
            "a.json".into(),
            "--config".into(),
            "b.json".into(),
        ])
        .unwrap_err();
        assert!(error
            .to_string()
            .contains("--config was provided more than once"));
    }

    #[test]
    fn parse_global_rejects_no_cache_with_cache_ttl() {
        let error = parse_global_args(vec![
            "--no-cache".into(),
            "--cache-ttl".into(),
            "1000".into(),
        ])
        .unwrap_err();
        assert!(error
            .to_string()
            .contains("--cache-ttl has no effect with --no-cache"));
    }

    #[test]
    fn parse_tool_rejects_duplicate_connection() {
        let error = parse_tool_args(vec![
            "run".into(),
            "exec".into(),
            "--conn".into(),
            "a".into(),
            "--conn".into(),
            "b".into(),
        ])
        .unwrap_err();
        assert!(error.to_string().contains("--conn was provided more than once"));
    }

    #[test]
    fn parse_mcp_serve_rejects_unknown_transport() {
        let error =
            parse_mcp_serve_args(vec!["--transport".into(), "httpx".into()]).unwrap_err();
        assert!(error.to_string().contains("Invalid --transport: httpx"));
    }

    #[test]
    fn parse_mcp_serve_rejects_unknown_profile() {
        let error = parse_mcp_serve_args(vec!["--profile".into(), "bogus".into()]).unwrap_err();
        assert!(error.to_string().contains("Invalid --profile: bogus"));
    }

    fn empty_global_args() -> GlobalArgs {
        GlobalArgs {
            config_path: PathBuf::from("config.json"),
            help: false,
            version: false,
            no_cache: false,
            insecure_skip_host_key: false,
            cache_ttl_ms: None,
            args: Vec::new(),
        }
    }
}