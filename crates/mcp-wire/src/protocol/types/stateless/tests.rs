use serde_json::json;

use super::*;

#[test]
fn result_types_keep_their_wire_names_and_unknown_ones() {
    assert_eq!(json!(ResultType::Complete), "complete");
    assert_eq!(json!(ResultType::InputRequired), "input_required");
    let other: ResultType = serde_json::from_value(json!("task")).unwrap();
    assert_eq!(other, ResultType::Other("task".into()));
}

#[test]
fn the_default_cache_policy_is_stale_and_private() {
    assert_eq!(
        json!(CachePolicy::default()),
        json!({ "ttlMs": 0, "cacheScope": "private" })
    );
}

#[test]
fn input_required_carries_keyed_requests_and_state() {
    let ask = CreateElicitationRequest {
        message: "Name?".into(),
        requested_schema: json!({ "type": "object", "properties": {} }),
    };
    let requests = BTreeMap::from([
        ("name".to_owned(), InputRequest::from(ask)),
        ("roots".to_owned(), InputRequest::Roots),
    ]);
    let result = InputRequiredResult::new(requests, Some("state".into()));
    assert_eq!(
        json!(result),
        json!({
            "resultType": "input_required",
            "inputRequests": {
                "name": {
                    "method": "elicitation/create",
                    "params": {
                        "mode": "form",
                        "message": "Name?",
                        "requestedSchema": { "type": "object", "properties": {} },
                    },
                },
                "roots": { "method": "roots/list" },
            },
            "requestState": "state",
        })
    );
}

#[test]
fn a_subscription_filter_lists_only_what_is_asked() {
    let params: SubscriptionParams = serde_json::from_value(json!({
        "notifications": { "toolsListChanged": true, "resourceSubscriptions": ["file:///a"] }
    }))
    .unwrap();
    assert!(params.notifications.tools_list_changed);
    assert!(!params.notifications.prompts_list_changed);
    assert_eq!(
        json!(params),
        json!({ "notifications": {
            "toolsListChanged": true,
            "resourceSubscriptions": ["file:///a"],
        }})
    );
}
