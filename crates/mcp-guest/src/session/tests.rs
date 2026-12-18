use super::*;
use crate::handler::NoopClientHandler;
use crate::protocol::ClientCapabilities;
use crate::protocol::Implementation;
use crate::protocol::JsonRpcMessage;
use crate::runtime::ConnectionOptions;
use crate::runtime::connect_with_transport;
use crate::transport::TransportFuture;
use crate::transport::test_support::Inbox;
use crate::transport::test_support::closed;
use tokio::sync::Mutex;

struct CursorLoopTransport {
    inbox: Inbox,
    logging_requests: Mutex<Vec<Value>>,
    resource_reads: Mutex<Vec<Value>>,
}

impl CursorLoopTransport {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            inbox: Inbox::new(),
            logging_requests: Mutex::new(Vec::new()),
            resource_reads: Mutex::new(Vec::new()),
        })
    }
}

impl MessageTransport for CursorLoopTransport {
    fn send<'a>(&'a self, message: JsonRpcMessage) -> TransportFuture<'a, ()> {
        Box::pin(async move {
            if let JsonRpcMessage::Request(request) = &message {
                let id = request.id.clone().unwrap();
                let result = match request.method.as_str() {
                    "initialize" => serde_json::json!({
                        "protocolVersion": "2025-11-25",
                        "capabilities": {"logging": {}},
                        "serverInfo": {"name": "loop-server", "version": "0.0.1"}
                    }),
                    "tools/list" => serde_json::json!({
                        "tools": [],
                        "nextCursor": "same-cursor"
                    }),
                    "logging/setLevel" => {
                        self.logging_requests
                            .lock()
                            .await
                            .push(request.params.clone().unwrap());
                        serde_json::json!({})
                    }
                    "resources/read" => {
                        let params = request.params.clone().unwrap();
                        let uri = params["uri"].clone();
                        self.resource_reads.lock().await.push(params);
                        serde_json::json!({"contents": [{"uri": uri, "text": "ok"}]})
                    }
                    other => serde_json::json!({"unexpected": other}),
                };
                self.inbox.answer(id, result);
            }
            Ok(())
        })
    }

    fn recv<'a>(&'a self) -> TransportFuture<'a, JsonRpcMessage> {
        self.inbox.recv()
    }

    fn shutdown<'a>(&'a self) -> TransportFuture<'a, ()> {
        closed()
    }
}

#[tokio::test]
async fn logging_levels_use_typed_wire_names_and_reject_invalid_values_locally() {
    let transport = CursorLoopTransport::new();
    let session = connect_with_transport(
        transport.clone(),
        ConnectionOptions {
            client_info: Implementation::new("test-client", "1.0.0"),
            capabilities: ClientCapabilities::default(),
            handler: Arc::new(NoopClientHandler),
            default_timeout: Duration::from_secs(5),
            protocol: Default::default(),
        },
    )
    .await
    .unwrap();

    let levels = [
        "emergency",
        "alert",
        "critical",
        "error",
        "warning",
        "notice",
        "info",
        "debug",
    ];
    for level in levels {
        session.set_logging_level(level).await.unwrap();
    }
    // Preserve compatibility with owned strings as well as borrowed strings.
    session.set_logging_level("info".to_owned()).await.unwrap();
    let expected: Vec<_> = levels
        .into_iter()
        .chain(["info"])
        .map(|level| serde_json::json!({"level": level}))
        .collect();
    assert_eq!(*transport.logging_requests.lock().await, expected);

    for invalid in ["", "warn", "INFO", " info", "warning "] {
        assert!(matches!(
            session.set_logging_level(invalid).await,
            Err(GuestError::InvalidParams(_))
        ));
    }
    assert_eq!(*transport.logging_requests.lock().await, expected);
    // Invalid input must neither send a request nor disconnect a healthy session.
    session.set_logging_level("debug").await.unwrap();
    assert_eq!(
        transport.logging_requests.lock().await.len(),
        expected.len() + 1
    );
    session.disconnect().await.unwrap();
}

#[tokio::test]
async fn list_tools_rejects_a_server_that_repeats_cursors() {
    let session = connect_with_transport(
        CursorLoopTransport::new(),
        ConnectionOptions {
            client_info: Implementation::new("test-client", "1.0.0"),
            capabilities: ClientCapabilities::default(),
            handler: Arc::new(NoopClientHandler),
            default_timeout: Duration::from_secs(5),
            protocol: Default::default(),
        },
    )
    .await
    .unwrap();

    let error = session.list_tools().await.unwrap_err();
    std::assert_matches!(error, GuestError::Protocol(_), "got {error:?}");
    assert!(session.tools().await.is_none());

    session.disconnect().await.unwrap();
    session.disconnect().await.unwrap();
    assert!(matches!(
        session.request_value("tools/list", None).await,
        Err(GuestError::Disconnected)
    ));
}

