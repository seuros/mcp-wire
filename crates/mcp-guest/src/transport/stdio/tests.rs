use super::*;

fn transport_for_test(child: StdioChild) -> Arc<StdioTransport> {
    StdioTransport::new(
        child,
        Duration::from_secs(1),
        Duration::from_millis(20),
        Duration::from_secs(1),
    )
}

#[tokio::test]
async fn shutdown_reaps_cooperative_and_stubborn_children() {
    for (script, cooperative) in [
        ("while read -r line; do :; done; exit 0", true),
        ("trap '' TERM; exec sleep 60", false),
    ] {
        let args = vec!["-c".to_string(), script.to_string()];
        let child = StdioChild::spawn("/bin/sh", &args, &HashMap::new(), None)
            .expect("spawn shutdown fixture");
        let transport = StdioTransport::new(
            child,
            Duration::from_secs(1),
            Duration::from_secs(1),
            Duration::from_secs(1),
        );

        transport.shutdown().await.expect("shutdown transport");

        assert!(transport.reaped.load(Ordering::Acquire));
        let status = transport
            .child
            .lock()
            .await
            .try_wait()
            .expect("query child status")
            .expect("shutdown must reap the child");
        assert_eq!(status.success(), cooperative, "child: {script}");
        transport.shutdown().await.expect("idempotent shutdown");
    }
}

#[tokio::test]
async fn read_line_bounded_splits_lines_and_signals_eof() {
    let mut reader: &[u8] = b"one\ntwo\nlast";
    let mut buffer = Vec::new();
    for expected in [b"one".as_slice(), b"two", b"last"] {
        assert!(
            read_line_bounded(&mut reader, &mut buffer, 100)
                .await
                .unwrap()
        );
        assert_eq!(buffer, expected);
        recycle_buffer(&mut buffer);
    }
    assert!(
        !read_line_bounded(&mut reader, &mut buffer, 100)
            .await
            .unwrap()
    );
}

#[tokio::test]
async fn read_line_bounded_rejects_oversized_lines() {
    let data = vec![b'a'; 4096];
    let mut reader: &[u8] = &data;
    let error = read_line_bounded(&mut reader, &mut Vec::new(), 100)
        .await
        .unwrap_err();
    std::assert_matches!(error, GuestError::Protocol(_), "got {error:?}");
}

#[tokio::test]
async fn read_line_bounded_checks_limit_before_copying_even_with_newline() {
    let mut reader: &[u8] = b"123456\n";
    let mut buffer = Vec::new();
    assert!(
        read_line_bounded(&mut reader, &mut buffer, 5)
            .await
            .is_err()
    );
    assert!(
        buffer.is_empty(),
        "oversized chunks must not be allocated first"
    );
    assert!(
        read_line_bounded(&mut reader, &mut buffer, 6)
            .await
            .unwrap()
    );
    assert_eq!(buffer, b"123456");
}

#[tokio::test]
async fn cancelled_read_retains_partial_frame_and_reuses_buffer() {
    let (mut writer, reader) = tokio::io::duplex(64);
    let mut reader = BufReader::new(reader);
    let mut buffer = Vec::new();
    writer.write_all(b"partial").await.unwrap();
    assert!(
        timeout(
            Duration::from_millis(10),
            read_line_bounded(&mut reader, &mut buffer, 100)
        )
        .await
        .is_err()
    );
    assert_eq!(buffer, b"partial");
    writer.write_all(b" frame\n").await.unwrap();
    assert!(
        read_line_bounded(&mut reader, &mut buffer, 100)
            .await
            .unwrap()
    );
    assert_eq!(buffer, b"partial frame");
    let pointer = buffer.as_ptr();
    recycle_buffer(&mut buffer);
    writer.write_all(b"next\n").await.unwrap();
    assert!(
        read_line_bounded(&mut reader, &mut buffer, 100)
            .await
            .unwrap()
    );
    assert_eq!(buffer, b"next");
    assert_eq!(
        buffer.as_ptr(),
        pointer,
        "ordinary frames reuse their buffer"
    );
}

#[test]
fn recycling_releases_oversized_buffers() {
    let mut buffer = vec![0; MAX_RETAINED_BUFFER_BYTES + 1];
    recycle_buffer(&mut buffer);
    assert_eq!(buffer.capacity(), 0);
}

#[test]
fn write_buffer_guard_recycles_on_early_exit() {
    let mut buffer = vec![0; MAX_RETAINED_BUFFER_BYTES + 1];
    {
        let _guard = RecycledBuffer(&mut buffer);
    }
    assert_eq!(buffer.capacity(), 0);
}

