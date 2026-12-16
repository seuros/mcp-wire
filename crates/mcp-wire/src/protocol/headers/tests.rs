use serde_json::json;

use super::*;

/// The specification's encoding examples.
const EXAMPLES: [(&str, &str); 5] = [
    ("us-west1", "us-west1"),
    ("Hello, 世界", "=?base64?SGVsbG8sIOS4lueVjA==?="),
    (" padded ", "=?base64?IHBhZGRlZCA=?="),
    ("line1\nline2", "=?base64?bGluZTEKbGluZTI=?="),
    ("=?base64?literal?=", "=?base64?PT9iYXNlNjQ/bGl0ZXJhbD89?="),
];

#[test]
fn values_round_trip_through_the_specification_examples() {
    for (value, header) in EXAMPLES {
        assert_eq!(encode_value(value), header);
        assert_eq!(decode_value(header).as_deref(), Some(value));
    }
}

#[test]
fn interior_spaces_stay_plain() {
    assert_eq!(encode_value("a b"), "a b");
}

#[test]
fn a_malformed_sentinel_decodes_to_nothing() {
    assert_eq!(decode_value("=?base64?***?="), None);
    assert_eq!(decode_value("=?base64?/w==?="), None);
}

#[test]
fn name_source_follows_the_method() {
    let params = json!({ "name": "get_weather", "uri": "file:///a" });
    assert_eq!(
        name_source("tools/call", Some(&params)),
        Some("get_weather")
    );
    assert_eq!(
        name_source("prompts/get", Some(&params)),
        Some("get_weather")
    );
    assert_eq!(
        name_source("resources/read", Some(&params)),
        Some("file:///a")
    );
    let task = json!({ "taskId": "t-1" });
    for method in ["tasks/get", "tasks/update", "tasks/cancel"] {
        assert_eq!(name_source(method, Some(&task)), Some("t-1"));
    }
    assert_eq!(name_source("tools/list", Some(&params)), None);
    assert_eq!(name_source("tools/call", None), None);
}
