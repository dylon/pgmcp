//! Shared thin-client connection to the resident pgmcp daemon.
//!
//! No function in this module opens PostgreSQL.  CLI and stdio-MCP surfaces
//! use it as the only route to state owned by the daemon.

use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::Context;
use reqwest::{Method, StatusCode};
use serde::Serialize;
use serde::de::DeserializeOwned;

use rmcp::model::CallToolResult;

use crate::config::Config;

const START_TIMEOUT: Duration = Duration::from_secs(30);
const PROBE_TIMEOUT: Duration = Duration::from_millis(500);

#[derive(Clone)]
pub struct DaemonClient {
    http: reqwest::Client,
    base_url: String,
    webui_token: Option<String>,
}

impl DaemonClient {
    /// Connect to the configured daemon, starting the default systemd user
    /// service when necessary.  Custom configurations are never silently
    /// mapped onto the default service.
    pub async fn connect(config_override: Option<&Path>, config: &Config) -> anyhow::Result<Self> {
        let client = Self::new(config)?;
        if client.ready().await {
            return Ok(client);
        }

        if !uses_default_config(config_override) {
            anyhow::bail!(
                "pgmcp daemon is unavailable at {}; start it with `pgmcp --config {} daemon`",
                client.base_url,
                Config::resolve_path(config_override).display(),
            );
        }

        let status = tokio::process::Command::new("systemctl")
            .args(["--user", "start", "--no-block", "pgmcp.service"])
            .status()
            .await
            .context("failed to start pgmcp.service with systemctl --user")?;
        if !status.success() {
            anyhow::bail!(
                "systemctl could not start pgmcp.service (exit {status}); run `systemctl --user status pgmcp.service`"
            );
        }

        let deadline = Instant::now() + START_TIMEOUT;
        while Instant::now() < deadline {
            if client.ready().await {
                return Ok(client);
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        anyhow::bail!(
            "pgmcp.service was started but did not become ready at {} within {} seconds; inspect `systemctl --user status pgmcp.service`",
            client.base_url,
            START_TIMEOUT.as_secs(),
        )
    }

    pub fn new(config: &Config) -> anyhow::Result<Self> {
        let host = client_host(config.mcp.host.trim());
        let base_url = if host.contains(':') && !host.starts_with('[') {
            format!("http://[{host}]:{}", config.mcp.port)
        } else {
            format!("http://{host}:{}", config.mcp.port)
        };
        let http = reqwest::Client::builder()
            .connect_timeout(PROBE_TIMEOUT)
            .build()?;
        Ok(Self {
            http,
            base_url,
            webui_token: config.webui.token.clone().filter(|s| !s.is_empty()),
        })
    }

    pub fn mcp_url(&self) -> String {
        format!("{}/mcp", self.base_url)
    }

    pub async fn ready(&self) -> bool {
        matches!(
            tokio::time::timeout(
                PROBE_TIMEOUT,
                self.http.get(format!("{}/health", self.base_url)).send(),
            )
            .await,
            Ok(Ok(response)) if response.status() == StatusCode::OK
        )
    }

    pub async fn get_json<T: DeserializeOwned>(&self, path: &str) -> anyhow::Result<T> {
        self.request_json::<(), T>(Method::GET, path, None).await
    }

    pub async fn get_json_with_query<Q: Serialize + ?Sized, T: DeserializeOwned>(
        &self,
        path: &str,
        query: &Q,
    ) -> anyhow::Result<T> {
        let response = self
            .authorize(self.http.get(self.url(path)).query(query))
            .send()
            .await?;
        let status = response.status();
        let bytes = response.bytes().await?;
        if !status.is_success() {
            anyhow::bail!(
                "daemon returned HTTP {status}: {}",
                String::from_utf8_lossy(&bytes)
            );
        }
        serde_json::from_slice(&bytes).context("daemon returned invalid JSON")
    }

    pub async fn post_json<B: Serialize + ?Sized, T: DeserializeOwned>(
        &self,
        path: &str,
        body: &B,
    ) -> anyhow::Result<T> {
        self.request_json(Method::POST, path, Some(body)).await
    }

    /// POST to a route introduced by a newer daemon version. A resident daemon
    /// can briefly lag the just-built CLI during an upgrade; callers with a
    /// documented loud-skip policy can distinguish that case from real HTTP or
    /// decoding failures without opening a second database connection.
    pub async fn post_json_if_supported<B: Serialize + ?Sized, T: DeserializeOwned>(
        &self,
        path: &str,
        body: &B,
    ) -> anyhow::Result<Option<T>> {
        let response = self
            .authorize(self.http.post(self.url(path)).json(body))
            .send()
            .await?;
        let status = response.status();
        let bytes = response.bytes().await?;
        if status == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if !status.is_success() {
            anyhow::bail!(
                "daemon returned HTTP {status}: {}",
                String::from_utf8_lossy(&bytes)
            );
        }
        serde_json::from_slice(&bytes)
            .context("daemon returned invalid JSON")
            .map(Some)
    }

    /// Invoke an MCP tool through the resident daemon's Streamable HTTP
    /// endpoint. This is the only stateful execution path used by CLI wrappers.
    pub async fn call_tool(
        &self,
        tool_name: &str,
        args: serde_json::Value,
    ) -> anyhow::Result<CallToolResult> {
        crate::cli::tool::call_daemon_tool_url(&self.mcp_url(), tool_name, args).await
    }

    async fn request_json<B: Serialize + ?Sized, T: DeserializeOwned>(
        &self,
        method: Method,
        path: &str,
        body: Option<&B>,
    ) -> anyhow::Result<T> {
        let mut request = self.http.request(method, self.url(path));
        if let Some(body) = body {
            request = request.json(body);
        }
        let response = self.authorize(request).send().await?;
        let status = response.status();
        let bytes = response.bytes().await?;
        if !status.is_success() {
            anyhow::bail!(
                "daemon returned HTTP {status}: {}",
                String::from_utf8_lossy(&bytes)
            );
        }
        serde_json::from_slice(&bytes).context("daemon returned invalid JSON")
    }

    fn authorize(&self, request: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        match self.webui_token.as_deref() {
            Some(token) => request.bearer_auth(token),
            None => request,
        }
    }

    fn url(&self, path: &str) -> String {
        format!("{}{}", self.base_url, path)
    }
}

fn client_host(host: &str) -> &str {
    match host {
        "0.0.0.0" | "*" => "127.0.0.1",
        "::" | "[::]" => "::1",
        other => other,
    }
}

fn uses_default_config(config_override: Option<&Path>) -> bool {
    let resolved = Config::resolve_path(config_override);
    if resolved == Config::default_config_path() {
        return true;
    }
    match (
        resolved.canonicalize(),
        Config::default_config_path().canonicalize(),
    ) {
        (Ok(left), Ok(right)) => left == right,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wildcard_bind_addresses_resolve_to_loopback() {
        assert_eq!(client_host("0.0.0.0"), "127.0.0.1");
        assert_eq!(client_host("::"), "::1");
        assert_eq!(client_host("localhost"), "localhost");
    }

    #[test]
    fn omitted_config_uses_default_service() {
        assert!(uses_default_config(None));
    }
}
