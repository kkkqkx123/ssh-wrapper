use serde_json::Value;

use crate::args::{ToolAction, ToolCli};
use crate::config::{find_connection, load_config_for_connection, prepare_connection_config};
use crate::error::{AppError, AppResult};
use crate::known_hosts::HostKeyContext;
use crate::tool::context::{ToolContext, DEFAULT_TOOL_TIMEOUT_MS};
use crate::tool::definition::tool_definitions;
use crate::tool::error::{ErrorCode, ToolError};
use crate::tool::executor::execute_tool;
use crate::tool::result::ToolResult;
use crate::utils;

/// Entry point for the `tool` subcommand. See HELP_TOOL in main.rs.
pub fn run(cli: ToolCli) -> AppResult<()> {
    match &cli.action {
        ToolAction::List => list_tools(cli.json),
        ToolAction::Run { tool } => run_tool(&cli, tool),
        ToolAction::Schema { tool } => schema_tool(tool),
    }
}

fn list_tools(json: bool) -> AppResult<()> {
    let definitions = tool_definitions();
    if json {
        let items: Vec<Value> = definitions.iter().map(|def| def.to_list_json()).collect();
        println!("{}", serde_json::to_string_pretty(&items)?);
    } else {
        println!("{:<12} {:<10} DESCRIPTION", "NAME", "RISK");
        for def in &definitions {
            println!(
                "{:<12} {:<10} {}",
                def.name,
                def.risk_level.as_str(),
                def.description
            );
        }
    }
    Ok(())
}

fn schema_tool(tool: &str) -> AppResult<()> {
    let Some(definition) = tool_definitions().into_iter().find(|item| item.name == tool) else {
        return Err(AppError::new(format!("unknown tool: {tool}")));
    };
    println!("{}", serde_json::to_string_pretty(&definition.input_schema)?);
    Ok(())
}

/// Resolve tool arguments from stdin. Stdin carries the sensitive payload
/// so process tables only show scalar flags. Empty input means an empty
/// object, keeping arg-free tools usable.
fn read_args_value(cli: &ToolCli) -> AppResult<Value> {
    if !cli.args_stdin {
        return Ok(Value::Object(serde_json::Map::new()));
    }
    let mut raw = String::new();
    std::io::Read::read_to_string(&mut std::io::stdin(), &mut raw)?;
    if raw.trim().is_empty() {
        return Ok(Value::Object(serde_json::Map::new()));
    }
    let value: Value = serde_json::from_str(&raw)
        .map_err(|error| AppError::new(format!("--args-stdin is not valid JSON: {error}")))?;
    if !value.is_object() {
        return Err(AppError::new("--args-stdin must be a JSON object"));
    }
    Ok(value)
}

/// Explicit CLI `--timeout` wins; otherwise the argument object may carry
/// `timeout_ms`; otherwise the built-in default applies.
fn resolve_timeout(cli_timeout: Option<u64>, args: &Value) -> u64 {
    if let Some(value) = cli_timeout {
        return value;
    }
    args.get("timeout_ms")
        .and_then(Value::as_u64)
        .filter(|value| *value > 0)
        .unwrap_or(DEFAULT_TOOL_TIMEOUT_MS)
}

fn run_tool(cli: &ToolCli, tool: &str) -> AppResult<()> {
    let connection_name = cli
        .connection_name
        .clone()
        .ok_or_else(|| AppError::new("--conn <connectionName> is required for `tool run`"))?;

    let args_value: Value = read_args_value(cli)?;

    prepare_connection_config(&cli.global.config_path, &connection_name)?;
    let configs = load_config_for_connection(&cli.global.config_path, &connection_name)?;
    let connection = find_connection(&configs, &connection_name)?;

    let timeout_ms = resolve_timeout(cli.timeout_ms, &args_value);

    if !cli.global.no_cache {
        match crate::daemon::request_daemon_tool(
            &cli.global.config_path,
            &connection_name,
            tool,
            &args_value,
            timeout_ms,
            cli.global.cache_ttl_ms,
            cli.global.insecure_skip_host_key,
            cli.dry_run,
            cli.max_output_bytes,
        ) {
            Ok(value) => {
                let mut result: ToolResult = serde_json::from_value(value)?;
                result.tool = tool.to_string();
                crate::tool::result::log_tool_audit(tool, &connection_name, &result);
                return emit(&result, cli.json);
            }
            Err(error) => {
                eprintln!("[tool] daemon unavailable ({error}), falling back to direct connection");
            }
        }
    }

    let mut context = ToolContext::new()
        .with_dry_run(cli.dry_run);
    if let Some(budget) = cli.max_output_bytes {
        context = context.with_max_output_bytes(budget);
    }
    let host_key = HostKeyContext::for_connection(
        &cli.global.config_path,
        connection,
        cli.global.insecure_skip_host_key,
    )?;

    let outcome = utils::run_with_timeout(timeout_ms, async {
        Ok::<ToolResult, AppError>(
            execute_tool(&configs, connection, &host_key, tool, &args_value, &context).await,
        )
    });

    let mut result = match outcome {
        Ok(result) => result,
        Err(error) => ToolResult::fail(tool, ToolError::new(ErrorCode::Timeout, error.to_string())),
    };
    result.tool = tool.to_string();
    crate::tool::result::log_tool_audit(tool, &connection_name, &result);

    emit(&result, cli.json)
}

fn emit(result: &ToolResult, json: bool) -> AppResult<()> {
    if json {
        println!("{}", serde_json::to_string_pretty(result)?);
        return Ok(());
    }
    if !result.stdout.is_empty() {
        println!("{}", result.stdout);
    }
    if result.success {
        if result.stdout.is_empty() {
            if let Some(data) = &result.data {
                println!("{}", serde_json::to_string_pretty(data)?);
            }
        }
        if result.truncated {
            eprintln!("[truncated] output exceeded the size budget");
        }
        eprintln!("[ok] {} ({} ms)", result.tool, result.duration_ms);
    } else {
        if !result.stderr.is_empty() {
            eprintln!("{}", result.stderr);
        }
        if let Some(error) = &result.error {
            eprintln!("[{}] {}", error.code.as_str(), error.message);
        } else {
            eprintln!("[failed] {}", result.tool);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn explicit_cli_timeout_wins_over_argument_timeout() {
        assert_eq!(resolve_timeout(Some(1000), &json!({"timeout_ms": 5000})), 1000);
    }

    #[test]
    fn argument_timeout_is_used_when_cli_timeout_is_absent() {
        assert_eq!(resolve_timeout(None, &json!({"timeout_ms": 5000})), 5000);
    }

    #[test]
    fn zero_or_missing_timeout_falls_back_to_default() {
        assert_eq!(
            resolve_timeout(None, &json!({"timeout_ms": 0})),
            DEFAULT_TOOL_TIMEOUT_MS
        );
        assert_eq!(resolve_timeout(None, &json!({})), DEFAULT_TOOL_TIMEOUT_MS);
    }
}
