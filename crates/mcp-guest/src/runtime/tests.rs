use std::collections::VecDeque;

use tokio::sync::Mutex;

use super::*;
use crate::handler::NoopClientHandler;
use crate::protocol::Implementation;
use crate::protocol::ServerCapabilities;
use crate::transport::TransportFuture;
use crate::transport::test_support::Inbox;
use crate::transport::test_support::closed;

struct MockTransport {
    sent: Mutex<Vec<JsonRpcMessage>>,
    incoming: Mutex<VecDeque<JsonRpcMessage>>,
}

impl MockTransport {
    fn new(incoming: Vec<JsonRpcMessage>) -> Arc<Self> {
        Arc::new(Self {
            sent: Mutex::new(Vec::new()),
            incoming: Mutex::new(VecDeque::from(incoming)),
        })
    }
}

impl MessageTransport for MockTransport {
    fn send<'a>(&'a self, message: JsonRpcMessage) -> TransportFuture<'a, ()> {
        Box::pin(async move {
            self.sent.lock().await.push(message);
            Ok(())
        })
    }

    fn recv<'a>(&'a self) -> TransportFuture<'a, JsonRpcMessage> {
        Box::pin(async move {
            self.incoming
                .lock()
                .await
                .pop_front()
                .ok_or(GuestError::Disconnected)
        })
    }

    fn shutdown<'a>(&'a self) -> TransportFuture<'a, ()> {
        closed()
    }
}

#[tokio::test]
async fn handshake_rejects_a_stateless_version() {
    let transport = MockTransport::new(vec![JsonRpcMessage::Response(JsonRpcResponse::success(
        serde_json::json!(1),
        serde_json::to_value(InitializeResult {
            protocol_version: "2026-07-28".to_string(),
            capabilities: ServerCapabilities::default(),
            server_info: Implementation::new("example-server", "1.0.0"),
            instructions: None,
        })
        .unwrap(),
    ))]);

    let refused = perform_handshake(
        Arc::clone(&transport) as Arc<dyn MessageTransport>,
        &ConnectionOptions {
            client_info: Implementation::new("test-client", "1.0.0"),
            capabilities: ClientCapabilities::default(),
            handler: Arc::new(NoopClientHandler),
            default_timeout: Duration::from_secs(30),
            protocol: Default::default(),
        },
    )
    .await;

    std::assert_matches!(
        refused,
        Err(GuestError::VersionMismatch { server, .. }) if server == "2026-07-28"
    );
}

#[tokio::test]
async fn handshake_accepts_previous_version_and_replies_to_ping() {
    let transport = MockTransport::new(vec![
        JsonRpcMessage::Request(JsonRpcRequest::new(
            serde_json::json!("ping-1"),
            "ping",
            Some(serde_json::json!({})),
        )),
        JsonRpcMessage::Response(JsonRpcResponse::success(
            serde_json::json!(1),
            serde_json::to_value(InitializeResult {
                protocol_version: "2025-06-18".to_string(),
                capabilities: ServerCapabilities::default(),
                server_info: Implementation::new("example-server", "1.0.0"),
                instructions: None,
            })
            .unwrap(),
        )),
    ]);

    let info = perform_handshake(
        Arc::clone(&transport) as Arc<dyn MessageTransport>,
        &ConnectionOptions {
            client_info: Implementation::new("test-client", "1.0.0"),
            capabilities: ClientCapabilities::default(),
            handler: Arc::new(NoopClientHandler),
            default_timeout: Duration::from_secs(30),
            protocol: Default::default(),
        },
    )
    .await
    .unwrap();

    assert_eq!(info.protocol_version, "2025-06-18");

    let sent = transport.sent.lock().await;
    assert_eq!(sent.len(), 3);
    std::assert_matches!(
        &sent[0], JsonRpcMessage::Request(request) if request.method == "initialize"
    );
    assert!(sent.iter().any(|message| matches!(
        message,
        JsonRpcMessage::Response(response) if response.id == Some(serde_json::json!("ping-1"))
    )));
    assert!(sent.iter().any(|message| matches!(
        message,
        JsonRpcMessage::Notification(notification)
            if notification.method == "notifications/initialized"
    )));
}

