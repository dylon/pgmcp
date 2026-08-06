//! Stdio MCP facade backed by the resident daemon's Streamable HTTP MCP server.

use std::sync::{Arc, OnceLock};

use rmcp::model::*;
use rmcp::service::{NotificationContext, Peer, RequestContext, RunningService};
use rmcp::transport::StreamableHttpClientTransport;
use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
use rmcp::{ErrorData as McpError, RoleClient, RoleServer, ServerHandler, ServiceExt};

use crate::cli::daemon_client::DaemonClient;
use crate::cli::tool::Reqwest12StreamableClient;

type Upstream = RunningService<RoleClient, InitializeRequestParams>;

/// One stdio connection maps to one daemon HTTP-MCP session. The downstream
/// client's initialize payload is reused upstream so client identity and
/// capabilities are not lost at the proxy boundary.
pub struct DaemonMcpProxy {
    mcp_url: String,
    upstream: tokio::sync::OnceCell<Arc<Upstream>>,
    server_info: OnceLock<ServerInfo>,
}

impl DaemonMcpProxy {
    pub fn new(daemon: &DaemonClient) -> Self {
        Self {
            mcp_url: daemon.mcp_url(),
            upstream: tokio::sync::OnceCell::new(),
            server_info: OnceLock::new(),
        }
    }

    fn peer(&self) -> Result<&Peer<RoleClient>, McpError> {
        self.upstream
            .get()
            .map(|service| service.peer())
            .ok_or_else(|| McpError::internal_error("stdio proxy is not initialized", None))
    }

    fn upstream_error(error: impl std::fmt::Display) -> McpError {
        McpError::internal_error(format!("daemon MCP request failed: {error}"), None)
    }
}

impl ServerHandler for DaemonMcpProxy {
    async fn initialize(
        &self,
        request: InitializeRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<InitializeResult, McpError> {
        if context.peer.peer_info().is_none() {
            context.peer.set_peer_info(request.clone());
        }
        let service = self
            .upstream
            .get_or_try_init(|| async {
                let transport = StreamableHttpClientTransport::with_client(
                    Reqwest12StreamableClient::default(),
                    StreamableHttpClientTransportConfig::with_uri(self.mcp_url.clone()),
                );
                rmcp::serve_client(request, transport)
                    .await
                    .map(Arc::new)
                    .map_err(Self::upstream_error)
            })
            .await?;
        let info = service
            .peer()
            .peer_info()
            .map(|info| (*info).clone())
            .unwrap_or_default();
        let _ = self.server_info.set(info.clone());
        Ok(info)
    }

    async fn complete(
        &self,
        request: CompleteRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<CompleteResult, McpError> {
        self.peer()?
            .complete(request)
            .await
            .map_err(Self::upstream_error)
    }

    #[allow(deprecated)]
    async fn set_level(
        &self,
        request: SetLevelRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<(), McpError> {
        self.peer()?
            .set_level(request)
            .await
            .map_err(Self::upstream_error)
    }

    async fn get_prompt(
        &self,
        request: GetPromptRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<GetPromptResult, McpError> {
        self.peer()?
            .get_prompt(request)
            .await
            .map_err(Self::upstream_error)
    }

    async fn list_prompts(
        &self,
        request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListPromptsResult, McpError> {
        self.peer()?
            .list_prompts(request)
            .await
            .map_err(Self::upstream_error)
    }

    async fn list_resources(
        &self,
        request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListResourcesResult, McpError> {
        self.peer()?
            .list_resources(request)
            .await
            .map_err(Self::upstream_error)
    }

    async fn list_resource_templates(
        &self,
        request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListResourceTemplatesResult, McpError> {
        self.peer()?
            .list_resource_templates(request)
            .await
            .map_err(Self::upstream_error)
    }

    async fn read_resource(
        &self,
        request: ReadResourceRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<ReadResourceResult, McpError> {
        self.peer()?
            .read_resource(request)
            .await
            .map_err(Self::upstream_error)
    }

    async fn subscribe(
        &self,
        request: SubscribeRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<(), McpError> {
        self.peer()?
            .subscribe(request)
            .await
            .map_err(Self::upstream_error)
    }

    async fn unsubscribe(
        &self,
        request: UnsubscribeRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<(), McpError> {
        self.peer()?
            .unsubscribe(request)
            .await
            .map_err(Self::upstream_error)
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        self.peer()?
            .call_tool(request)
            .await
            .map_err(Self::upstream_error)
    }

    async fn list_tools(
        &self,
        request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, McpError> {
        self.peer()?
            .list_tools(request)
            .await
            .map_err(Self::upstream_error)
    }

    async fn on_cancelled(
        &self,
        notification: CancelledNotificationParam,
        _context: NotificationContext<RoleServer>,
    ) {
        if let Ok(peer) = self.peer() {
            let _ = peer.notify_cancelled(notification).await;
        }
    }

    async fn on_progress(
        &self,
        notification: ProgressNotificationParam,
        _context: NotificationContext<RoleServer>,
    ) {
        if let Ok(peer) = self.peer() {
            let _ = peer.notify_progress(notification).await;
        }
    }

    async fn on_initialized(&self, _context: NotificationContext<RoleServer>) {
        if let Ok(peer) = self.peer() {
            let _ = peer.notify_initialized().await;
        }
    }

    async fn on_roots_list_changed(&self, _context: NotificationContext<RoleServer>) {
        if let Ok(peer) = self.peer() {
            let _ = peer.notify_roots_list_changed().await;
        }
    }

    fn get_info(&self) -> ServerInfo {
        self.server_info.get().cloned().unwrap_or_default()
    }
}

pub async fn serve(daemon: &DaemonClient) -> anyhow::Result<()> {
    let service = DaemonMcpProxy::new(daemon)
        .serve(rmcp::transport::stdio())
        .await
        .map_err(|e| anyhow::anyhow!("stdio MCP proxy failed to start: {e:?}"))?;
    service
        .waiting()
        .await
        .map_err(|e| anyhow::anyhow!("stdio MCP proxy ended with error: {e:?}"))?;
    Ok(())
}
