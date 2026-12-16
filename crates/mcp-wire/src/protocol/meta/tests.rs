use serde_json::json;

use super::*;

fn meta() -> Value {
    json!({
        "_meta": {
            PROTOCOL_VERSION_KEY: "2026-07-28",
            CLIENT_CAPABILITIES_KEY: { "elicitation": { "form": {} } },
            CLIENT_INFO_KEY: { "name": "probe", "version": "1" },
            LOG_LEVEL_KEY: "warning",
            "progressToken": 7,
            "com.example/other": true,
        }
    })
}

#[test]
fn request_meta_decodes_the_reserved_keys() {
    let meta = RequestMeta::from_params(Some(&meta())).unwrap();
    assert_eq!(meta.protocol_version, "2026-07-28");
    assert!(meta.client_capabilities.supports_form_elicitation());
    assert_eq!(meta.client_info.unwrap().name, "probe");
    assert_eq!(meta.log_level, Some(LogLevel::Warning));
    assert_eq!(meta.progress_token.unwrap().to_value(), json!(7));
}

#[test]
fn client_info_log_level_and_progress_are_optional() {
    let params = json!({ "_meta": {
        PROTOCOL_VERSION_KEY: "2026-07-28",
        CLIENT_CAPABILITIES_KEY: {},
    }});
    let meta = RequestMeta::from_params(Some(&params)).unwrap();
    assert!(meta.client_info.is_none() && meta.log_level.is_none());
    assert!(meta.progress_token.is_none());
}

#[test]
fn version_and_capabilities_are_required() {
    let no_capabilities = json!({ "_meta": { PROTOCOL_VERSION_KEY: "2026-07-28" } });
    assert!(RequestMeta::from_params(Some(&no_capabilities)).is_err());
    assert!(RequestMeta::from_params(Some(&json!({}))).is_err());
    assert!(RequestMeta::from_params(None).is_err());
}

#[test]
fn a_request_is_stateless_by_discover_or_by_its_meta_version() {
    assert!(is_stateless_request("server/discover", None));
    assert!(is_stateless_request("tools/list", Some(&meta())));
    assert!(!is_stateless_request("tools/list", None));
    assert!(!is_stateless_request(
        "tools/call",
        Some(&json!({ "_meta": { "progressToken": 1 } }))
    ));
    assert!(!is_stateless_request("initialize", Some(&json!({}))));
}