struct PendingTransport;

impl MessageTransport for PendingTransport {
    fn send<'a>(&'a self, _message: JsonRpcMessage) -> TransportFuture<'a, ()> {
        closed()
    }

    fn recv<'a>(&'a self) -> TransportFuture<'a, JsonRpcMessage> {
        Box::pin(std::future::pending())
    }

    fn shutdown<'a>(&'a self) -> TransportFuture<'a, ()> {
        closed()
    }
}

#[tokio::test]
async fn connect_times_out_when_server_never_answers_initialize() {
    let result = connect_with_transport(
        Arc::new(PendingTransport),
        ConnectionOptions {
            client_info: Implementation::new("test-client", "1.0.0"),
            capabilities: ClientCapabilities::default(),
            handler: Arc::new(NoopClientHandler),
            default_timeout: Duration::from_millis(50),
            protocol: Default::default(),
        },
    )
    .await;

    std::assert_matches!(result.err(), Some(GuestError::Timeout(_)));
}

struct SlowSendTransport(Inbox);

impl SlowSendTransport {
    fn new() -> Arc<Self> {
        Arc::new(Self(Inbox::new()))
    }
}

impl MessageTransport for SlowSendTransport {
    fn send<'a>(&'a self, message: JsonRpcMessage) -> TransportFuture<'a, ()> {
        Box::pin(async move {
            if let JsonRpcMessage::Request(request) = &message {
                tokio::task::yield_now().await;
                assert_eq!(
                    tracing::Span::current()
                        .metadata()
                        .map(tracing::Metadata::name),
                    Some(request.method.as_str()),
                    "each spawned send must retain its own request span"
                );
                if request.method == "slow" {
                    std::future::pending::<()>().await;
                }
                self.0
                    .answer(request.id.clone().unwrap(), serde_json::json!({"ok": true}));
            }
            Ok(())
        })
    }

    fn recv<'a>(&'a self) -> TransportFuture<'a, JsonRpcMessage> {
        self.0.recv()
    }

    fn shutdown<'a>(&'a self) -> TransportFuture<'a, ()> {
        closed()
    }
}

#[tokio::test]
async fn slow_request_send_does_not_block_other_requests() {
    let dispatch = tracing::Dispatch::new(tracing::subscriber::Registry::default());
    let _subscriber = tracing::dispatcher::set_default(&dispatch);
    let transport = SlowSendTransport::new();
    let shared = Arc::new(SharedState::new(
        ServerInfo {
            server_info: Implementation::new("test-server", "1.0.0"),
            protocol_version: "2025-06-18".to_string(),
            capabilities: ServerCapabilities::default(),
            instructions: None,
        },
        Duration::from_secs(5),
    ));
    let (command_tx, command_rx) = mpsc::channel(8);
    let runtime = tokio::spawn(run_runtime(
        Arc::clone(&transport) as Arc<dyn MessageTransport>,
        shared,
        Arc::new(NoopClientHandler),
        command_rx,
        HashMap::new(),
    ));

    let (slow_tx, mut slow_rx) = oneshot::channel();
    command_tx
        .send(RuntimeCommand::Request {
            request_id: RequestId::number(10),
            method: "slow".to_string(),
            params: None,
            response_tx: slow_tx,
            span: tracing::info_span!("slow"),
            lifetime: Arc::default(),
        })
        .await
        .unwrap();

    let (fast_tx, fast_rx) = oneshot::channel();
    command_tx
        .send(RuntimeCommand::Request {
            request_id: RequestId::number(11),
            method: "fast".to_string(),
            params: None,
            response_tx: fast_tx,
            span: tracing::info_span!("fast"),
            lifetime: Arc::default(),
        })
        .await
        .unwrap();

    let fast = tokio::time::timeout(Duration::from_secs(1), fast_rx)
        .await
        .expect("fast request must complete while slow send is in flight")
        .unwrap()
        .unwrap();
    assert_eq!(fast, serde_json::json!({"ok": true}));
    assert!(slow_rx.try_recv().is_err());

    drop(command_tx);
    let _ = runtime.await;
}

