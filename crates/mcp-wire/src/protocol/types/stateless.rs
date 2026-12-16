//! Result shapes of the stateless protocol (2026-07-28).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{CreateElicitationRequest, CreateMessageParams};
use crate::protocol::capabilities::ServerCapabilities;

/// Result field telling a client how to read a result.
pub const RESULT_TYPE_KEY: &str = "resultType";

/// `Result.resultType`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResultType {
    /// The final result.
    Complete,
    /// The client must answer input requests and retry.
    InputRequired,
    /// A type this crate does not know.
    #[serde(untagged)]
    Other(String),
}

/// `CacheableResult.cacheScope`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CacheScope {
    /// Cacheable across authorization contexts.
    Public,
    /// Cacheable within one authorization context.
    #[default]
    Private,
}

/// The cache hint of a `CacheableResult`; the default is stale at once and private.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CachePolicy {
    /// Milliseconds the client may keep the result.
    pub ttl_ms: u64,
    /// Who may share the cached result.
    pub cache_scope: CacheScope,
}

/// Result of `server/discover`, without the common result fields.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiscoverResult {
    /// Protocol versions the server serves.
    pub supported_versions: Vec<String>,
    /// Server capabilities.
    pub capabilities: ServerCapabilities,
    /// Guidance for the model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instructions: Option<String>,
}

/// A request the client answers before retrying.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "method", content = "params")]
pub enum InputRequest {
    /// Ask the user.
    #[serde(rename = "elicitation/create")]
    Elicitation(Value),
    /// Ask the client's model.
    #[serde(rename = "sampling/createMessage")]
    Sampling(Box<CreateMessageParams>),
    /// Ask for the workspace roots.
    #[serde(rename = "roots/list")]
    Roots,
}

impl From<CreateElicitationRequest> for InputRequest {
    fn from(request: CreateElicitationRequest) -> Self {
        Self::Elicitation(serde_json::json!({
            "mode": "form",
            "message": request.message,
            "requestedSchema": request.requested_schema,
        }))
    }
}

/// Result asking the client for input before it retries the request.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InputRequiredResult {
    /// Always `input_required`.
    pub result_type: ResultType,
    /// Requests to answer, by server-assigned key.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub input_requests: BTreeMap<String, InputRequest>,
    /// Opaque state to send back with the retry.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_state: Option<String>,
}

impl InputRequiredResult {
    /// Ask for `input_requests`, carrying `request_state` to the retry.
    pub const fn new(
        input_requests: BTreeMap<String, InputRequest>,
        request_state: Option<String>,
    ) -> Self {
        Self {
            result_type: ResultType::InputRequired,
            input_requests,
            request_state,
        }
    }
}

/// The notifications a `subscriptions/listen` stream opts into, or was granted.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SubscriptionFilter {
    /// `notifications/tools/list_changed`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub tools_list_changed: bool,
    /// `notifications/prompts/list_changed`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub prompts_list_changed: bool,
    /// `notifications/resources/list_changed`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub resources_list_changed: bool,
    /// `notifications/resources/updated` for these URIs.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub resource_subscriptions: Vec<String>,
}

/// Params of `subscriptions/listen` and of `notifications/subscriptions/acknowledged`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubscriptionParams {
    /// The notifications asked for, or granted.
    pub notifications: SubscriptionFilter,
}

#[cfg(test)]
mod tests;