#[tokio::test]
async fn read_resource_with_sends_request_meta_and_read_resource_omits_it() {
    let transport = CursorLoopTransport::new();
    let session = connect_with_transport(
        transport.clone(),
        ConnectionOptions {
            client_info: Implementation::new("test-client", "1.0.0"),
            capabilities: ClientCapabilities::default(),
            handler: Arc::new(NoopClientHandler),
            default_timeout: Duration::from_secs(5),
            protocol: Default::default(),
        },
    )
    .await
    .unwrap();

    session
        .read_resource_with(ReadResourceRequestParams {
            uri: "demo://item/1".into(),
            meta: Some(serde_json::json!({"example.com/trace": "abc"})),
        })
        .await
        .unwrap();
    session.read_resource("demo://item/2").await.unwrap();

    assert_eq!(
        *transport.resource_reads.lock().await,
        vec![
            serde_json::json!({"uri": "demo://item/1", "_meta": {"example.com/trace": "abc"}}),
            serde_json::json!({"uri": "demo://item/2"}),
        ]
    );
    session.disconnect().await.unwrap();
}

/// MOCKED: a scripted server that never acknowledges a listen stream.
#[tokio::test]
async fn a_subscription_that_times_out_is_not_left_to_open_later() {
    use crate::stateless::test_host::Recorder;
    use crate::stateless::test_host::Scripted;
    use crate::stateless::test_host::options;

    let server = Scripted::new(|request| match request.method.as_str() {
        "server/discover" => Some(Ok(Scripted::discovered())),
        _ => None,
    });
    let mut options = options(Recorder::new().0);
    options.default_timeout = Duration::from_millis(400);
    let session = connect_with_transport(server.clone(), options)
        .await
        .unwrap();
    let subscribed = || {
        let stateless = session.inner.shared.stateless.as_ref().unwrap();
        stateless.subscriptions.borrow().len()
    };

    let unanswered = session.subscribe_resource("file:///notes").await;
    std::assert_matches!(unanswered, Err(GuestError::Timeout(_)));
    assert_eq!(subscribed(), 0);

    let caller = session.clone();
    let dropped = tokio::spawn(async move { caller.subscribe_resource("file:///notes").await });
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(subscribed(), 1);
    dropped.abort();
    let _ = dropped.await;
    assert_eq!(subscribed(), 0);
    session.disconnect().await.unwrap();
}

/// MOCKED: a scripted server that never acknowledges a listen stream.
#[tokio::test]
async fn a_uri_two_callers_subscribe_to_stays_until_the_last_gives_up() {
    use crate::stateless::test_host::Recorder;
    use crate::stateless::test_host::Scripted;
    use crate::stateless::test_host::options;

    let server = Scripted::new(|request| match request.method.as_str() {
        "server/discover" => Some(Ok(Scripted::discovered())),
        _ => None,
    });
    let session = connect_with_transport(server.clone(), options(Recorder::new().0))
        .await
        .unwrap();
    let subscribed = || {
        let stateless = session.inner.shared.stateless.as_ref().unwrap();
        stateless.subscriptions.borrow().len()
    };
    let subscribe = || {
        let caller = session.clone();
        tokio::spawn(async move { caller.subscribe_resource("file:///notes").await })
    };

    let (first, second) = (subscribe(), subscribe());
    tokio::time::sleep(Duration::from_millis(50)).await;
    first.abort();
    let _ = first.await;
    assert_eq!(subscribed(), 1);
    second.abort();
    let _ = second.await;
    assert_eq!(subscribed(), 0);
    session.disconnect().await.unwrap();
}

/// MOCKED: a scripted server that never acknowledges a listen stream.
#[tokio::test]
async fn a_stale_subscribe_dropped_late_leaves_a_newer_one_alone() {
    use crate::stateless::test_host::Recorder;
    use crate::stateless::test_host::Scripted;
    use crate::stateless::test_host::options;

    let server = Scripted::new(|request| match request.method.as_str() {
        "server/discover" => Some(Ok(Scripted::discovered())),
        _ => None,
    });
    let mut options = options(Recorder::new().0);
    options.default_timeout = Duration::from_millis(300);
    let session = connect_with_transport(server.clone(), options)
        .await
        .unwrap();
    let subscribed = || {
        let stateless = session.inner.shared.stateless.as_ref().unwrap();
        stateless.subscriptions.borrow().len()
    };
    let subscribe = || {
        let caller = session.clone();
        tokio::spawn(async move { caller.subscribe_resource("file:///notes").await })
    };

    let stale = subscribe();
    tokio::time::sleep(Duration::from_millis(50)).await;
    let _ = session.unsubscribe_resource("file:///notes").await;
    let fresh = subscribe();
    tokio::time::sleep(Duration::from_millis(50)).await;
    stale.abort();
    let _ = stale.await;
    assert_eq!(subscribed(), 1);
    fresh.abort();
    let _ = fresh.await;
    assert_eq!(subscribed(), 0);
    session.disconnect().await.unwrap();
}
