use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::Arc;

use rmcp::{
    ErrorData as McpError, RoleServer, ServerHandler,
    model::{
        CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, Implementation,
        ListToolsResult, PaginatedRequestParams, ServerCapabilities, ServerConfig, Tool,
        ToolAnnotations,
    },
    service::RequestContext,
};

use crate::mcp::profile::{self, McpProfile};
use crate::tool::definition::{ToolDefinition, tool_definitions};

fn tool_failure(code: &str, message: String) -> CallToolResult {
    CallToolResult::error(vec![ContentBlock::text(
        serde_json::json!({ "error": { "code": code, "message": message } }).to_string(),
    )])
}

fn tool_success(value: serde_json::Value) -> CallToolResult {
    CallToolResult::success(vec![ContentBlock::text(value.to_string())])
}

fn render_tool_result(result: crate::tool::result::ToolResult) -> CallToolResult {
    let payload = serde_json::to_value(&result).unwrap_or(serde_json::Value::Null);
    if result.success {
        tool_success(payload)
    } else {
        CallToolResult::error(vec![ContentBlock::text(payload.to_string())])
    }
}

fn mcp_input_schema(
    definition: &ToolDefinition,
) -> Arc<rmcp::model::JsonObject> {
    let mut schema = definition.input_schema.clone();
    let Some(object) = schema.as_object_mut() else {
        return Arc::new(rmcp::model::object(serde_json::json!({
            "type": "object",
            "properties": {
                "connection": { "type": "string", "description": "Connection name defined in the config" }
            },
            "required": ["connection"],
            "additionalProperties": false,
        })));
    };
    let mut properties = object
        .get("properties")
        .and_then(|value| value.as_object())
        .cloned()
        .unwrap_or_default();
    properties.insert(
        "connection".to_string(),
        serde_json::json!({ "type": "string", "description": "Connection name defined in the config" }),
    );
    object.insert(
        "properties".to_string(),
        serde_json::Value::Object(properties),
    );
    let mut required: Vec<serde_json::Value> = object
        .get("required")
        .and_then(|value| value.as_array())
        .cloned()
        .unwrap_or_default();
    if !required.iter().any(|item| item.as_str() == Some("connection")) {
        required.push(serde_json::Value::String("connection".to_string()));
    }
    object.insert("required".to_string(), serde_json::Value::Array(required));
    object.insert(
        "additionalProperties".to_string(),
        serde_json::Value::Bool(false),
    );
    match schema {
        serde_json::Value::Object(map) => Arc::new(map),
        _ => Arc::new(rmcp::model::JsonObject::new()),
    }
}

fn mcp_tool(definition: &ToolDefinition) -> Tool {
    let read_only = matches!(
        definition.risk_level,
        crate::tool::definition::ToolRiskLevel::ReadOnly
    );
    let annotations = ToolAnnotations::new()
        .read_only(read_only)
        .destructive(!read_only)
        .open_world(false);
    Tool::new(
        definition.name,
        definition.description,
        mcp_input_schema(definition),
    )
    .with_annotations(annotations)
}

fn all_mcp_tools() -> Vec<Tool> {
    tool_definitions().iter().map(mcp_tool).collect()
}

fn default_timeout_ms(tool: &str, args: &serde_json::Value) -> u64 {
    if let Some(value) = args.get("timeout_ms").and_then(|item| item.as_u64()) {
        if value > 0 {
            return value;
        }
    }
    match tool {
        "upload" | "download" => 120_000,
        "apply_patch" => 60_000,
        _ => 30_000,
    }
}

#[derive(Clone)]
pub struct McpServerHandler {
    config_path: PathBuf,
    allowed_tools: Arc<BTreeSet<String>>,
    profile: McpProfile,
}

impl McpServerHandler {
    pub fn new(
        config_path: PathBuf,
        profile: McpProfile,
        enabled_tools: Option<Vec<String>>,
    ) -> Self {
        let allowed = profile::resolve_allowed_tools(profile, enabled_tools.as_deref());
        Self {
            config_path,
            allowed_tools: Arc::new(allowed),
            profile,
        }
    }

