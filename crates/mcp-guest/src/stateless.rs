use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

use mcp_wire::protocol::capabilities::ClientCapabilities as Declared;
use mcp_wire::protocol::headers;
use mcp_wire::protocol::meta::CLIENT_CAPABILITIES_KEY;
use mcp_wire::protocol::meta::CLIENT_INFO_KEY;
use mcp_wire::protocol::meta::LOG_LEVEL_KEY;
use mcp_wire::protocol::meta::PROTOCOL_VERSION_KEY;
use mcp_wire::protocol::types::InputRequest;
use mcp_wire::protocol::types::InputRequiredResult;
use mcp_wire::protocol::types::RESULT_TYPE_KEY;
use mcp_wire::protocol::types::SubscriptionFilter;
use mcp_wire::protocol::types::TASKS_EXTENSION_ID;
use serde_json::Map;
use serde_json::Value;
use tokio::sync::Notify;
use tokio::sync::watch;

use crate::lock::lock;
use crate::protocol::RequestId;
use crate::runtime::ClientRequest;
use crate::runtime::admitted;

use crate::error::GuestError;
use crate::handler::ClientHandler;
use crate::protocol::ClientCapabilities;
use crate::protocol::Implementation;
use crate::protocol::LogLevel;
use crate::protocol::ProtocolVersion;

pub(crate) mod listen;

pub(crate) const MAX_INPUT_ANSWERS: usize = 64;

pub(crate) const INPUT_METHODS: [&str; 3] = ["tools/call", "prompts/get", "resources/read"];

const ANNOTATION: &str = "x-mcp-header";

pub(crate) type Annotated = Vec<(String, Vec<String>)>;

#[derive(Default)]
pub(crate) struct HttpLink {
    mirrored: Mutex<HashMap<String, Vec<(String, String)>>>,
    request_meta: OnceLock<RequestMetaHook>,
    sessions: AtomicU64,
    stateless: OnceLock<bool>,
}

impl HttpLink {
    pub fn decide(&self, stateless: bool) {
        let _ = self.stateless.set(stateless);
    }

    #[cfg(feature = "http")]
    pub fn stateless(&self) -> Option<bool> {
        self.stateless.get().copied()
    }

    pub fn session(&self) -> u64 {
        self.sessions.load(Ordering::Acquire)
    }

    #[cfg(feature = "http")]
    pub fn session_lost(&self) {
        self.sessions.fetch_add(1, Ordering::AcqRel);
    }

    pub fn mirror(&self, request: &RequestId, headers: Vec<(String, String)>) {
        lock(&self.mirrored).insert(request.to_value().to_string(), headers);
    }

    pub fn take_mirrored(&self, request: &str) -> Vec<(String, String)> {
        lock(&self.mirrored).remove(request).unwrap_or_default()
    }

    pub fn set_request_meta(&self, meta: RequestMetaHook) {
        let _ = self.request_meta.set(meta);
    }

    #[cfg(feature = "http")]
    pub fn request_meta(&self) -> Option<&RequestMetaHook> {
        self.request_meta.get()
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Place {
    Root,
    Property,
    Elsewhere,
}

fn walk(node: &Value, place: Place, path: &mut Vec<String>, found: &mut Annotated) -> bool {
    match node {
        Value::Object(object) => {
            if let Some(name) = object.get(ANNOTATION) {
                let unique = |name: &&str| {
                    !found
                        .iter()
                        .any(|(seen, _)| seen.eq_ignore_ascii_case(name))
                };
                let name = name.as_str().filter(|name| is_header_name(name));
                match name.filter(unique) {
                    Some(name) if place == Place::Property && is_carried(node) => {
                        found.push((name.to_owned(), path.clone()));
                    }
                    _ => return false,
                }
            }
            let reached = place != Place::Elsewhere;
            object
                .iter()
                .all(|(field, child)| match (field.as_str(), child) {
                    ("properties", Value::Object(children)) => {
                        children.iter().all(|(key, child)| {
                            if !reached {
                                return walk(child, Place::Elsewhere, path, found);
                            }
                            path.push(key.clone());
                            let valid = walk(child, Place::Property, path, found);
                            path.pop();
                            valid
                        })
                    }
                    (
                        "patternProperties" | "$defs" | "definitions" | "dependentSchemas",
                        Value::Object(children),
                    ) => children
                        .values()
                        .all(|child| walk(child, Place::Elsewhere, path, found)),
                    (
                        "items"
                        | "prefixItems"
                        | "additionalItems"
                        | "additionalProperties"
                        | "unevaluatedItems"
                        | "unevaluatedProperties"
                        | "contains"
                        | "propertyNames"
                        | "allOf"
                        | "anyOf"
                        | "oneOf"
                        | "not"
                        | "if"
                        | "then"
                        | "else"
                        | "contentSchema",
                        child,
                    ) => walk(child, Place::Elsewhere, path, found),
                    _ => true,
                })
        }
        Value::Array(items) => items
            .iter()
            .all(|item| walk(item, Place::Elsewhere, path, found)),
        _ => true,
    }
}

fn is_header_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&byte))
}