#[tokio::test]
async fn recv_skips_non_jsonrpc_output_on_stdout() {
    let args = vec![
        "-c".to_string(),
        r#"printf 'accidental debug output\n{"jsonrpc":"2.0","method":"notifications/noise"}\n'"#
            .to_string(),
    ];
    let child = StdioChild::spawn("/bin/sh", &args, &HashMap::new(), None).expect("spawn child");
    let transport = transport_for_test(child);

    let message = transport.recv().await.expect("valid message after junk");
    let JsonRpcMessage::Notification(notification) = message else {
        panic!("expected notification, got {message:?}");
    };
    assert_eq!(notification.method, "notifications/noise");

    transport.force_shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn write_failure_closes_the_transport() {
    let args = vec!["-c".to_string(), "exit 0".to_string()];
    let child = StdioChild::spawn("/bin/sh", &args, &HashMap::new(), None).expect("spawn child");
    let transport = transport_for_test(child);

    transport
        .child
        .lock()
        .await
        .wait()
        .await
        .expect("child exits");

    let message =
        JsonRpcMessage::Notification(crate::protocol::JsonRpcRequest::notification("ping", None));
    let mut failed = false;
    for _ in 0..64 {
        if transport.send(message.clone()).await.is_err() {
            failed = true;
            break;
        }
    }
    assert!(failed, "writes to a dead child must eventually fail");
    assert!(transport.closed.load(Ordering::Acquire));
    std::assert_matches!(transport.send(message).await, Err(GuestError::Disconnected));

    transport.force_shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn force_shutdown_is_idempotent() {
    let args = vec!["-c".to_string(), "trap '' TERM; exec sleep 60".to_string()];
    let child =
        StdioChild::spawn("/bin/sh", &args, &HashMap::new(), None).expect("spawn stubborn child");
    let transport = transport_for_test(child);

    transport.force_shutdown().await.expect("first shutdown");
    transport.force_shutdown().await.expect("second shutdown");

    assert!(transport.reaped.load(Ordering::Acquire));
}

/// MOCKED: an awk server that speaks only `initialize` and starts reading late.
#[tokio::test]
async fn a_server_reading_the_probe_slowly_still_connects_through_initialize() {
    let script = r#"sleep 1; exec awk '
        BEGIN {
            r = "{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{"
            r = r "\"protocolVersion\":\"2025-11-25\",\"capabilities\":{},"
            r = r "\"serverInfo\":{\"name\":\"slow\",\"version\":\"1\"}}}"
        }
        /"method":"server\/discover"/ {
            print "{\"jsonrpc\":\"2.0\",\"id\":0,\"error\":{\"code\":-32601,\"message\":\"no\"}}"
            fflush()
        }
        /"method":"initialize"/ {
            print r
            fflush()
        }'"#;
    let args = vec!["-c".to_string(), script.to_string()];
    let child = StdioChild::spawn("/bin/sh", &args, &HashMap::new(), None).expect("spawn fixture");
    let transport = StdioTransport::new(
        child,
        Duration::from_secs(5),
        Duration::from_millis(200),
        Duration::from_secs(1),
    );
    let padding = serde_json::json!("x".repeat(512 * 1024));
    let options = crate::runtime::ConnectionOptions {
        client_info: crate::protocol::Implementation::new("guest", "1"),
        capabilities: crate::protocol::ClientCapabilities {
            experimental: Some([("com.example/padding".to_owned(), padding)].into()),
            ..crate::protocol::ClientCapabilities::default()
        },
        handler: Arc::new(crate::handler::NoopClientHandler),
        default_timeout: Duration::from_secs(3),
        protocol: crate::runtime::ProtocolOptions::default(),
    };

    let session = crate::runtime::connect_with_transport(transport, options)
        .await
        .expect("a stateful server connects");
    assert!(!session.is_stateless());
    assert_eq!(session.server_info().name(), "slow");
    let _ = session.disconnect().await;
}

#[tokio::test]
async fn a_frame_still_unwritten_when_connect_times_out_fails_the_connect() {
    let args = vec!["-c".to_string(), "exec sleep 60".to_string()];
    let child = StdioChild::spawn("/bin/sh", &args, &HashMap::new(), None).expect("spawn fixture");
    let transport = StdioTransport::new(
        child,
        Duration::from_secs(5),
        Duration::from_millis(20),
        Duration::from_secs(1),
    );
    let padding = serde_json::json!("x".repeat(512 * 1024));
    let options = crate::runtime::ConnectionOptions {
        client_info: crate::protocol::Implementation::new("guest", "1"),
        capabilities: crate::protocol::ClientCapabilities {
            experimental: Some([("com.example/padding".to_owned(), padding)].into()),
            ..crate::protocol::ClientCapabilities::default()
        },
        handler: Arc::new(crate::handler::NoopClientHandler),
        default_timeout: Duration::from_millis(400),
        protocol: crate::runtime::ProtocolOptions::default(),
    };

    let started = tokio::time::Instant::now();
    let failed = crate::runtime::connect_with_transport(transport.clone(), options).await;
    std::assert_matches!(failed.err(), Some(GuestError::Timeout(_)));
    assert!(started.elapsed() < Duration::from_secs(1));
    for _ in 0..200 {
        if transport.reaped.load(Ordering::Acquire) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("the child outlived the failed connect");
}

#[tokio::test]
async fn the_stdio_writer_skips_timed_out_and_dropped_calls() -> Result<(), GuestError> {
    let script = r#"exec awk '
        /"method":"initialize"/ {
            print "{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"protocolVersion\":\"2025-11-25\"," \
                "\"capabilities\":{},\"serverInfo\":{\"name\":\"writer\",\"version\":\"1\"}}}"
            fflush()
        }
        /"method":"tools\/call"/ { calls++ }
        /"method":"ping"/ {
            print "{\"jsonrpc\":\"2.0\",\"id\":4,\"result\":{\"calls\":" calls+0 "}}"
            fflush()
        }'"#;
    let args = ["-c".to_owned(), script.to_owned()];
    let child = StdioChild::spawn("/bin/sh", &args, &HashMap::new(), None)?;
    let transport = transport_for_test(child);
    let mut options = crate::stateless::test_host::options(crate::handler::NoopClientHandler);
    options.protocol.sessions_only = true;
    let session = crate::runtime::connect_with_transport(transport.clone(), options).await?;
    let writer = transport.writer.lock().await;
    let call = || session.call_tool("create_item", None);
    assert!(timeout(Duration::from_millis(30), call()).await.is_err());
    let limit = Some(Duration::from_millis(30));
    let params = Some(serde_json::json!({"name": "create_item"}));
    let timed = session.request_value_with_timeout("tools/call", params, limit);
    std::assert_matches!(timed.await, Err(GuestError::Timeout(_)));
    drop(writer);
    let result = session.request_value("ping", None).await?;
    assert_eq!(result["calls"], 0);
    session.disconnect().await
}

#[tokio::test]
async fn a_frame_is_written_whole_or_the_transport_is_broken() {
    let request = |id: i64, method: &str, padding: usize| {
        JsonRpcMessage::Request(crate::protocol::JsonRpcRequest::new(
            serde_json::json!(id),
            method,
            Some(serde_json::json!({"padding": "x".repeat(padding)})),
        ))
    };
    let args = vec!["-c".to_string(), "sleep 0.5; exec cat".to_string()];
    let child = StdioChild::spawn("/bin/sh", &args, &HashMap::new(), None).expect("spawn fixture");
    let transport = transport_for_test(child);
    let reader = Arc::clone(&transport);
    let echoed = tokio::spawn(async move {
        let mut echoed = Vec::new();
        for _ in 0..2 {
            if let Ok(JsonRpcMessage::Request(request)) = reader.recv().await {
                echoed.push((request.id, request.method));
            }
        }
        echoed
    });
    let abandoned = request(0, "server/discover", 1024 * 1024);
    let gave_up = tokio::time::timeout(Duration::from_millis(100), transport.send(abandoned)).await;
    assert!(
        gave_up.is_err(),
        "the child reads nothing yet, so the frame cannot fit the pipe"
    );
    transport
        .send(request(1, "initialize", 0))
        .await
        .expect("the next frame follows the whole one");
    assert_eq!(
        echoed.await.expect("reader"),
        [
            (Some(serde_json::json!(0)), "server/discover".to_owned()),
            (Some(serde_json::json!(1)), "initialize".to_owned()),
        ]
    );
    transport.force_shutdown().await.expect("shutdown");

    let args = vec!["-c".to_string(), "exec sleep 60".to_string()];
    let child = StdioChild::spawn("/bin/sh", &args, &HashMap::new(), None).expect("spawn fixture");
    let transport = StdioTransport::new(
        child,
        Duration::from_millis(50),
        Duration::from_millis(20),
        Duration::from_secs(1),
    );
    let cut = transport
        .send(request(0, "server/discover", 4 * 1024 * 1024))
        .await;
    std::assert_matches!(cut, Err(GuestError::Timeout(_)));
    let appended = transport.send(request(1, "initialize", 0)).await;
    std::assert_matches!(appended, Err(GuestError::Disconnected));
    transport.force_shutdown().await.expect("shutdown");
}