#[tokio::test]
async fn an_acknowledgement_grants_only_the_stream_still_open() {
    use crate::stateless::Listening;
    use crate::stateless::Stateless;

    let mut shared = SharedState::new(
        ServerInfo {
            server_info: Implementation::new("test-server", "1.0.0"),
            protocol_version: "2026-07-28".to_string(),
            capabilities: ServerCapabilities::default(),
            instructions: None,
        },
        Duration::from_secs(5),
    );
    let stateless = Stateless::new(
        ProtocolVersion::LATEST,
        &ClientCapabilities::default(),
        &Implementation::new("test-client", "1.0.0"),
        Arc::new(NoopClientHandler),
    )
    .unwrap();
    let open = |request: i64| Listening {
        request: Some(RequestId::number(request)),
        ..Listening::default()
    };
    stateless.listening.send_replace(open(5));
    shared.stateless = Some(stateless);
    let shared = Arc::new(shared);

    let held = shared.tools.hold().await;
    let acknowledging = tokio::spawn({
        let shared = Arc::clone(&shared);
        async move {
            let acknowledged = JsonRpcRequest::notification(
                "notifications/subscriptions/acknowledged",
                Some(serde_json::json!({
                    "notifications": {"toolsListChanged": true},
                    "_meta": {"io.modelcontextprotocol/subscriptionId": 5},
                })),
            );
            let (mut pending, mut inbound) = (HashMap::new(), HashMap::new());
            let handler = Arc::new(NoopClientHandler);
            dispatch_notification(acknowledged, shared, handler, &mut pending, &mut inbound).await;
        }
    });
    tokio::task::yield_now().await;
    let replaced = shared.stateless.as_ref().unwrap();
    replaced.listening.send_replace(open(6));
    drop(held);
    acknowledging.await.unwrap();

    let listening = replaced.listening.borrow();
    assert_eq!(listening.request, Some(RequestId::number(6)));
    assert!(listening.granted.is_none());
}

/// No server: only the dispatcher decides which stream a notification came on.
#[tokio::test]
async fn a_notification_from_a_replaced_stream_is_dropped() {
    use crate::stateless::Listening;
    use crate::stateless::Stateless;
    use crate::stateless::test_host::Recorder;
    use crate::stateless::test_host::Seen;

    let mut shared = SharedState::new(
        ServerInfo {
            server_info: Implementation::new("test-server", "1.0.0"),
            protocol_version: "2026-07-28".to_string(),
            capabilities: ServerCapabilities::default(),
            instructions: None,
        },
        Duration::from_secs(5),
    );
    let stateless = Stateless::new(
        ProtocolVersion::LATEST,
        &ClientCapabilities::default(),
        &Implementation::new("test-client", "1.0.0"),
        Arc::new(NoopClientHandler),
    )
    .unwrap();
    stateless.listening.send_replace(Listening {
        request: Some(RequestId::number(6)),
        ..Listening::default()
    });
    shared.stateless = Some(stateless);
    let shared = Arc::new(shared);
    let (handler, mut events) = Recorder::new();
    let handler: Arc<dyn ClientHandler> = Arc::new(handler);
    let changed = |stream: i64| {
        JsonRpcRequest::notification(
            "notifications/tools/list_changed",
            Some(serde_json::json!({
                "_meta": {"io.modelcontextprotocol/subscriptionId": stream},
            })),
        )
    };

    for stream in [5, 6] {
        let (mut pending, mut inbound) = (HashMap::new(), HashMap::new());
        let shared = Arc::clone(&shared);
        let handler = Arc::clone(&handler);
        dispatch_notification(changed(stream), shared, handler, &mut pending, &mut inbound).await;
    }
    let told = tokio::time::timeout(Duration::from_secs(1), events.recv()).await;
    assert_eq!(told.ok().flatten(), Some(Seen::ToolsListChanged));
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(events.try_recv().is_err());
}