    async fn run_remote_tool(
        &self,
        tool: &str,
        connection_name: &str,
        args: serde_json::Value,
        timeout_ms: u64,
    ) -> CallToolResult {
        // Preferred path: the pooled daemon owns the SSH connection, so
        // frequent agent calls skip the per-call handshake cost.
        match self.run_via_daemon(tool, connection_name, args.clone(), timeout_ms).await {
            Ok(result) => result,
            Err(error) => {
                eprintln!(
                    "[mcp] daemon unavailable ({error}), falling back to direct connection"
                );
                self.run_remote_tool_direct(tool, connection_name, args, timeout_ms)
                    .await
            }
        }
    }

    /// Executes one tool through the daemon connection pool. Blocking IPC is
    /// isolated on a blocking thread so the async runtime workers stay free.
    async fn run_via_daemon(
        &self,
        tool: &str,
        connection_name: &str,
        args: serde_json::Value,
        timeout_ms: u64,
    ) -> Result<CallToolResult, String> {
        let config_path = self.config_path.clone();
        let tool = tool.to_string();
        let connection_name = connection_name.to_string();
        let value = tokio::task::spawn_blocking(move || {
            crate::config::prepare_connection_config(&config_path, &connection_name)?;
            crate::daemon::request_daemon_tool(
                &config_path,
                &connection_name,
                &tool,
                &args,
                timeout_ms,
                None,
                false,
                false,
                None,
            )
        })
        .await
        .map_err(|error| format!("daemon task failed: {error}"))?
        .map_err(|error| error.to_string())?;
        let result: crate::tool::result::ToolResult = serde_json::from_value(value)
            .map_err(|error| format!("invalid daemon tool result: {error}"))?;
        Ok(render_tool_result(result))
    }

    /// Fallback: dedicated connection, no daemon. Kept for environments where
    /// the daemon cannot run; error codes here stay finer-grained
    /// (connect_failed / not_found / host_key_mismatch).
    async fn run_remote_tool_direct(
        &self,
        tool: &str,
        connection_name: &str,
        args: serde_json::Value,
        timeout_ms: u64,
    ) -> CallToolResult {
        let configs = match crate::config::load_config_for_connection(
            &self.config_path,
            connection_name,
        ) {
            Ok(configs) => configs,
            Err(error) => return tool_failure("connect_failed", error.to_string()),
        };
        let connection = match crate::config::find_connection(&configs, connection_name) {
            Ok(connection) => connection,
            Err(error) => return tool_failure("not_found", error.to_string()),
        };
        let host_key = match crate::known_hosts::HostKeyContext::for_connection(
            &self.config_path,
            connection,
            false,
        ) {
            Ok(host_key) => host_key,
            Err(error) => return tool_failure("host_key_mismatch", error.to_string()),
        };
        let ctx = crate::tool::context::ToolContext::new();
        let outcome = match tokio::time::timeout(
            std::time::Duration::from_millis(timeout_ms),
            crate::tool::executor::execute_tool(&configs, connection, &host_key, tool, &args, &ctx),
        )
        .await
        {
            Ok(outcome) => outcome,
            Err(_) => crate::tool::result::ToolResult::fail(
                tool,
                crate::tool::error::ToolError::new(
                    crate::tool::error::ErrorCode::Timeout,
                    format!("tool timed out after {timeout_ms} ms"),
                ),
            ),
        };
        crate::tool::result::log_tool_audit(
            tool,
            connection_name,
            &outcome,
        );
        let payload = serde_json::to_value(&outcome).unwrap_or(serde_json::Value::Null);
        if outcome.success {
            tool_success(payload)
        } else {
            CallToolResult::error(vec![ContentBlock::text(payload.to_string())])
        }
    }
}

