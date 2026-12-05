use super::Challenge;

#[test]
fn reads_resource_metadata() {
    let challenge = Challenge::parse(
        r#"Bearer resource_metadata="https://mcp.example/.well-known/oauth-protected-resource/mcp""#,
    );
    assert_eq!(
        challenge.resource_metadata.as_deref(),
        Some("https://mcp.example/.well-known/oauth-protected-resource/mcp")
    );
    assert_eq!(challenge.scope, None);
}

#[test]
fn reads_every_bearer_parameter() {
    let challenge = Challenge::parse(
        r#"Bearer error="insufficient_scope", scope="files:read files:write", error_description="need \"write\"", resource_metadata="https://x/m""#,
    );
    assert!(challenge.is_insufficient_scope());
    assert_eq!(challenge.scopes(), vec!["files:read", "files:write"]);
    assert_eq!(
        challenge.error_description.as_deref(),
        Some(r#"need "write""#)
    );
    assert_eq!(challenge.resource_metadata.as_deref(), Some("https://x/m"));
}

#[test]
fn skips_other_schemes() {
    let challenge =
        Challenge::parse(r#"Basic realm="legacy", Bearer scope=mcp, DPoP algs="ES256""#);
    assert_eq!(challenge.scope.as_deref(), Some("mcp"));
    assert_eq!(challenge.resource_metadata, None);
}

#[test]
fn a_non_bearer_header_reads_empty() {
    assert_eq!(Challenge::parse(r#"Basic realm="x""#), Challenge::default());
    assert_eq!(Challenge::parse(""), Challenge::default());
}

#[test]
fn displays_the_error() {
    let challenge = Challenge::parse(r#"Bearer error="invalid_token""#);
    assert_eq!(challenge.to_string(), "invalid_token");
    assert_eq!(Challenge::default().to_string(), "authorization required");
}
