use crate::config::{default_config_path, ExecuteArgs, GlobalArgs, TransferArgs};
use crate::error::{AppError, AppResult};
use crate::utils::normalize_positive_u64;
use std::env;
use std::path::PathBuf;

pub fn parse_global_args(argv: Vec<String>) -> AppResult<GlobalArgs> {
    let mut args = argv.into_iter().peekable();
    let mut config_path = default_config_path();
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
                cache_ttl_ms = Some(ttl);
            }
            "--config" => {
                let value = args
                    .next()
                    .ok_or_else(|| AppError::new("--config is missing a value"))?;
                config_path = PathBuf::from(value);
            }
            _ => {
                remaining.push(current);
                remaining.extend(args);
                break;
            }
        }
    }
    Ok(GlobalArgs {
        config_path,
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

pub fn take_positional(args: &mut Vec<String>, field_name: &str) -> AppResult<Option<String>> {
    if args.is_empty() {
        return Ok(None);
    }
    let value = args.remove(0);
    if value.starts_with("--") {
        return Err(AppError::new(format!(
            "unexpected positional argument for {}: {}",
            field_name, value
        )));
    }
    Ok(Some(value))
}

pub fn ensure_no_mixed(
    named: &Option<String>,
    positional: &Option<String>,
    field_name: &str,
) -> AppResult<()> {
    if named.is_some() && positional.is_some() {
        return Err(AppError::new(format!(
            "{} was provided both as an option and as a positional argument; keep only one",
            field_name
        )));
    }
    Ok(())
}

pub fn ensure_no_unknown_options(args: &[String]) -> AppResult<()> {
    if let Some(unknown) = args.iter().find(|item| item.starts_with("--")) {
        return Err(AppError::new(format!("Unsupported option: {}", unknown)));
    }
    Ok(())
}

pub fn ensure_no_extra_positionals(args: &[String]) -> AppResult<()> {
    if !args.is_empty() {
        return Err(AppError::new(format!(
            "Unexpected extra positional arguments: {}",
            args.join(" ")
        )));
    }
    Ok(())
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
    let global = parse_global_args(argv)?;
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
    let mut args = global.args.clone();
    let connection_option = take_option(&mut args, &["--connection", "-c"])?;
    let command_option = take_option(&mut args, &["--command"])?;
    let command_file = take_option(&mut args, &["--command-file"])?;
    let directory = take_option(&mut args, &["--directory", "-d"])?;
    let timeout_value = take_option(&mut args, &["--timeout", "-t"])?;
    let pty = take_bool_flag_pair(&mut args, "--pty", "--no-pty")?;
    let connection_positional = take_positional(&mut args, "connectionName")?;
    let command_positional = take_positional(&mut args, "command")?;
    ensure_no_mixed(&connection_option, &connection_positional, "connectionName")?;
    ensure_no_mixed(&command_option, &command_positional, "command")?;
    ensure_no_mixed(&command_file, &command_positional, "command")?;
    if command_option.is_some() && command_file.is_some() {
        return Err(AppError::new(
            "--command and --command-file are mutually exclusive; keep only one",
        ));
    }
    ensure_no_unknown_options(&args)?;
    ensure_no_extra_positionals(&args)?;
    let connection_name = connection_option.or(connection_positional).ok_or_else(|| {
        AppError::new(
            "connectionName is required (pass it as a positional argument or with --connection); \
             see --help for details",
        )
    })?;
    let command = command_option.or(command_positional).unwrap_or_default();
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

pub fn resolve_value(
    args: &mut Vec<String>,
    names: &[&str],
    field_name: &str,
) -> AppResult<Option<String>> {
    match take_option(args, names)? {
        Some(value) => Ok(Some(value)),
        None => take_positional(args, field_name),
    }
}

pub fn parse_transfer_args(argv: Vec<String>, mode: &str) -> AppResult<TransferArgs> {
    let global = parse_global_args(argv)?;
    if global.help || global.version {
        return Ok(TransferArgs {
            global,
            connection_name: String::new(),
            local_path: String::new(),
            remote_path: String::new(),
        });
    }
    let mut args = global.args.clone();
    let connection_name = resolve_value(&mut args, &["--connection", "-c"], "connectionName")?;
    let (local_path, remote_path) = if mode == "upload" {
        (
            resolve_value(&mut args, &["--local", "-l"], "localPath")?,
            resolve_value(&mut args, &["--remote", "-r"], "remotePath")?,
        )
    } else {
        let remote = resolve_value(&mut args, &["--remote", "-r"], "remotePath")?;
        let local = resolve_value(&mut args, &["--local", "-l"], "localPath")?;
        (local, remote)
    };
    ensure_no_unknown_options(&args)?;
    ensure_no_extra_positionals(&args)?;
    let Some(connection_name) = connection_name else {
        return Err(AppError::new(
            "connectionName is required (pass it as a positional argument or with --connection); \
             see --help for details",
        ));
    };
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
    let mut config_path = default_config_path();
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
                config_path = PathBuf::from(
                    iter.next()
                        .ok_or_else(|| AppError::new("--config is missing a value"))?,
                );
            }
            "--conn" | "--connection" | "-c" => {
                connection_name = Some(
                    iter.next()
                        .ok_or_else(|| AppError::new("--conn is missing a value"))?,
                );
            }
            "--args-stdin" => {
                args_stdin = true;
            }
            "--timeout" | "-t" => {
                let value = iter
                    .next()
                    .ok_or_else(|| AppError::new("--timeout is missing a value"))?;
                timeout_ms = Some(normalize_positive_u64(
                    &value,
                    "timeout must be a positive integer value in milliseconds",
                )?);
            }
            "--max-output-bytes" => {
                let value = iter
                    .next()
                    .ok_or_else(|| AppError::new("--max-output-bytes is missing a value"))?;
                let parsed = normalize_positive_u64(
                    &value,
                    "max-output-bytes must be a positive integer byte count",
                )?;
                max_output_bytes = Some(parsed as usize);
            }
            other if other.starts_with("--") => {
                return Err(AppError::new(format!("Unsupported option: {other}")));
            }
            other => positionals.push(other.to_string()),
        }
    }

    let global = GlobalArgs {
        config_path,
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