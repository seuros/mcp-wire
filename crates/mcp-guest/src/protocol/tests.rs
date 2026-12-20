use super::*;

#[test]
fn the_client_speaks_both_protocols_and_initializes_with_the_handshake_one() {
    assert_eq!(latest_supported_protocol_version(), "2025-11-25");
    assert_eq!(
        SUPPORTED_PROTOCOL_VERSIONS,
        ["2026-07-28", "2025-11-25", "2025-06-18"]
    );
    assert!(is_supported_protocol_version("2025-11-25"));
    assert!(is_supported_protocol_version("2026-07-28"));
    assert!(is_supported_protocol_version("2025-06-18"));
}

#[test]
fn test_call_tool_result_allows_structured_content_without_blocks() {
    let result: CallToolResult = serde_json::from_value(serde_json::json!({
        "structuredContent": {
            "answer": 42
        }
    }))
    .unwrap();

    assert!(result.content.is_empty());
    assert_eq!(result.structured_content.unwrap()["answer"], 42);
}

#[test]
fn an_explicit_null_structured_content_survives_a_round_trip() {
    let call = serde_json::json!({ "structuredContent": null });
    let result: CallToolResult = serde_json::from_value(call.clone()).unwrap();
    assert_eq!(result.structured_content, Some(serde_json::Value::Null));
    assert_eq!(serde_json::to_value(&result).unwrap(), call);

    let block = serde_json::json!({
        "type": "tool_result",
        "toolUseId": "t1",
        "content": [],
        "structuredContent": null
    });
    let content: SamplingMessageContentBlock = serde_json::from_value(block.clone()).unwrap();
    assert_eq!(serde_json::to_value(&content).unwrap(), block);

    let absent: CallToolResult = serde_json::from_value(serde_json::json!({})).unwrap();
    assert_eq!(absent.structured_content, None);
}

#[test]
fn test_resource_link_uses_resource_link_tag() {
    let content = ContentBlock::ResourceLink {
        uri: "file:///tmp/example".to_string(),
        name: "example".to_string(),
        title: None,
        description: None,
        mime_type: None,
        size: None,
        icons: None,
        annotations: None,
        meta: None,
    };

    let json = serde_json::to_value(content).unwrap();
    assert_eq!(json["type"], "resource_link");
}

#[test]
fn test_create_message_result_accepts_current_shape() {
    let result: CreateMessageResult = serde_json::from_value(serde_json::json!({
        "role": "assistant",
        "content": {
            "type": "text",
            "text": "hello"
        },
        "model": "test-model",
        "stopReason": "endTurn"
    }))
    .unwrap();

    assert_eq!(result.role, Role::Assistant);
    assert_eq!(result.stop_reason.as_deref(), Some("endTurn"));
}

#[test]
fn test_url_elicitation_request_deserializes() {
    let request: CreateElicitationRequest = serde_json::from_value(serde_json::json!({
        "mode": "url",
        "message": "Authorize access",
        "elicitationId": "auth-1",
        "url": "https://example.com/auth"
    }))
    .unwrap();

    match request {
        CreateElicitationRequest::Url(params) => {
            assert_eq!(params.elicitation_id.as_deref(), Some("auth-1"));
        }
        CreateElicitationRequest::Form(_) => panic!("expected url request"),
    }
}

#[test]
fn test_completion_result_accepts_string_values() {
    let result: CompleteResult = serde_json::from_value(serde_json::json!({
        "completion": {
            "values": ["alpha", "beta"],
            "hasMore": false
        }
    }))
    .unwrap();

    assert_eq!(result.completion.values, vec!["alpha", "beta"]);
}

#[test]
fn test_completion_result_accepts_legacy_object_values() {
    let result: CompleteResult = serde_json::from_value(serde_json::json!({
        "completion": {
            "values": [
                { "value": "alpha", "label": "Alpha" },
                { "value": "beta" }
            ]
        }
    }))
    .unwrap();

    assert_eq!(result.completion.values, vec!["alpha", "beta"]);
}

#[test]
fn test_server_capabilities_accepts_legacy_completion_field() {
    let capabilities: ServerCapabilities = serde_json::from_value(serde_json::json!({
        "completion": {}
    }))
    .unwrap();

    assert!(capabilities.completions.is_some());
    assert!(capabilities.extra.is_empty());
    assert_eq!(
        serde_json::to_value(capabilities).unwrap(),
        serde_json::json!({"completions": {}})
    );
}

