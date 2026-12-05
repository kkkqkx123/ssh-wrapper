use std::path::PathBuf;

use axum::Router;
use rmcp::transport::streamable_http_server::{
    StreamableHttpServerConfig, StreamableHttpService, session::local::LocalSessionManager,
};
use rmcp::{ServiceExt, transport};
use tokio_util::sync::CancellationToken;

use crate::mcp::handler::McpServerHandler;
use crate::mcp::profile::McpProfile;

#[derive(Debug, Clone)]
pub struct McpPolicy {
    pub profile: McpProfile,
    pub enabled_tools: Option<Vec<String>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum McpTransport {
    Stdio,
    StreamableHttp,
}

impl McpTransport {
    pub fn parse(value: &str) -> Self {
        match value {
            "http" | "streamable-http" | "streamable_http" => Self::StreamableHttp,
            _ => Self::Stdio,
        }
    }
}

fn handler_factory(
    config_path: PathBuf,
    policy: McpPolicy,
) -> impl Fn() -> Result<McpServerHandler, std::io::Error> + Send + Sync + 'static {
    move || {
        Ok(McpServerHandler::new(
            config_path.clone(),
            policy.profile,
            policy.enabled_tools.clone(),
        ))
    }
}

pub async fn run_stdio(config_path: PathBuf, policy: McpPolicy) -> anyhow::Result<()> {
    let handler = McpServerHandler::new(
        config_path,
        policy.profile,
        policy.enabled_tools,
    );
    let service = handler.serve(transport::stdio()).await?;
    service.waiting().await?;
    Ok(())
}

pub async fn run_http(
    config_path: PathBuf,
    host: String,
    port: u16,
    policy: McpPolicy,
    cancellation_token: CancellationToken,
) -> anyhow::Result<()> {
    let mut config = StreamableHttpServerConfig::default();
    config.cancellation_token = cancellation_token.clone();

    let service = StreamableHttpService::new(
        handler_factory(config_path, policy),
        LocalSessionManager::default().into(),
        config,
    );

    let app = Router::new().nest_service("/mcp", service);
    let listener = tokio::net::TcpListener::bind((host.as_str(), port)).await?;
    eprintln!("MCP streamable-http listening on http://{host}:{port}/mcp");
    axum::serve(listener, app)
        .with_graceful_shutdown(async move { cancellation_token.cancelled().await })
        .await?;
    Ok(())
}
