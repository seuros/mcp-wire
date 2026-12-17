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
fn an_extension_request_is_any_method_the_protocol_does_not_define() {
    let read = |wire| serde_json::from_value::<InputRequest>(wire);
    let wire = json!({ "method": "chaos/goals", "params": { "operation": "checkpoint" } });
    let request = read(wire.clone()).unwrap();
    let InputRequest::Extension(extension) = &request else {
        panic!("{request:?}");
    };
    assert_eq!(extension.method(), "chaos/goals");
    assert_eq!(json!(request), wire);
    assert_eq!(
        json!(read(json!({ "method": "x/y" })).unwrap()),
        json!({ "method": "x/y" })
    );

    for changed_on_the_way_back in [
        json!({ "method": "x/y", "params": null }),
        json!({ "method": "x/y", "params": [1] }),
        json!(["x/y", {}]),
        json!({ "params": {} }),
    ] {
        assert!(
            read(changed_on_the_way_back.clone()).is_err(),
            "{changed_on_the_way_back}"
        );
    }
    for protocol in ["elicitation/create", "sampling/createMessage", "roots/list"] {
        assert!(ExtensionRequest::new(protocol, None).is_err());
    }
    let twice = r#"{"method":"roots/list","method":"x/y"}"#;
    assert!(serde_json::from_str::<InputRequest>(twice).is_err());
    let traced = read(json!({ "method": "x/y", "x-trace": "abc" })).unwrap();
    assert_eq!(json!(traced), json!({ "method": "x/y" }));
}

#[test]
fn a_sampling_request_refuses_a_field_given_twice() {
    let twice = concat!(
        r#"{"method":"sampling/createMessage","#,
        r#""params":{"messages":[],"maxTokens":64,"maxTokens":256}}"#
    );
    assert!(serde_json::from_str::<InputRequest>(twice).is_err());
    let once = r#"{"method":"sampling/createMessage","params":{"messages":[],"maxTokens":64}}"#;
    assert!(matches!(
        serde_json::from_str(once).unwrap(),
        InputRequest::Sampling(_)
    ));
}

#[test]
fn a_protocol_request_takes_the_parameters_its_method_has() {
    let read = |wire| serde_json::from_value::<InputRequest>(wire);
    for roots in [
        json!({ "method": "roots/list" }),
        json!({ "method": "roots/list", "params": {} }),
        json!({ "method": "roots/list", "params": { "_meta": {} } }),
    ] {
        assert!(matches!(read(roots).unwrap(), InputRequest::Roots));
    }
    for malformed in [
        json!({ "method": "elicitation/create", "params": 7 }),
        json!({ "method": "elicitation/create" }),
        json!({ "method": "sampling/createMessage", "params": { "messages": 1 } }),
        json!({ "method": "roots/list", "params": 7 }),
    ] {
        assert!(read(malformed.clone()).is_err(), "{malformed}");
    }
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
