use super::*;

#[test]
fn test_supported_version() {
    assert!(is_supported_protocol_version("2025-11-25"));
    assert!(is_supported_protocol_version("2025-06-18"));
    assert!(!is_supported_protocol_version("2024-01-01"));
}

#[test]
fn test_negotiate_supported_version() {
    assert_eq!(
        negotiate_protocol_version("2025-11-25"),
        ProtocolVersion::V2025_11_25
    );
    assert_eq!(
        negotiate_protocol_version("2025-06-18"),
        ProtocolVersion::V2025_06_18
    );
}

#[test]
fn test_negotiate_unsupported_version() {
    assert_eq!(
        negotiate_protocol_version("2024-01-01"),
        ProtocolVersion::V2025_11_25
    );
}

#[test]
fn a_stateless_version_is_never_negotiated_by_initialize() {
    assert_eq!(
        negotiate_protocol_version("2026-07-28"),
        ProtocolVersion::V2025_11_25
    );
}

#[test]
fn versions_order_by_release_and_round_trip_their_names() {
    assert!(ProtocolVersion::V2025_06_18 < ProtocolVersion::V2025_11_25);
    assert!(ProtocolVersion::V2025_11_25 < ProtocolVersion::V2026_07_28);
    assert_eq!(ProtocolVersion::LATEST, ProtocolVersion::V2026_07_28);
    assert_eq!(
        ProtocolVersion::LATEST_HANDSHAKE,
        ProtocolVersion::V2025_11_25
    );
    assert_eq!(
        SUPPORTED_PROTOCOL_VERSIONS,
        ["2026-07-28", "2025-11-25", "2025-06-18"]
    );
    for version in ProtocolVersion::ALL {
        assert_eq!(ProtocolVersion::parse(version.as_str()), Some(version));
        assert_eq!(version.to_string(), version.as_str());
    }
    assert_eq!(ProtocolVersion::parse("2099-01-01"), None);
}

#[test]
fn only_the_stateless_version_folds_resource_not_found_into_invalid_params() {
    assert!(ProtocolVersion::V2026_07_28.is_stateless());
    assert!(!ProtocolVersion::V2025_11_25.is_stateless());
    assert!(!ProtocolVersion::V2025_06_18.is_stateless());
    assert_eq!(
        ProtocolVersion::V2026_07_28.resource_not_found_code(),
        -32602
    );
    assert_eq!(
        ProtocolVersion::V2025_11_25.resource_not_found_code(),
        -32002
    );
    assert_eq!(
        ProtocolVersion::V2025_06_18.resource_not_found_code(),
        -32002
    );
}