#[test]
fn test_server_capabilities_preserve_extensions() {
    let value = serde_json::json!({
        "resources": {"subscribe": true, "listChanged": false},
        "experimental": {
            "vendor/feature": {"version": "2", "modes": ["push", "pull"]},
            "vendor/disabled": false
        },
        "vendor/extra": {"enabled": false, "version": 3}
    });
    let capabilities: ServerCapabilities = serde_json::from_value(value.clone()).unwrap();

    assert_eq!(capabilities.extra["vendor/extra"], value["vendor/extra"]);
    assert_eq!(serde_json::to_value(capabilities).unwrap(), value);
}

#[test]
fn test_cancelled_notification_allows_missing_request_id() {
    let params: CancelledNotificationParams = serde_json::from_value(serde_json::json!({
        "reason": "server shutdown"
    }))
    .unwrap();

    assert!(params.request_id.is_none());
    assert_eq!(params.reason.as_deref(), Some("server shutdown"));
}

#[test]
fn test_call_tool_response_accepts_task_result() {
    let response: CallToolResponse = serde_json::from_value(serde_json::json!({
        "task": {
            "taskId": "task-123",
            "status": "working",
            "createdAt": "2026-03-24T00:00:00Z",
            "lastUpdatedAt": "2026-03-24T00:00:00Z",
            "ttl": null
        }
    }))
    .unwrap();

    let task = response.into_task().expect("expected task result");
    assert_eq!(task.task.task_id, "task-123");
}

#[test]
fn moved_answers_serialize_as_serde_does() {
    use serde_json::json;
    let annotated = json!({"audience": ["user"], "priority": 0.5});
    let blocks: Vec<SamplingMessageContentBlock> = serde_json::from_value(json!([
        {"type": "text", "text": "t", "annotations": annotated, "_meta": {"k": 1}},
        {"type": "image", "data": "aW1n", "mimeType": "image/png"},
        {"type": "audio", "data": "YXU=", "mimeType": "audio/wav"},
        {"type": "tool_use", "id": "u", "name": "n", "input": {"a": 1}},
        {"type": "tool_result", "toolUseId": "u", "structuredContent": null, "isError": true,
            "content": [
                {"type": "text", "text": "r"},
                {"type": "resource_link", "uri": "file:///a", "name": "a", "size": 3,
                    "icons": [
                        {"src": "https://example.test/i.png"},
                        {"src": "data:image/png;base64,aWNvbg==", "mimeType": "image/png",
                            "sizes": ["16x16", "32x32"], "theme": "dark"},
                    ]},
                {"type": "resource", "resource": {"uri": "file:///b", "text": "b"}},
                {"type": "resource", "resource": {"uri": "file:///c", "blob": "Yw==",
                    "mimeType": "application/octet-stream"}},
            ]},
    ]))
    .unwrap();
    let message = CreateMessageResult {
        role: Role::Assistant,
        content: OneOrMany::Many(blocks),
        model: "m".into(),
        stop_reason: Some("endTurn".into()),
        meta: Some(json!({"k": 2})),
    };
    let elicited = CreateElicitationResult {
        action: ElicitationAction::Accept,
        content: Some(json!({"a": "b"})),
    };
    let roots: ListRootsResult = serde_json::from_value(json!({"roots": [
        {"uri": "file:///w", "name": "w", "_meta": {"k": 3}},
        {"uri": "file:///v"},
    ]}))
    .unwrap();
    let task: CreateTaskResult = serde_json::from_value(json!({"task": {
        "taskId": "t", "status": "working", "createdAt": "2026-01-01T00:00:00Z",
        "lastUpdatedAt": "2026-01-01T00:00:00Z", "ttl": null,
        "statusMessage": "working on it", "pollInterval": 500,
    }}))
    .unwrap();

    let serialized = serde_json::to_value(&message).unwrap();
    let response = CreateMessageResponse::Result(message);
    assert_eq!(
        response
            .into_value(CreateMessageResult::into_value)
            .unwrap(),
        serialized
    );
    assert_eq!(
        elicited.clone().into_value().unwrap(),
        serde_json::to_value(&elicited).unwrap()
    );
    assert_eq!(
        roots.clone().into_value(),
        serde_json::to_value(&roots).unwrap()
    );
    let serialized = serde_json::to_value(&task).unwrap();
    let tasked = CreateElicitationResponse::Task(task);
    let tasked = tasked.into_value(CreateElicitationResult::into_value);
    assert_eq!(tasked.unwrap(), serialized);
}
