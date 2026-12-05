use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::Arc;

use rmcp::{
    ErrorData as McpError, RoleServer, ServerHandler,
    handler::server::router::tool::ToolRouter,
    handler::server::tool::ToolCallContext,
    handler::server::wrapper::Parameters,
    model::{
        CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, Implementation,
        ListToolsResult, PaginatedRequestParams, ServerCapabilities, ServerConfig,
    },
    service::RequestContext,
    tool, tool_router,
};
use schemars::JsonSchema;
use serde::Deserialize;

use crate::mcp::profile::{self, McpProfile};

fn tool_failure(code: &str, message: String) -> CallToolResult {
    CallToolResult::error(vec![ContentBlock::text(
        serde_json::json!({ "error": { "code": code, "message": message } }).to_string(),
    )])
}

fn tool_success(value: serde_json::Value) -> CallToolResult {
    CallToolResult::success(vec![ContentBlock::text(value.to_string())])
}

#[derive(Debug, Deserialize, JsonSchema)]
struct ExecArgs {
    connection: String,
    command: String,
    directory: Option<String>,
    pty: Option<bool>,
    timeout_ms: Option<u64>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct ReadFileArgs {
    connection: String,
    path: String,
    max_bytes: Option<u64>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct WriteFileArgs {
    connection: String,
    path: String,
    content: String,
    create_dirs: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct ListDirArgs {
    connection: String,
    path: String,
    recursive: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct StatArgs {
    connection: String,
    path: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct RemoveArgs {
    connection: String,
    path: String,
    recursive: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct GrepArgs {
    connection: String,
    pattern: String,
    path: Option<String>,
    glob: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct GlobArgs {
    connection: String,
    pattern: String,
    path: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct UploadArgs {
    connection: String,
    local_path: String,
    remote_path: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct DownloadArgs {
    connection: String,
    remote_path: String,
    local_path: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct ApplyPatchArgs {
    connection: String,
    path: String,
    patch: String,
    strip: Option<u64>,
}

#[derive(Clone)]
pub struct McpServerHandler {
    config_path: PathBuf,
    allowed_tools: Arc<BTreeSet<String>>,
    profile: McpProfile,
    #[allow(dead_code)]
    tool_router: ToolRouter<McpServerHandler>,
}

#[tool_router]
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
            tool_router: Self::tool_router(),
        }
    }

    fn ensure_allowed(&self, name: &str) -> Option<CallToolResult> {
        if !profile::is_allowed(&self.allowed_tools, name) {
            return Some(tool_failure(
                "tool_disabled",
                format!("tool '{name}' is disabled by the active profile or configuration"),
            ));
        }
        None
    }

    async fn run_remote_tool(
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
        tool_success(serde_json::to_value(&outcome).unwrap_or(serde_json::Value::Null))
    }

    #[tool(description = "Run a shell command on the remote host and return structured output.")]
    async fn exec(&self, Parameters(args): Parameters<ExecArgs>) -> Result<CallToolResult, McpError> {
        if let Some(err) = self.ensure_allowed("exec") {
            return Ok(err);
        }
        let timeout_ms = args.timeout_ms.unwrap_or(30_000);
        let value = serde_json::json!({
            "command": args.command,
            "directory": args.directory,
            "pty": args.pty,
            "timeout_ms": timeout_ms,
        });
        Ok(self.run_remote_tool("exec", &args.connection, value, timeout_ms).await)
    }

    #[tool(description = "Read a remote file and return its contents.")]
    async fn read_file(
        &self,
        Parameters(args): Parameters<ReadFileArgs>,
    ) -> Result<CallToolResult, McpError> {
        if let Some(err) = self.ensure_allowed("read_file") {
            return Ok(err);
        }
        let value = serde_json::json!({ "path": args.path, "max_bytes": args.max_bytes });
        Ok(self.run_remote_tool("read_file", &args.connection, value, 30_000).await)
    }

    #[tool(description = "Write text content to a remote file.")]
    async fn write_file(
        &self,
        Parameters(args): Parameters<WriteFileArgs>,
    ) -> Result<CallToolResult, McpError> {
        if let Some(err) = self.ensure_allowed("write_file") {
            return Ok(err);
        }
        let value = serde_json::json!({
            "path": args.path,
            "content": args.content,
            "create_dirs": args.create_dirs,
        });
        Ok(self.run_remote_tool("write_file", &args.connection, value, 30_000).await)
    }

    #[tool(description = "List entries of a remote directory.")]
    async fn list_dir(
        &self,
        Parameters(args): Parameters<ListDirArgs>,
    ) -> Result<CallToolResult, McpError> {
        if let Some(err) = self.ensure_allowed("list_dir") {
            return Ok(err);
        }
        let value = serde_json::json!({ "path": args.path, "recursive": args.recursive });
        Ok(self.run_remote_tool("list_dir", &args.connection, value, 30_000).await)
    }

    #[tool(description = "Return metadata for a remote path.")]
    async fn stat(&self, Parameters(args): Parameters<StatArgs>) -> Result<CallToolResult, McpError> {
        if let Some(err) = self.ensure_allowed("stat") {
            return Ok(err);
        }
        let value = serde_json::json!({ "path": args.path });
        Ok(self.run_remote_tool("stat", &args.connection, value, 30_000).await)
    }

    #[tool(description = "Remove a remote file or directory.")]
    async fn remove(
        &self,
        Parameters(args): Parameters<RemoveArgs>,
    ) -> Result<CallToolResult, McpError> {
        if let Some(err) = self.ensure_allowed("remove") {
            return Ok(err);
        }
        let value = serde_json::json!({ "path": args.path, "recursive": args.recursive });
        Ok(self.run_remote_tool("remove", &args.connection, value, 30_000).await)
    }

    #[tool(description = "Search remote files for a pattern with grep -rn.")]
    async fn grep(&self, Parameters(args): Parameters<GrepArgs>) -> Result<CallToolResult, McpError> {
        if let Some(err) = self.ensure_allowed("grep") {
            return Ok(err);
        }
        let value = serde_json::json!({
            "pattern": args.pattern,
            "path": args.path,
            "glob": args.glob,
        });
        Ok(self.run_remote_tool("grep", &args.connection, value, 30_000).await)
    }

    #[tool(description = "Find remote files by name pattern with find -name.")]
    async fn glob(&self, Parameters(args): Parameters<GlobArgs>) -> Result<CallToolResult, McpError> {
        if let Some(err) = self.ensure_allowed("glob") {
            return Ok(err);
        }
        let value = serde_json::json!({ "pattern": args.pattern, "path": args.path });
        Ok(self.run_remote_tool("glob", &args.connection, value, 30_000).await)
    }

    #[tool(description = "Upload a local file or directory to the remote host.")]
    async fn upload(
        &self,
        Parameters(args): Parameters<UploadArgs>,
    ) -> Result<CallToolResult, McpError> {
        if let Some(err) = self.ensure_allowed("upload") {
            return Ok(err);
        }
        let value = serde_json::json!({
            "local_path": args.local_path,
            "remote_path": args.remote_path,
        });
        Ok(self.run_remote_tool("upload", &args.connection, value, 120_000).await)
    }

    #[tool(description = "Download a remote file or directory to the local machine.")]
    async fn download(
        &self,
        Parameters(args): Parameters<DownloadArgs>,
    ) -> Result<CallToolResult, McpError> {
        if let Some(err) = self.ensure_allowed("download") {
            return Ok(err);
        }
        let value = serde_json::json!({
            "remote_path": args.remote_path,
            "local_path": args.local_path,
        });
        Ok(self.run_remote_tool("download", &args.connection, value, 120_000).await)
    }

    #[tool(description = "Apply a unified diff to the remote host with patch -p.")]
    async fn apply_patch(
        &self,
        Parameters(args): Parameters<ApplyPatchArgs>,
    ) -> Result<CallToolResult, McpError> {
        if let Some(err) = self.ensure_allowed("apply_patch") {
            return Ok(err);
        }
        let value = serde_json::json!({
            "path": args.path,
            "patch": args.patch,
            "strip": args.strip,
        });
        Ok(self.run_remote_tool("apply_patch", &args.connection, value, 60_000).await)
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
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, McpError> {
        let tool = request.name.to_string();
        if !profile::is_allowed(&self.allowed_tools, &tool) {
            return Ok(CallToolResponse::Complete(tool_failure(
                "tool_disabled",
                format!("tool '{tool}' is disabled by the active profile or configuration"),
            )));
        }
        let tcc = ToolCallContext::new(self, request, context);
        self.tool_router.call(tcc).await
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, McpError> {
        let tools: Vec<rmcp::model::Tool> = self
            .tool_router
            .list_all()
            .into_iter()
            .filter(|tool| profile::is_allowed(&self.allowed_tools, tool.name.as_ref()))
            .collect();
        Ok(ListToolsResult::with_all_items(tools))
    }

    fn get_tool(&self, name: &str) -> Option<rmcp::model::Tool> {
        if !profile::is_allowed(&self.allowed_tools, name) {
            return None;
        }
        self.tool_router.get(name).cloned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capability_table_key_set_matches_router() {
        let router_names: BTreeSet<String> = McpServerHandler::tool_router()
            .list_all()
            .iter()
            .map(|tool| tool.name.to_string())
            .collect();
        let table_names: BTreeSet<String> = profile::TOOL_CAPABILITIES
            .iter()
            .map(|(name, _)| (*name).to_string())
            .collect();
        assert_eq!(router_names, table_names);
    }

    #[test]
    fn read_only_profile_hides_write_tools() {
        let handler = McpServerHandler::new(
            PathBuf::from("/tmp/config.json"),
            McpProfile::ReadOnly,
            None,
        );
        assert!(handler.tool_router.has_route("read_file"));
        assert!(profile::is_allowed(&handler.allowed_tools, "read_file"));
        assert!(!profile::is_allowed(&handler.allowed_tools, "exec"));
    }
}