impl ServerHandler for McpServerHandler {
    fn get_info(&self) -> ServerConfig {
        let profile_label = match self.profile {
            McpProfile::Full => "full",
            McpProfile::ReadOnly => "read_only",
        };
        let instructions = format!(
            "ssh-wrapper MCP server. Profile: {profile_label}. \
             Remote execution backend over SSH/SFTP. Every tool takes an explicit \
             `connection` name plus its own arguments."
        );
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("ssh-wrapper", env!("CARGO_PKG_VERSION")))
            .with_instructions(instructions)
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, McpError> {
        let tool = request.name.to_string();
        if !profile::is_allowed(&self.allowed_tools, &tool) {
            return Ok(CallToolResponse::Complete(tool_failure(
                "tool_disabled",
                format!("tool '{tool}' is disabled by the active profile or configuration"),
            )));
        }
        if crate::tool::definition::find_tool(&tool).is_none() {
            return Ok(CallToolResponse::Complete(tool_failure(
                "not_found",
                format!("unknown tool: {tool}"),
            )));
        }
        let mut args_value = request
            .arguments
            .map(serde_json::Value::Object)
            .unwrap_or(serde_json::Value::Object(Default::default()));
        let connection_name = args_value
            .get("connection")
            .and_then(|value| value.as_str())
            .unwrap_or_default()
            .to_string();
        if connection_name.is_empty() {
            return Ok(CallToolResponse::Complete(tool_failure(
                "param_invalid",
                "missing required parameter 'connection'".to_string(),
            )));
        }
        if let Some(object) = args_value.as_object_mut() {
            object.remove("connection");
        }
        let timeout_ms = default_timeout_ms(&tool, &args_value);
        let result = self
            .run_remote_tool(&tool, &connection_name, args_value, timeout_ms)
            .await;
        Ok(CallToolResponse::Complete(result))
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, McpError> {
        let tools: Vec<Tool> = all_mcp_tools()
            .into_iter()
            .filter(|tool| profile::is_allowed(&self.allowed_tools, tool.name.as_ref()))
            .collect();
        Ok(ListToolsResult::with_all_items(tools))
    }

    fn get_tool(&self, name: &str) -> Option<Tool> {
        if !profile::is_allowed(&self.allowed_tools, name) {
            return None;
        }
        crate::tool::definition::find_tool(name).map(|definition| mcp_tool(&definition))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mcp_tools_match_cli_definitions() {
        let definitions = tool_definitions();
        let tools = all_mcp_tools();
        assert_eq!(definitions.len(), tools.len());
        for definition in &definitions {
            let tool = tools.iter().find(|item| item.name.as_ref() == definition.name).expect("mcp tool missing");
            assert_eq!(tool.description.as_deref(), Some(definition.description));
            let schema = serde_json::Value::Object((*tool.input_schema).clone());
            assert_eq!(schema.get("type"), Some(&serde_json::json!("object")));
            let required = schema.get("required").and_then(|value| value.as_array()).expect("required present");
            assert!(required.iter().any(|item| item.as_str() == Some("connection")));
            assert!(required.iter().any(|item| item.as_str().is_some_and(|name| name != "connection")));
        }
    }

    #[test]
    fn mcp_schema_injects_connection_without_dropping_tool_params() {
        let definition = crate::tool::definition::find_tool("exec").expect("exec defined");
        let schema = serde_json::Value::Object((*mcp_input_schema(&definition)).clone());
        let properties = schema.get("properties").and_then(|value| value.as_object()).expect("properties present");
        assert!(properties.contains_key("connection"));
        assert!(properties.contains_key("command"));
    }

    #[test]
    fn read_only_profile_hides_write_tools() {
        let handler = McpServerHandler::new(
            PathBuf::from("/tmp/config.json"),
            McpProfile::ReadOnly,
            None,
        );
        assert!(profile::is_allowed(&handler.allowed_tools, "read_file"));
        assert!(!profile::is_allowed(&handler.allowed_tools, "exec"));
        assert!(handler.get_tool("read_file").is_some());
        assert!(handler.get_tool("exec").is_none());
    }

    #[test]
    fn default_timeouts_follow_tool_kind() {
        let empty = serde_json::json!({});
        assert_eq!(default_timeout_ms("exec", &empty), 30_000);
        assert_eq!(default_timeout_ms("upload", &empty), 120_000);
        assert_eq!(default_timeout_ms("download", &empty), 120_000);
        assert_eq!(default_timeout_ms("apply_patch", &empty), 60_000);
        let with_override = serde_json::json!({ "timeout_ms": 5000 });
        assert_eq!(default_timeout_ms("exec", &with_override), 5000);
    }
}
