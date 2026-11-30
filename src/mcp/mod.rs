//! MCP server mode: the command layer exposed as MCP tools.
//!
//! The handler is written by hand (not with `rmcp`'s macros) because which
//! tools exist depends on the startup flags.

mod audit;
mod call;
pub mod http;
mod tools;

use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, Implementation,
    ListToolsResult, PaginatedRequestParams, ServerCapabilities, ServerConfig,
};
use rmcp::service::RequestContext;
use rmcp::{ErrorData, RoleServer, ServerHandler, ServiceExt};

use crate::config::ClusterRegistry;

pub const CALL_TIMEOUT: Duration = Duration::from_secs(90);

#[derive(Clone, Debug)]
pub struct McpOptions {
    pub allow_write: bool,
    pub allow_exec: bool,
    pub call_timeout: Duration,
}

#[derive(Clone)]
pub struct McpServer {
    registry: Arc<ClusterRegistry>,
    opts: McpOptions,
}

impl McpServer {
    pub fn new(registry: ClusterRegistry, opts: McpOptions) -> Self {
        Self {
            registry: Arc::new(registry),
            opts,
        }
    }
}

impl ServerHandler for McpServer {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build()).with_server_info(
            Implementation::new("devopscenter", env!("CARGO_PKG_VERSION")),
        )
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        Ok(ListToolsResult::with_all_items(tools::catalog(&self.opts)))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let args = request.arguments.unwrap_or_default();
        let result = match call::call(self, &request.name, args).await {
            Ok(text) => CallToolResult::success(vec![ContentBlock::text(text)]),
            Err(err) => CallToolResult::error(vec![ContentBlock::text(format!("{err:#}"))]),
        };
        Ok(result.into())
    }
}

pub async fn serve_stdio(server: McpServer) -> Result<()> {
    server
        .serve(rmcp::transport::stdio())
        .await?
        .waiting()
        .await?;
    Ok(())
}
