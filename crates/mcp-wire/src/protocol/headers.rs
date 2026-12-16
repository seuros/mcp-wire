//! HTTP headers that mirror a stateless request's body (2026-07-28).

use std::borrow::Cow;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use serde_json::Value;

use super::methods::McpMethod;

/// Header carrying the protocol version.
pub const PROTOCOL_VERSION: &str = "mcp-protocol-version";
/// Header mirroring the JSON-RPC method.
pub const METHOD: &str = "mcp-method";
/// Header mirroring `params.name` or `params.uri`.
pub const NAME: &str = "mcp-name";
/// Prefix of the headers mirroring `x-mcp-header` tool arguments.
pub const PARAM_PREFIX: &str = "mcp-param-";

const SENTINEL_OPEN: &str = "=?base64?";
const SENTINEL_CLOSE: &str = "?=";

fn sentinel_payload(value: &str) -> Option<&str> {
    value
        .strip_prefix(SENTINEL_OPEN)?
        .strip_suffix(SENTINEL_CLOSE)
}

/// Whether `value` can travel as a plain header value.
fn is_plain(value: &str) -> bool {
    value
        .bytes()
        .all(|byte| matches!(byte, b' '..=b'~' | b'\t'))
        && value.trim_matches([' ', '\t']).len() == value.len()
        && sentinel_payload(value).is_none()
}

/// `value` as a header value: itself, or in the Base64 sentinel form.
pub fn encode_value(value: &str) -> Cow<'_, str> {
    if is_plain(value) {
        Cow::Borrowed(value)
    } else {
        Cow::Owned(format!(
            "{SENTINEL_OPEN}{}{SENTINEL_CLOSE}",
            STANDARD.encode(value)
        ))
    }
}

/// The value a header carries, decoding the Base64 sentinel form; `None` if malformed.
pub fn decode_value(header: &str) -> Option<Cow<'_, str>> {
    let Some(payload) = sentinel_payload(header) else {
        return Some(Cow::Borrowed(header));
    };
    String::from_utf8(STANDARD.decode(payload).ok()?)
        .ok()
        .map(Cow::Owned)
}

/// The body value `Mcp-Name` must mirror: the tool or prompt name, the
/// resource URI, or the id of a task of the tasks extension.
pub fn name_source<'a>(method: &str, params: Option<&'a Value>) -> Option<&'a str> {
    let field = match McpMethod::parse(method)? {
        McpMethod::ToolsCall | McpMethod::PromptsGet => "name",
        McpMethod::ResourcesRead => "uri",
        McpMethod::TasksGet | McpMethod::TasksUpdate | McpMethod::TasksCancel => "taskId",
        _ => return None,
    };
    params?.get(field)?.as_str()
}

#[cfg(test)]
mod tests;