fn is_carried(property: &Value) -> bool {
    let carried = |kind: &Value| ["integer", "string", "boolean"].iter().any(|t| kind == t);
    match &property["type"] {
        Value::Array(kinds) => {
            kinds.iter().any(carried) && kinds.iter().all(|kind| carried(kind) || kind == "null")
        }
        kind => carried(kind),
    }
}

pub(crate) fn annotated(schema: &Value) -> Option<Annotated> {
    let mut found = Vec::new();
    walk(schema, Place::Root, &mut Vec::new(), &mut found).then_some(found)
}

pub(crate) fn mirror_arguments(schema: &Value, arguments: &Value) -> Vec<(String, String)> {
    let mut mirrored = Vec::new();
    for (header, path) in annotated(schema).unwrap_or_default() {
        let value = path.iter().try_fold(arguments, |value, key| value.get(key));
        let value = match value {
            Some(Value::String(text)) => headers::encode_value(text).into_owned(),
            Some(Value::Bool(flag)) => flag.to_string(),
            Some(Value::Number(number)) => number.to_string(),
            _ => continue,
        };
        mirrored.push((format!("{}{header}", headers::PARAM_PREFIX), value));
    }
    mirrored
}

fn speaks(declared: &Declared, method: &str) -> bool {
    [&declared.extensions, &declared.experimental]
        .into_iter()
        .flatten()
        .flat_map(|declared| declared.keys())
        .any(|key| {
            method
                .strip_prefix(key.as_str())
                .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
        })
}

pub(crate) type RequestMetaHook = Arc<dyn Fn(&str) -> Option<Map<String, Value>> + Send + Sync>;

#[derive(Clone, Default)]
pub(crate) struct Listening {
    pub epoch: u64,
    pub request: Option<RequestId>,
    pub asked: SubscriptionFilter,
    pub granted: Option<SubscriptionFilter>,
    pub meta: Option<Map<String, Value>>,
    pub closed: bool,
}

pub(crate) type Subscriptions = BTreeMap<String, Interest>;

#[derive(Default)]
pub(crate) struct Interest {
    pub held: bool,
    pub pending: BTreeSet<u64>,
}

pub(crate) struct Stateless {
    meta: Map<String, Value>,
    declared: Declared,
    handler: Arc<dyn ClientHandler>,
    log_level: Mutex<Option<LogLevel>>,
    pub subscriptions: watch::Sender<Subscriptions>,
    pub next_holder: AtomicU64,
    pub listening: watch::Sender<Listening>,
    pub reopen: Arc<Notify>,
}

