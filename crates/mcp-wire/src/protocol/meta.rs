//! Per-request `_meta` of the stateless protocol (2026-07-28).

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::capabilities::ClientCapabilities;
use super::methods::McpMethod;
use super::types::{Implementation, ProgressToken};
use crate::logging::LogLevel;

/// `_meta` key of the protocol version a request uses.
pub const PROTOCOL_VERSION_KEY: &str = "io.modelcontextprotocol/protocolVersion";
/// `_meta` key of the client's capabilities for a request.
pub const CLIENT_CAPABILITIES_KEY: &str = "io.modelcontextprotocol/clientCapabilities";
/// `_meta` key of the client implementation.
pub const CLIENT_INFO_KEY: &str = "io.modelcontextprotocol/clientInfo";
/// `_meta` key of the log level a request opts into.
pub const LOG_LEVEL_KEY: &str = "io.modelcontextprotocol/logLevel";
/// `_meta` key of the server implementation on a result.
pub const SERVER_INFO_KEY: &str = "io.modelcontextprotocol/serverInfo";
/// `_meta` key of the subscription a notification or result belongs to.
pub const SUBSCRIPTION_ID_KEY: &str = "io.modelcontextprotocol/subscriptionId";

/// The `_meta` every stateless request carries.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RequestMeta {
    /// Protocol version of this request.
    #[serde(rename = "io.modelcontextprotocol/protocolVersion")]
    pub protocol_version: String,
    /// Client capabilities for this request.
    #[serde(rename = "io.modelcontextprotocol/clientCapabilities")]
    pub client_capabilities: ClientCapabilities,
    /// Client implementation, self-reported.
    #[serde(
        rename = "io.modelcontextprotocol/clientInfo",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub client_info: Option<Implementation>,
    /// Log level the client opts into; none means no log notifications.
    #[serde(
        rename = "io.modelcontextprotocol/logLevel",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub log_level: Option<LogLevel>,
    /// Token for progress notifications.
    #[serde(
        rename = "progressToken",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub progress_token: Option<ProgressToken>,
}

impl RequestMeta {
    /// Decode the `_meta` of a request's `params`.
    ///
    /// # Errors
    /// When the version or the capabilities are missing, or a field is malformed.
    pub fn from_params(params: Option<&Value>) -> Result<Self, serde_json::Error> {
        Self::deserialize(meta_of(params).unwrap_or(&Value::Null))
    }
}

fn meta_of(params: Option<&Value>) -> Option<&Value> {
    params?.get("_meta")
}

/// Whether a request is a stateless one: `server/discover`, or any method
/// whose `_meta` names a protocol version.
pub fn is_stateless_request(method: &str, params: Option<&Value>) -> bool {
    McpMethod::parse(method) == Some(McpMethod::ServerDiscover)
        || meta_of(params).is_some_and(|meta| meta.get(PROTOCOL_VERSION_KEY).is_some())
}

#[cfg(test)]
mod tests;
