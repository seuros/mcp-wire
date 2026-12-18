use super::*;

#[cfg(feature = "stdio")]
#[test]
fn stdio_apps_advertisement_is_opt_in_and_preserves_other_capabilities() {
    assert!(
        !stdio("server", &[])
            .into_options()
            .capabilities
            .supports_mcp_apps()
    );
    let options = stdio("server", &[])
        .enable_roots(true)
        .enable_mcp_apps()
        .into_options();
    assert!(options.capabilities.supports_mcp_apps());
    assert!(options.capabilities.roots.is_some());
}

#[cfg(feature = "http")]
#[test]
fn http_apps_advertisement_is_opt_in_and_preserves_other_capabilities() {
    assert!(
        !http("https://example.test/mcp")
            .into_options()
            .capabilities
            .supports_mcp_apps()
    );
    let options = http("https://example.test/mcp")
        .enable_sampling()
        .enable_mcp_apps()
        .into_options();
    assert!(options.capabilities.supports_mcp_apps());
    assert!(options.capabilities.sampling.is_some());
}

#[cfg(feature = "stdio")]
#[test]
fn the_protocol_is_negotiated_unless_sessions_are_forced() {
    let negotiated = stdio("server", &[]).into_options().protocol;
    assert!(!negotiated.sessions_only && negotiated.request_meta.is_none());
    let forced = stdio("server", &[])
        .sessions_only()
        .request_meta(|method| {
            serde_json::from_value(serde_json::json!({ "com.example/method": method })).ok()
        })
        .into_options()
        .protocol;
    assert!(forced.sessions_only);
    let meta = forced.request_meta.and_then(|meta| meta("tools/list"));
    assert_eq!(meta.unwrap()["com.example/method"], "tools/list");
}

/// A strict stateful stdio server: it exits unless its first request is `initialize`.
#[cfg(feature = "stdio")]
#[tokio::test]
async fn a_strict_stdio_server_that_dies_on_the_probe_is_started_again() {
    let script = r#"exec awk '
        BEGIN {
            r = "{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{"
            r = r "\"protocolVersion\":\"2025-11-25\",\"capabilities\":{},"
            r = r "\"serverInfo\":{\"name\":\"strict\",\"version\":\"1\"}}}"
        }
        NR == 1 && !/"method":"initialize"/ { exit }
        /"method":"initialize"/ { print r; fflush() }'"#;
    let session = super::stdio("/bin/sh", &["-c".to_owned(), script.to_owned()])
        .request_timeout(std::time::Duration::from_secs(5))
        .connect()
        .await
        .expect("the strict server is initialized after the probe killed it");
    assert!(!session.is_stateless());
    assert_eq!(session.server_info().name(), "strict");
    let _ = session.disconnect().await;
}

/// A strict stateful stdio server that starts reading only after the probe budget.
#[cfg(feature = "stdio")]
fn slow_strict_server() -> StdioBuilder {
    let script = r#"sleep 1.5; exec awk '
        BEGIN {
            r = "{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{"
            r = r "\"protocolVersion\":\"2025-11-25\",\"capabilities\":{},"
            r = r "\"serverInfo\":{\"name\":\"slow\",\"version\":\"1\"}}}"
        }
        NR == 1 && !/"method":"initialize"/ { exit }
        /"method":"initialize"/ { print r; fflush() }'"#;
    stdio("/bin/sh", &["-c".to_owned(), script.to_owned()])
        .request_timeout(std::time::Duration::from_secs(4))
}

#[cfg(feature = "stdio")]
#[tokio::test]
async fn a_slow_strict_stdio_server_that_dies_on_the_probe_is_started_again() {
    let session = slow_strict_server()
        .connect()
        .await
        .expect("the slow strict server is initialized after the probe killed it");
    assert_eq!(session.server_info().name(), "slow");
    let _ = session.disconnect().await;
}

#[cfg(feature = "stdio")]
#[tokio::test]
async fn a_strict_stdio_server_restarts_when_the_probe_times_out_mid_write() {
    let session = slow_strict_server()
        .request_meta(|method| {
            (method == "server/discover").then(|| {
                let padding = Value::String("x".repeat(512 * 1024));
                [("com.example/padding".to_owned(), padding)]
                    .into_iter()
                    .collect()
            })
        })
        .connect()
        .await
        .expect("restart after the discovery deadline elapsed mid-write");
    assert_eq!(session.server_info().name(), "slow");
    session.disconnect().await.unwrap();
}

/// A strict stateful stdio server that closes its input on the probe and keeps its output open.
#[cfg(feature = "stdio")]
#[tokio::test]
async fn a_strict_stdio_server_that_closes_its_input_on_the_probe_is_started_again() {
    let script = r#"read line
        r='{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2025-11-25",'
        r="$r"'"capabilities":{},"serverInfo":{"name":"closed","version":"1"}}}'
        case "$line" in
        *'"method":"initialize"'*) printf '%s\n' "$r"; exec cat >/dev/null;;
        *) exec 0<&-; exec sleep 30;;
        esac"#;
    let session = super::stdio("/bin/sh", &["-c".to_owned(), script.to_owned()])
        .request_timeout(std::time::Duration::from_secs(4))
        .connect()
        .await
        .expect("the server that closed its input on the probe is initialized again");
    assert_eq!(session.server_info().name(), "closed");
    let _ = session.disconnect().await;
}

/// A stdio server that asks for input on its first request, then exits.
#[cfg(feature = "stdio")]
#[tokio::test]
async fn a_server_that_spoke_before_dying_is_not_started_again() {
    let script = r#"echo spawned >> "$0"; read line
        printf '%s\n' '{"jsonrpc":"2.0","id":"ask","method":"elicitation/create","params":{}}'"#;
    for sessions_only in [true, false] {
        let spawns = std::env::temp_dir().join(format!(
            "mcp-guest-spawns-{}-{sessions_only}",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&spawns);
        let args = [
            "-c".to_owned(),
            script.to_owned(),
            spawns.display().to_string(),
        ];
        let mut builder =
            super::stdio("/bin/sh", &args).request_timeout(std::time::Duration::from_secs(4));
        if sessions_only {
            builder = builder.sessions_only();
        }
        assert!(builder.connect().await.is_err());
        let started = std::fs::read_to_string(&spawns).unwrap();
        let _ = std::fs::remove_file(&spawns);
        assert_eq!(started.lines().count(), 1, "sessions only: {sessions_only}");
    }
}
