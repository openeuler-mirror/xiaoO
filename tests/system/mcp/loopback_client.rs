use super::{McpClient, McpError, McpServerConfig};

impl McpClient {
    pub async fn connect_loopback(config: &McpServerConfig) -> Result<Self, McpError> {
        Self::connect_with(config, || reqwest::Client::builder().no_proxy()).await
    }
}