impl Stateless {
    pub fn new(
        version: ProtocolVersion,
        capabilities: &ClientCapabilities,
        client_info: &Implementation,
        handler: Arc<dyn ClientHandler>,
    ) -> Result<Self, GuestError> {
        let mut capabilities = ClientCapabilities {
            tasks: None,
            ..capabilities.clone()
        };
        if let Some(extensions) = &mut capabilities.extensions {
            extensions.remove(TASKS_EXTENSION_ID);
        }
        let capabilities = serde_json::to_value(capabilities)?;
        let declared = serde_json::from_value(capabilities.clone())?;
        let mut meta = Map::new();
        meta.insert(PROTOCOL_VERSION_KEY.to_owned(), version.as_str().into());
        meta.insert(CLIENT_CAPABILITIES_KEY.to_owned(), capabilities);
        meta.insert(
            CLIENT_INFO_KEY.to_owned(),
            serde_json::to_value(client_info)?,
        );
        Ok(Self {
            meta,
            declared,
            handler,
            log_level: Mutex::new(None),
            subscriptions: watch::Sender::new(BTreeMap::new()),
            next_holder: AtomicU64::new(0),
            listening: watch::Sender::new(Listening::default()),
            reopen: Arc::new(Notify::new()),
        })
    }

    pub fn meta(&self) -> Map<String, Value> {
        let mut meta = self.meta.clone();
        let level = *lock(&self.log_level);
        if let Some(level) = level {
            meta.insert(LOG_LEVEL_KEY.to_owned(), serde_json::json!(level));
        }
        meta
    }

    pub fn set_log_level(&self, level: LogLevel) {
        *lock(&self.log_level) = Some(level);
    }

    pub async fn answer(
        &self,
        method: &str,
        requests: BTreeMap<String, InputRequest>,
    ) -> Result<Map<String, Value>, GuestError> {
        let mut responses = Map::new();
        for (key, request) in requests {
            let unanswered = |reason: String| {
                GuestError::Protocol(format!(
                    "{method} asked for input `{key}` that cannot be answered: {reason}"
                ))
            };
            let extended: String;
            let (asked, params) = match request {
                InputRequest::Elicitation(params) => ("elicitation/create", Some(params)),
                InputRequest::Sampling(params) => {
                    ("sampling/createMessage", Some((*params).into_value()?))
                }
                InputRequest::Roots => ("roots/list", None),
                InputRequest::Extension(extension) => {
                    let (method, params) = extension.into_parts();
                    extended = method;
                    (extended.as_str(), params)
                }
            };
            let request = admitted(&self.declared, asked, params, true)
                .map_err(|error| unanswered(error.to_string()))?;
            match &request {
                ClientRequest::Roots
                | ClientRequest::Sampling(_)
                | ClientRequest::Elicitation(_) => {}
                ClientRequest::Custom(method, _) if speaks(&self.declared, method) => {}
                ClientRequest::Custom(..) => {
                    return Err(unanswered("capability not declared".to_owned()));
                }
                ClientRequest::Ping | ClientRequest::Tasks(..) => {
                    return Err(unanswered("not an input request".to_owned()));
                }
            }
            let answer = request
                .answer(&self.handler)
                .await
                .map_err(|error| unanswered(error.to_string()))?;
            responses.insert(key, answer);
        }
        Ok(responses)
    }
}

pub(crate) fn input_required(
    result: &mut Value,
) -> Result<Option<InputRequiredResult>, GuestError> {
    match result.get(RESULT_TYPE_KEY) {
        None => return Ok(None),
        Some(kind) if kind == "complete" => return Ok(None),
        Some(kind) if kind == "input_required" => {}
        Some(kind) => {
            return Err(GuestError::Protocol(format!(
                "unexpected result type {kind}: this client asks for complete results"
            )));
        }
    }
    serde_json::from_value(result.take())
        .map(Some)
        .map_err(|error| GuestError::Protocol(format!("invalid input_required result: {error}")))
}

pub(crate) fn stamp(
    params: Option<Value>,
    extra: Option<Map<String, Value>>,
    own: Map<String, Value>,
) -> Option<Value> {
    if own.is_empty() && extra.as_ref().is_none_or(Map::is_empty) {
        return params;
    }
    let mut params = match params {
        None => Map::new(),
        Some(Value::Object(params)) => params,
        other => return other,
    };
    let mut meta = extra.unwrap_or_default();
    if let Some(Value::Object(requested)) = params.remove("_meta") {
        meta.extend(requested);
    }
    meta.extend(own);
    params.insert("_meta".to_owned(), Value::Object(meta));
    Some(Value::Object(params))
}

#[cfg(test)]
pub(crate) mod test_host;

#[cfg(test)]
mod tests;
