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
#[derive(Debug, Clone, Serialize)]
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
    /// Ask through a method an extension defines.
    #[serde(untagged)]
    Extension(ExtensionRequest),
}

const ELICITATION: &str = "elicitation/create";
const SAMPLING: &str = "sampling/createMessage";
const ROOTS: &str = "roots/list";

/// The `method` and `params` of a request object, each given at most once.
struct Envelope;

/// Parameters as read: typed when the method came first and has a type.
enum Params {
    Sampling(Box<CreateMessageParams>),
    Value(Value),
}

impl<'de> serde::de::Visitor<'de> for Envelope {
    type Value = (String, Option<Params>);

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("a request object naming its method")
    }

    fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        use serde::de::Error as _;

        let (mut method, mut params) = (None, None);
        while let Some(field) = map.next_key::<String>()? {
            match field.as_str() {
                "method" if method.is_some() => return Err(A::Error::duplicate_field("method")),
                "params" if params.is_some() => return Err(A::Error::duplicate_field("params")),
                "method" => method = Some(map.next_value::<String>()?),
                "params" if method.as_deref() == Some(SAMPLING) => {
                    params = Some(Params::Sampling(map.next_value()?));
                }
                "params" => params = Some(Params::Value(map.next_value()?)),
                _ => drop(map.next_value::<serde::de::IgnoredAny>()?),
            }
        }
        Ok((
            method.ok_or_else(|| A::Error::missing_field("method"))?,
            params,
        ))
    }
}

impl<'de> Deserialize<'de> for InputRequest {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        use serde::de::Error as _;

        let (method, params) = deserializer.deserialize_map(Envelope)?;
        let invalid = || D::Error::custom(format!("invalid parameters for {method}"));
        let params = match params {
            Some(Params::Sampling(params)) => return Ok(Self::Sampling(params)),
            Some(Params::Value(params)) => Some(params),
            None => None,
        };
        match (method.as_str(), params) {
            (ELICITATION, Some(params @ Value::Object(_))) => Ok(Self::Elicitation(params)),
            (SAMPLING, Some(params @ Value::Object(_))) => serde_json::from_value(params)
                .map(Self::Sampling)
                .map_err(D::Error::custom),
            (ROOTS, None | Some(Value::Null | Value::Object(_))) => Ok(Self::Roots),
            (ELICITATION | SAMPLING | ROOTS, _) => Err(invalid()),
            (_, params) => ExtensionRequest::new(method.clone(), params)
                .map(Self::Extension)
                .map_err(|_| invalid()),
        }
    }
}

/// A request of an extension: its method and the parameters it defines.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ExtensionRequest {
    method: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    params: Option<Value>,
}

/// Why a method and parameters are no extension request.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ExtensionRequestError {
    /// The method is one the protocol defines.
    #[error("{0} is a protocol method, not an extension's")]
    ProtocolMethod(String),
    /// The parameters are given and are no object.
    #[error("the parameters of {0} must be an object when given")]
    Parameters(String),
}

impl ExtensionRequest {
    /// The request `method` with `params`, an object when given.
    ///
    /// # Errors
    ///
    /// When `method` is one the protocol defines, or `params` is no object.
    pub fn new(
        method: impl Into<String>,
        params: Option<Value>,
    ) -> Result<Self, ExtensionRequestError> {
        let method = method.into();
        if [ELICITATION, SAMPLING, ROOTS].contains(&method.as_str()) {
            return Err(ExtensionRequestError::ProtocolMethod(method));
        }
        if params.as_ref().is_some_and(|params| !params.is_object()) {
            return Err(ExtensionRequestError::Parameters(method));
        }
        Ok(Self { method, params })
    }

    /// The extension's method.
    pub fn method(&self) -> &str {
        &self.method
    }

    /// The parameters, as the extension shapes them.
    pub const fn params(&self) -> Option<&Value> {
        self.params.as_ref()
    }

    /// The method and parameters, taken apart.
    pub fn into_parts(self) -> (String, Option<Value>) {
        (self.method, self.params)
    }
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
