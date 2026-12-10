//! Upstream provider probing primitives.
//!
//! Wave 2a populates `engine`, `formats`, `vendors`, and `oauth_antigravity` submodules on top of
//! `ProbeConfig` and `ProbeClient`.

pub mod engine;
pub mod formats;
pub mod oauth_antigravity;
pub mod vendors;

use crate::error::McpError;
use std::collections::BTreeMap;
use std::time::Duration;

pub const DEFAULT_PROBE_TIMEOUT: Duration = Duration::from_secs(20);

#[derive(Debug, Clone)]
pub struct ProbeConfig {
    pub timeout: Duration,
    pub proxy_url: Option<String>,
    pub default_headers: BTreeMap<String, String>,
    pub user_agent: String,
}

impl Default for ProbeConfig {
    fn default() -> Self {
        Self {
            timeout: DEFAULT_PROBE_TIMEOUT,
            proxy_url: None,
            default_headers: BTreeMap::new(),
            user_agent: format!("aether-mcp/{}", env!("CARGO_PKG_VERSION")),
        }
    }
}

#[derive(Debug, Clone)]
pub struct ProbeClient {
    config: ProbeConfig,
    http: reqwest::Client,
}

impl ProbeClient {
    pub fn new(config: ProbeConfig) -> Result<Self, McpError> {
        let mut builder = reqwest::Client::builder()
            .timeout(config.timeout)
            .user_agent(&config.user_agent);
        if let Some(proxy_url) = config
            .proxy_url
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
        {
            let proxy = reqwest::Proxy::all(proxy_url)
                .map_err(|err| McpError::InvalidParams(format!("invalid proxy URL: {err}")))?;
            builder = builder.proxy(proxy);
        }
        let http = builder
            .build()
            .map_err(|err| McpError::Transport(format!("failed to build probe client: {err}")))?;
        Ok(Self { config, http })
    }

    /// Builds a probe client bypassing system/environment HTTP proxies (useful for loopback targets).
    pub fn new_no_proxy(config: ProbeConfig) -> Result<Self, McpError> {
        let http = reqwest::Client::builder()
            .no_proxy()
            .timeout(config.timeout)
            .user_agent(&config.user_agent)
            .build()
            .map_err(|err| McpError::Transport(format!("failed to build probe client: {err}")))?;
        Ok(Self { config, http })
    }

    pub fn config(&self) -> &ProbeConfig {
        &self.config
    }

    pub fn http(&self) -> &reqwest::Client {
        &self.http
    }
}
