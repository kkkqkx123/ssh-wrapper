use std::path::PathBuf;

use axum::{
    Router,
    body::Body,
    http::{HeaderMap, Request, StatusCode},
    middleware::Next,
    response::IntoResponse,
};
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
    if !is_loopback_host(&host) {
        return Err(anyhow::anyhow!("refusing to bind non-loopback host '{host}': mcp-serve http listens on loopback only"));
    }
    let mut config = StreamableHttpServerConfig::default();
    config.cancellation_token = cancellation_token.clone();

    let service = StreamableHttpService::new(
        handler_factory(config_path, policy),
        LocalSessionManager::default().into(),
        config,
    );

    let app = Router::new()
        .nest_service("/mcp", service)
        .layer(axum::middleware::from_fn(require_loopback_host));
    let listener = tokio::net::TcpListener::bind((host.as_str(), port)).await?;
    eprintln!("MCP streamable-http listening on http://{host}:{port}/mcp");
    axum::serve(listener, app)
        .with_graceful_shutdown(async move { cancellation_token.cancelled().await })
        .await?;
    Ok(())
}

fn is_loopback_host(host: &str) -> bool {
    let normalized = host.trim().trim_matches(|item| item == '[' || item == ']').to_lowercase();
    matches!(normalized.as_str(), "127.0.0.1" | "localhost" | "::1")
}

fn loopback_host_value(value: &str) -> bool {
    let hostname = if value.starts_with('[') {
        value.split(']').next().unwrap_or_default().trim_start_matches('[')
    } else {
        value.split(':').next().unwrap_or_default()
    };
    is_loopback_host(hostname)
}

async fn require_loopback_host(
    headers: HeaderMap,
    request: Request<Body>,
    next: Next,
) -> Result<impl IntoResponse, StatusCode> {
    let Some(host) = headers.get("host").and_then(|value| value.to_str().ok()) else {
        return Err(StatusCode::FORBIDDEN);
    };
    if !loopback_host_value(host) {
        return Err(StatusCode::FORBIDDEN);
    }
    Ok(next.run(request).await)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loopback_hosts_pass_and_foreign_hosts_fail() {
        assert!(is_loopback_host("127.0.0.1"));
        assert!(is_loopback_host("localhost"));
        assert!(is_loopback_host("::1"));
        assert!(!is_loopback_host("0.0.0.0"));
        assert!(!is_loopback_host("example.com"));
        assert!(loopback_host_value("127.0.0.1:9100"));
        assert!(loopback_host_value("localhost:9100"));
        assert!(loopback_host_value("[::1]:9100"));
        assert!(!loopback_host_value("example.com:9100"));
        assert!(!loopback_host_value("0.0.0.0:9100"));
    }
}
