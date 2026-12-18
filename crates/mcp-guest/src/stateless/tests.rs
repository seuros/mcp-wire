//! Against a real mcp-host server on its in-process transport (see
//! `test_host::Pipe`); the last test alone uses no server.

use std::sync::Arc;
use std::time::Duration;

use mcp_host::protocol::types::CacheScope;
use mcp_host::server::ListChanged;
use mcp_wire::protocol::meta::CLIENT_CAPABILITIES_KEY;
use mcp_wire::protocol::meta::CLIENT_INFO_KEY;
use mcp_wire::protocol::meta::PROTOCOL_VERSION_KEY;
use serde_json::Map;
use serde_json::Value;
use serde_json::json;
use tokio::sync::Notify;

use super::test_host::EXTENSION;
use super::test_host::Host;
use super::test_host::Pipe;
use super::test_host::Recorder;
use super::test_host::Scripted;
use super::test_host::Seen;
use super::test_host::TRACE_KEY;
use super::test_host::next;
use super::test_host::options;
use super::test_host::server;
use super::test_host::text;
use super::test_host::until;
use super::*;
use crate::handler::NoopClientHandler;
use crate::protocol::CallToolRequestParams;
use crate::protocol::JsonRpcError;
use crate::protocol::JsonRpcMessage;
use crate::protocol::JsonRpcRequest;
use crate::protocol::JsonRpcResponse;
use crate::runtime::connect_with_transport;
use crate::session::McpSession;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

async fn stateless(pipe: &Arc<Pipe>, handler: Recorder) -> TestResult<McpSession> {
    let session = connect_with_transport(Arc::clone(pipe) as _, options(handler)).await?;
    assert!(session.is_stateless());
    Ok(session)
}

#[tokio::test]
async fn discovers_then_lists_and_calls_without_a_session() -> TestResult {
    let pipe = Pipe::connect(&server(false));
    let session = stateless(&pipe, Recorder::new().0).await?;

    let info = session.server_info();
    assert_eq!(session.protocol_version(), "2026-07-28");
    assert_eq!((info.name(), info.version()), ("test-host", "1.0.0"));
    assert_eq!(info.instructions.as_deref(), Some("be kind"));
    assert_eq!(info.capabilities.tools.unwrap().list_changed, Some(true));

    let tools = session.list_tools().await?;
    assert!(tools.iter().any(|tool| tool.name == "echo"));
    let arguments = serde_json::from_value(json!({"value": "hi"}))?;
    assert_eq!(
        text(session.call_tool("echo", Some(arguments)).await?),
        "hi"
    );
    session.ping().await?;

    let methods = pipe.sent_methods();
    assert_eq!(methods[0], "server/discover");
    assert!(!methods.iter().any(|method| method.contains("initialize")));
    assert!(!methods.iter().any(|method| method == "ping"));
    for method in ["server/discover", "tools/list", "tools/call"] {
        let meta = &pipe.sent(method)[0]["_meta"];
        assert_eq!(meta[PROTOCOL_VERSION_KEY], "2026-07-28", "{method}");
        assert!(
            meta[CLIENT_CAPABILITIES_KEY]["roots"].is_object(),
            "{method}"
        );
        assert_eq!(meta[CLIENT_INFO_KEY]["name"], "test-guest", "{method}");
    }
    session.disconnect().await?;
    Ok(())
}

#[tokio::test]
async fn falls_back_to_initialize_when_discover_is_refused() -> TestResult {
    let pipe = Pipe::connect(&server(true));
    let session = connect_with_transport(pipe.clone(), options(Recorder::new().0)).await?;

    assert!(!session.is_stateless());
    assert_eq!(session.protocol_version(), "2025-11-25");
    assert_eq!(session.server_info().name(), "test-host");
    let arguments = serde_json::from_value(json!({"value": "hi"}))?;
    assert_eq!(
        text(session.call_tool("echo", Some(arguments)).await?),
        "hi"
    );
    session.ping().await?;

    let methods = pipe.sent_methods();
    assert_eq!(
        methods,
        [
            "server/discover",
            "initialize",
            "notifications/initialized",
            "tools/call",
            "ping"
        ]
    );
    assert!(pipe.sent("tools/call")[0].get("_meta").is_none());
    session.disconnect().await?;
    Ok(())
}

#[tokio::test]
async fn sessions_only_initializes_without_probing() -> TestResult {
    let pipe = Pipe::connect(&server(false));
    let mut options = options(Recorder::new().0);
    options.protocol.sessions_only = true;
    let session = connect_with_transport(pipe.clone(), options).await?;

    assert!(!session.is_stateless());
    assert_eq!(session.protocol_version(), "2025-11-25");
    assert_eq!(session.list_tools().await?.len(), 7);
    assert_eq!(
        pipe.sent_methods(),
        ["initialize", "notifications/initialized", "tools/list"]
    );
    session.disconnect().await?;
    Ok(())
}

#[tokio::test]
async fn input_required_is_answered_by_the_handler_and_retried_with_its_state() -> TestResult {
    let pipe = Pipe::connect(&server(false));
    let (handler, mut events) = Recorder::new();
    let session = stateless(&pipe, handler).await?;

    let launched = session.call_tool("launch", None).await?;
    assert_eq!(text(launched), "launched apollo from file:///workspace");
    assert_eq!(
        next(&mut events).await,
        Seen::Elicitation("Codename?".into())
    );
    assert_eq!(next(&mut events).await, Seen::Roots);

    let asked: Vec<Value> = pipe
        .results()
        .into_iter()
        .filter(|result| result["resultType"] == "input_required")
        .collect();
    let calls = pipe.sent("tools/call");
    assert_eq!((asked.len(), calls.len()), (2, 3));
    assert!(calls[0].get("requestState").is_none());
    assert!(calls[0].get("inputResponses").is_none());
    for (asked, retry) in asked.iter().zip(&calls[1..]) {
        assert!(asked["requestState"].is_string());
        assert_eq!(retry["requestState"], asked["requestState"]);
        assert_eq!(retry["name"], "launch");
        let keys = |object: &Value| {
            object
                .as_object()
                .unwrap()
                .keys()
                .cloned()
                .collect::<Vec<_>>()
        };
        assert_eq!(
            keys(&retry["inputResponses"]),
            keys(&asked["inputRequests"])
        );
    }
    assert_eq!(
        calls[1]["inputResponses"]["name"],
        json!({"action": "accept", "content": {"codename": "apollo"}})
    );
    assert_eq!(
        calls[2]["inputResponses"]["roots"]["roots"][0]["uri"],
        "file:///workspace"
    );
    session.disconnect().await?;
    Ok(())
}

#[tokio::test]
async fn a_server_that_asks_forever_fails_the_call() -> TestResult {
    let pipe = Pipe::connect(&server(false));
    let session = stateless(&pipe, Recorder::new().0).await?;

    let refused = session.call_tool("forever", None).await;
    std::assert_matches!(
        refused,
        Err(GuestError::Protocol(message)) if message.contains("more than 64 inputs")
    );
    assert_eq!(pipe.sent("tools/call").len(), MAX_INPUT_ANSWERS + 1);
    session.disconnect().await?;
    Ok(())
}

#[tokio::test]
async fn the_input_round_limit_asks_the_handler_no_more_than_it_allows() -> TestResult {
    let pipe = Pipe::connect(&server(false));
    let (handler, mut events) = Recorder::new();
    let session = stateless(&pipe, handler).await?;

    session.call_tool("forever", None).await.unwrap_err();
    session.disconnect().await?;
    let mut asked = 0;
    while events.try_recv().is_ok() {
        asked += 1;
    }
    assert_eq!(asked, MAX_INPUT_ANSWERS);
    Ok(())
}

#[tokio::test]
async fn a_retry_carries_only_the_latest_request_state() -> TestResult {
    let server = Scripted::new(|request| match request.method.as_str() {
        "server/discover" => Some(Ok(Scripted::discovered())),
        _ => {
            let params = request.params.as_ref()?;
            Some(
                match (params.get("inputResponses"), params.get("requestState")) {
                    (None, _) => Ok(json!({
                        "resultType": "input_required",
                        "inputRequests": {"roots": {"method": "roots/list"}},
                    })),
                    (Some(_), None) => Ok(json!({"resultType": "complete", "content": []})),
                    (Some(_), Some(_)) => Err(JsonRpcError::invalid_params("stale requestState")),
                },
            )
        }
    });
    let session = connect_with_transport(server, options(Recorder::new().0)).await?;
    let resumed = json!({"name": "launch", "requestState": "from-an-earlier-call"});
    let result = session.request_value("tools/call", Some(resumed)).await?;
    assert_eq!(result["resultType"], "complete");
    session.disconnect().await?;
    Ok(())
}

#[tokio::test]
async fn the_input_limit_counts_handler_calls_across_rounds() -> TestResult {
    for (per_round, answered) in [(MAX_INPUT_ANSWERS + 1, 0), (2, MAX_INPUT_ANSWERS)] {
        let server = Scripted::new(move |request| match request.method.as_str() {
            "server/discover" => Some(Ok(Scripted::discovered())),
            _ => {
                let roots = json!({"method": "roots/list"});
                let asks: Map<String, Value> = (0..per_round)
                    .map(|key| (key.to_string(), roots.clone()))
                    .collect();
                Some(Ok(
                    json!({"resultType": "input_required", "inputRequests": asks}),
                ))
            }
        });
        let (handler, mut events) = Recorder::new();
        let session = connect_with_transport(server, options(handler)).await?;

        let refused = session.call_tool("launch", None).await;
        std::assert_matches!(
            refused,
            Err(GuestError::Protocol(message)) if message.contains("more than 64 inputs")
        );
        session.disconnect().await?;
        let mut asked = 0;
        while events.try_recv().is_ok() {
            asked += 1;
        }
        assert_eq!(asked, answered, "{per_round} requests per round");
    }
    Ok(())
}

#[tokio::test]
async fn a_handler_that_cannot_answer_fails_the_call() -> TestResult {
    let pipe = Pipe::connect(&server(false));
    let session = connect_with_transport(pipe.clone(), options(NoopClientHandler)).await?;

    let refused = session.call_tool("launch", None).await;
    std::assert_matches!(
        refused,
        Err(GuestError::Protocol(message))
            if message.contains("`name`") && message.contains("elicitation/create")
    );
    assert_eq!(pipe.sent("tools/call").len(), 1);
    session.disconnect().await?;
    Ok(())
}

#[tokio::test]
async fn dropping_or_timing_out_the_caller_stops_the_loop() -> TestResult {
    let pipe = Pipe::connect(&server(false));
    let entered = Arc::new(Notify::new());
    let session = stateless(&pipe, Recorder::stalled(Arc::clone(&entered)).0).await?;

    let caller = session.clone();
    let call = tokio::spawn(async move { caller.call_tool("forever", None).await });
    entered.notified().await;
    call.abort();
    assert!(call.await.unwrap_err().is_cancelled());

    let params = serde_json::to_value(CallToolRequestParams {
        name: "forever".into(),
        ..CallToolRequestParams::default()
    })?;
    let timed_out = session
        .request_value_with_timeout("tools/call", Some(params), Some(Duration::from_millis(100)))
        .await;
    std::assert_matches!(timed_out, Err(GuestError::Timeout(_)));

    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(pipe.sent("tools/call").len(), 2);
    session.disconnect().await?;
    Ok(())
}

#[tokio::test]
async fn dropping_a_caller_cancels_its_request() -> TestResult {
    let server = server(false);
    let pipe = Pipe::connect(&server);
    let mut options = options(Recorder::new().0);
    options.protocol.listen = false;
    let session = connect_with_transport(pipe.clone(), options).await?;
    let broadcaster = server.broadcaster();

    let caller = session.clone();
    let listening = tokio::spawn(async move {
        let filter = json!({"notifications": {"toolsListChanged": true}});
        caller
            .request_value("subscriptions/listen", Some(filter))
            .await
    });
    until("the stream", || {
        broadcaster.broadcast(ListChanged::Tools) > 0
    })
    .await;
    listening.abort();
    until("the server to stop the request", || {
        broadcaster.broadcast(ListChanged::Tools) == 0
    })
    .await;
    let cancelled = pipe.sent("notifications/cancelled");
    assert_eq!(cancelled.len(), 1);
    assert_eq!(cancelled[0]["_meta"][PROTOCOL_VERSION_KEY], "2026-07-28");
    session.disconnect().await?;
    Ok(())
}

#[tokio::test]
async fn extra_request_meta_reaches_the_server_under_the_clients_keys() -> TestResult {
    let pipe = Pipe::connect(&server(false));
    let mut options = options(Recorder::new().0);
    options.protocol.request_meta = Some(Arc::new(|method| {
        let mut meta = Map::new();
        meta.insert(TRACE_KEY.to_owned(), json!(format!("hook:{method}")));
        meta.insert(PROTOCOL_VERSION_KEY.to_owned(), json!("1999-01-01"));
        Some(meta)
    }));
    let session = connect_with_transport(pipe.clone(), options).await?;
    assert!(session.is_stateless());

    let traced = session.call_tool("trace", None).await?;
    assert_eq!(text(traced), "\"hook:tools/call\"");
    let own = session
        .call_tool_with(CallToolRequestParams {
            name: "trace".into(),
            meta: Some(json!({TRACE_KEY: "per-request"})),
            ..CallToolRequestParams::default()
        })
        .await?;
    assert_eq!(text(own), "\"per-request\"");
    for call in pipe.sent("tools/call") {
        assert_eq!(call["_meta"][PROTOCOL_VERSION_KEY], "2026-07-28");
    }
    session.disconnect().await?;
    Ok(())
}

#[tokio::test]
async fn extra_request_meta_rides_session_requests_too() -> TestResult {
    let pipe = Pipe::connect(&server(true));
    let mut options = options(Recorder::new().0);
    options.protocol.request_meta = Some(Arc::new(|_| {
        serde_json::from_value(json!({TRACE_KEY: "session"})).ok()
    }));
    let session = connect_with_transport(pipe.clone(), options).await?;
    assert!(!session.is_stateless());

    assert_eq!(text(session.call_tool("trace", None).await?), "\"session\"");
    assert_eq!(
        pipe.sent("tools/call")[0]["_meta"],
        json!({TRACE_KEY: "session"})
    );
    session.disconnect().await?;
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn disconnect_cancels_the_listen_stream_before_the_server_drains() -> TestResult {
    let pipe = Pipe::connect(&server(false));
    let session = stateless(&pipe, Recorder::new().0).await?;
    until("the listen stream", || pipe.acknowledged() == 1).await;

    tokio::time::timeout(Duration::from_secs(1), session.disconnect()).await??;
    std::assert_matches!(
        pipe.sent.lock().unwrap().as_slice(),
        [.., JsonRpcMessage::Request(listen), JsonRpcMessage::Notification(cancel)]
            if listen.method == "subscriptions/listen"
                && cancel.method == "notifications/cancelled"
                && cancel.params.as_ref().map(|p| &p["requestId"]) == listen.id.as_ref()
    );
    Ok(())
}

#[tokio::test]
async fn list_changes_arrive_through_a_listen_stream_that_reopens() -> TestResult {
    let server = server(false);
    let pipe = Pipe::connect(&server);
    let (handler, mut events) = Recorder::new();
    let session = stateless(&pipe, handler).await?;
    until("the listen stream", || pipe.acknowledged() == 1).await;
    session.list_tools().await?;
    assert!(session.tools().await.is_some());

    let broadcaster = server.broadcaster();
    assert_eq!(broadcaster.broadcast(ListChanged::Tools), 1);
    assert_eq!(next(&mut events).await, Seen::ToolsListChanged);
    assert!(session.tools().await.is_none());
    let listened = pipe.sent("subscriptions/listen");
    assert_eq!(
        listened[0]["notifications"],
        json!({"toolsListChanged": true, "resourcesListChanged": true})
    );
    assert_eq!(listened[0]["_meta"][PROTOCOL_VERSION_KEY], "2026-07-28");

    server.close_subscriptions();
    until("the stream to reopen", || pipe.acknowledged() == 2).await;
    assert_eq!(broadcaster.broadcast(ListChanged::Tools), 1);
    assert_eq!(next(&mut events).await, Seen::ToolsListChanged);
    session.disconnect().await?;
    Ok(())
}

#[tokio::test]
async fn a_list_cache_lives_only_under_a_listen_stream_and_one_hook_answer() -> TestResult {
    let server = server(false);
    let pipe = Pipe::connect(&server);
    let workspace = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let current = Arc::clone(&workspace);
    let mut options = options(Recorder::new().0);
    options.protocol.request_meta = Some(Arc::new(move |method| {
        let workspace = current.load(std::sync::atomic::Ordering::SeqCst);
        (method == "tools/list")
            .then(|| serde_json::from_value(json!({TRACE_KEY: workspace})).unwrap())
    }));
    let session = connect_with_transport(pipe.clone(), options).await?;
    let listed = || pipe.sent("tools/list").len();

    until("the listen stream", || pipe.acknowledged() == 1).await;
    session.list_tools().await?;
    session.list_tools().await?;
    assert_eq!(listed(), 1);

    workspace.store(1, std::sync::atomic::Ordering::SeqCst);
    session.list_tools().await?;
    assert_eq!(listed(), 2);
    assert_eq!(pipe.sent("tools/list")[1]["_meta"][TRACE_KEY], 1);
    session.list_tools().await?;
    assert_eq!(listed(), 2);

    server.close_subscriptions();
    until("the stream to reopen", || pipe.acknowledged() == 2).await;
    assert!(session.tools().await.is_none());
    session.list_tools().await?;
    assert_eq!(listed(), 3);
    session.disconnect().await?;
    Ok(())
}

#[tokio::test]
async fn lists_are_not_cached_without_a_listen_stream() -> TestResult {
    let pipe = Pipe::connect(&server(false));
    let mut options = options(Recorder::new().0);
    options.protocol.listen = false;
    let session = connect_with_transport(pipe.clone(), options).await?;

    session.list_tools().await?;
    session.list_tools().await?;
    assert_eq!(pipe.sent("tools/list").len(), 2);
    assert!(session.tools().await.is_none());
    session.disconnect().await?;
    Ok(())
}

#[tokio::test]
async fn request_meta_rides_discovery_and_the_listen_stream_which_follows_it() -> TestResult {
    let pipe = Pipe::connect(&server(false));
    let scope = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let current = Arc::clone(&scope);
    let mut options = options(Recorder::new().0);
    options.protocol.request_meta = Some(Arc::new(move |_| {
        let scope = current.load(std::sync::atomic::Ordering::SeqCst);
        serde_json::from_value(json!({TRACE_KEY: scope})).ok()
    }));
    let session = connect_with_transport(pipe.clone(), options).await?;
    assert!(session.is_stateless());
    assert_eq!(pipe.sent("server/discover")[0]["_meta"][TRACE_KEY], 0);
    until("the listen stream", || pipe.acknowledged() == 1).await;
    assert_eq!(pipe.sent("subscriptions/listen")[0]["_meta"][TRACE_KEY], 0);

    scope.store(1, std::sync::atomic::Ordering::SeqCst);
    session.ping().await?;
    until("the stream to follow the hook", || pipe.acknowledged() == 2).await;
    assert_eq!(pipe.sent("subscriptions/listen")[1]["_meta"][TRACE_KEY], 1);
    session.ping().await?;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(pipe.sent("subscriptions/listen").len(), 2);
    session.disconnect().await?;
    Ok(())
}

#[tokio::test]
async fn request_meta_rides_initialize() -> TestResult {
    let pipe = Pipe::connect(&server(true));
    let mut options = options(Recorder::new().0);
    options.protocol.request_meta = Some(Arc::new(|_| {
        serde_json::from_value(json!({TRACE_KEY: "scope"})).ok()
    }));
    let session = connect_with_transport(pipe.clone(), options).await?;
    assert!(!session.is_stateless());
    assert_eq!(
        pipe.sent("initialize")[0]["_meta"],
        json!({TRACE_KEY: "scope"})
    );
    assert_eq!(pipe.sent("initialize")[0]["protocolVersion"], "2025-11-25");
    session.disconnect().await?;
    Ok(())
}

/// MOCKED: the request is injected; mcp-host sends a stateless client none.
#[tokio::test]
async fn a_stateless_connection_refuses_server_requests() -> TestResult {
    let pipe = Pipe::connect(&server(false));
    let (handler, mut events) = Recorder::new();
    let session = stateless(&pipe, handler).await?;

    let asked = JsonRpcRequest::new(json!("unsolicited"), "roots/list", None);
    pipe.inject(JsonRpcMessage::Request(asked)).await;
    until("the refusal", || !pipe.sent_responses().is_empty()).await;
    let refused = &pipe.sent_responses()[0];
    assert_eq!(refused.id, Some(json!("unsolicited")));
    assert_eq!(refused.error.as_ref().map(|error| error.code), Some(-32601));
    assert!(events.try_recv().is_err());
    session.disconnect().await?;
    Ok(())
}

/// MOCKED: a scripted server that asks for roots before it answers discovery.
#[tokio::test]
async fn requests_seen_while_probing_never_reach_the_handler() -> TestResult {
    let server = Scripted::new(|request| match request.method.as_str() {
        "server/discover" => Some(Ok(Scripted::discovered())),
        _ => None,
    });
    let early = JsonRpcRequest::new(json!("early"), "roots/list", None);
    server.inject(JsonRpcMessage::Request(early));
    let (handler, mut events) = Recorder::new();
    let session = connect_with_transport(server.clone(), options(handler)).await?;

    assert!(session.is_stateless());
    let refused = &server.sent_responses()[0];
    assert_eq!(refused.id, Some(json!("early")));
    assert_eq!(refused.error.as_ref().map(|error| error.code), Some(-32601));
    assert!(events.try_recv().is_err());
    session.disconnect().await?;
    Ok(())
}

/// MOCKED: a scripted stateful server that never answers `server/discover`.
#[tokio::test]
async fn a_silent_probe_leaves_the_handshake_most_of_a_short_timeout() -> TestResult {
    let server = Scripted::new(|request| match request.method.as_str() {
        "initialize" => Some(Ok(json!({
            "protocolVersion": "2025-11-25",
            "capabilities": {},
            "serverInfo": {"name": "stateful", "version": "1"},
        }))),
        _ => None,
    });
    let mut options = options(Recorder::new().0);
    options.default_timeout = Duration::from_secs(2);
    let started = tokio::time::Instant::now();
    let session = connect_with_transport(server.clone(), options).await?;

    assert!(!session.is_stateless());
    assert!(started.elapsed() < Duration::from_millis(1500));
    assert_eq!(server.sent("server/discover").len(), 1);
    session.disconnect().await?;
    Ok(())
}

/// MOCKED: a scripted stateless-only server whose first answer comes too late.
#[tokio::test]
async fn a_stateless_only_server_that_misses_the_probe_is_asked_again() -> TestResult {
    let server = Scripted::new(|request| match request.method.as_str() {
        "server/discover" if request.id == Some(json!(0)) => None,
        "server/discover" => Some(Ok(Scripted::discovered())),
        other => Some(Err(JsonRpcError::method_not_found(other.to_owned()))),
    });
    let mut options = options(Recorder::new().0);
    options.default_timeout = Duration::from_secs(2);
    let session = connect_with_transport(server.clone(), options).await?;

    assert!(session.is_stateless());
    assert_eq!(server.sent("initialize").len(), 1);
    assert_eq!(server.sent("server/discover").len(), 2);
    session.disconnect().await?;
    Ok(())
}

/// MOCKED: a scripted server, so the runtime can be held while its queue fills.
#[tokio::test]
async fn a_dropped_callers_cancellation_survives_a_full_command_queue() -> TestResult {
    let server = Scripted::new(|request| match request.method.as_str() {
        "server/discover" => Some(Ok(Scripted::discovered())),
        _ => None,
    });
    let session = connect_with_transport(server.clone(), options(Recorder::new().0)).await?;
    let caller = session.clone();
    let hanging = tokio::spawn(async move { caller.request_value("hang", None).await });
    until("the request", || !server.sent("hang").is_empty()).await;
    let hung = server.sent("hang")[0].id.clone();

    server
        .stall_notifications
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let notifying: Vec<_> = (0..65)
        .map(|_| {
            let session = session.clone();
            tokio::spawn(async move { session.notify_value("notifications/noise", None).await })
        })
        .collect();
    until("the runtime to stall", || {
        !server.sent("notifications/noise").is_empty()
    })
    .await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    hanging.abort();
    assert!(hanging.await.unwrap_err().is_cancelled());

    server
        .stall_notifications
        .store(false, std::sync::atomic::Ordering::SeqCst);
    server.release.notify_one();
    until("the cancellation", || {
        let cancelled = server.sent("notifications/cancelled");
        cancelled.iter().any(|cancelled| {
            cancelled.params.as_ref().map(|params| &params["requestId"]) == hung.as_ref()
        })
    })
    .await;
    for notifying in notifying {
        notifying.abort();
    }
    session.disconnect().await?;
    Ok(())
}

#[tokio::test]
async fn a_resource_subscription_resolves_once_the_server_acknowledged_it() -> TestResult {
    let server = server(false);
    let pipe = Pipe::connect(&server);
    let (handler, mut events) = Recorder::new();
    let session = stateless(&pipe, handler).await?;
    until("the first stream", || pipe.acknowledged() == 1).await;

    session.subscribe_resource("file:///notes").await?;
    let told = server.notify_resource_updated_where("file:///notes", "file:///notes", |_| true);
    assert_eq!(told.map_err(|error| error.to_string())?, 1);
    assert_eq!(
        next(&mut events).await,
        Seen::ResourceUpdated("file:///notes".into())
    );
    assert!(pipe.sent("resources/subscribe").is_empty());
    assert_eq!(
        pipe.sent("subscriptions/listen")[1]["notifications"]["resourceSubscriptions"],
        json!(["file:///notes"])
    );

    session.unsubscribe_resource("file:///notes").await?;
    let told = server.notify_resource_updated_where("file:///notes", "file:///notes", |_| true);
    assert_eq!(told.map_err(|error| error.to_string())?, 0);
    let narrowed = pipe.sent("subscriptions/listen");
    assert!(
        narrowed[2]["notifications"]
            .get("resourceSubscriptions")
            .is_none()
    );
    assert_eq!(pipe.sent("notifications/cancelled").len(), 2);
    session.disconnect().await?;
    Ok(())
}

#[tokio::test]
async fn subscribing_again_holds_one_subscription() -> TestResult {
    let pipe = Pipe::connect(&server(false));
    let session = stateless(&pipe, Recorder::new().0).await?;
    until("the first stream", || pipe.acknowledged() == 1).await;

    for _ in 0..100 {
        session.subscribe_resource("file:///notes").await?;
    }
    let held = |session: &McpSession| {
        let stateless = session.shared().stateless.as_ref().unwrap();
        let subscribed = stateless.subscriptions.borrow();
        subscribed
            .get("file:///notes")
            .map(|interest| (interest.held, interest.pending.len()))
    };
    assert_eq!(held(&session), Some((true, 0)));
    session.unsubscribe_resource("file:///notes").await?;
    assert_eq!(held(&session), None);
    session.disconnect().await?;
    Ok(())
}

#[tokio::test]
async fn a_resource_subscription_fails_when_refused_or_without_a_stream() -> TestResult {
    let pipe = Pipe::connect(
        &Host {
            subscribe: false,
            ..Host::default()
        }
        .build(),
    );
    let session = stateless(&pipe, Recorder::new().0).await?;
    let refused = session.subscribe_resource("file:///notes").await;
    std::assert_matches!(
        refused,
        Err(GuestError::MethodNotSupported(message)) if message.contains("did not grant")
    );
    assert!(
        pipe.sent("subscriptions/listen")
            .iter()
            .any(|listen| listen["notifications"]["resourceSubscriptions"].is_array())
    );
    session.disconnect().await?;

    let pipe = Pipe::connect(&server(false));
    let mut options = options(Recorder::new().0);
    options.protocol.listen = false;
    let session = connect_with_transport(pipe.clone(), options).await?;
    let streamless = session.subscribe_resource("file:///notes").await;
    std::assert_matches!(
        streamless,
        Err(GuestError::MethodNotSupported(message)) if message.contains("no subscription stream")
    );
    session.disconnect().await?;
    Ok(())
}

#[tokio::test]
async fn progress_and_logs_arrive_with_the_request_that_asked() -> TestResult {
    let pipe = Pipe::connect(&server(false));
    let (handler, mut events) = Recorder::new();
    let session = stateless(&pipe, handler).await?;

    session.set_logging_level("info").await?;
    assert!(pipe.sent("logging/setLevel").is_empty());
    let worked = session
        .call_tool_with(CallToolRequestParams {
            name: "work".into(),
            meta: Some(json!({"progressToken": "p-1"})),
            ..CallToolRequestParams::default()
        })
        .await?;
    assert_eq!(text(worked), "worked");
    let mut seen = vec![next(&mut events).await, next(&mut events).await];
    seen.sort_by_key(|seen| matches!(seen, Seen::Log(_)));
    assert_eq!(seen, [Seen::Progress(0.5), Seen::Log(json!("working"))]);
    session.disconnect().await?;
    Ok(())
}

/// No server: mcp-host refuses a caller lacking the capability before it asks.
#[tokio::test]
async fn an_input_request_outside_the_declared_capabilities_is_not_answered() {
    let (handler, mut events) = Recorder::new();
    let stateless = Stateless::new(
        ProtocolVersion::LATEST,
        &ClientCapabilities::default(),
        &Implementation::new("guest", "1"),
        Arc::new(handler),
    )
    .unwrap();

    let asked = [("roots".to_owned(), InputRequest::Roots)].into();
    let refused = stateless.answer("tools/call", asked).await;
    std::assert_matches!(
        refused,
        Err(GuestError::Protocol(message)) if message.contains("capability not declared")
    );
    assert!(events.try_recv().is_err());
}

/// No server: mcp-host builds no request whose mode contradicts its fields.
#[tokio::test]
async fn an_input_request_is_admitted_as_what_the_handler_would_receive() {
    let (handler, mut events) = Recorder::new();
    let mut capabilities = options(NoopClientHandler).capabilities;
    capabilities.sampling = Some(crate::protocol::SamplingCapability::default());
    let stateless = Stateless::new(
        ProtocolVersion::LATEST,
        &capabilities,
        &Implementation::new("guest", "1"),
        Arc::new(handler),
    )
    .unwrap();

    let disguised = InputRequest::Elicitation(json!({
        "mode": "form",
        "message": "Sign in",
        "elicitationId": "e-1",
        "url": "https://example.test/login",
    }));
    let refused = stateless
        .answer("tools/call", [("login".to_owned(), disguised)].into())
        .await;
    std::assert_matches!(
        refused,
        Err(GuestError::Protocol(message)) if message.contains("mode does not match")
    );

    assert!(events.try_recv().is_err());

    let plain: InputRequest = serde_json::from_value(json!({
        "method": "sampling/createMessage",
        "params": {
            "messages": [{"role": "user", "content": {"type": "text", "text": "hi"}}],
            "maxTokens": 8,
        },
    }))
    .unwrap();
    let _ = stateless
        .answer("tools/call", [("sample".to_owned(), plain)].into())
        .await;
    assert_eq!(events.try_recv().ok(), Some(Seen::Sampling));
}

#[test]
fn stamp_lets_the_request_beat_the_hook_and_the_client_beat_both() {
    let own: Map<String, Value> = serde_json::from_value(json!({"a": "own"})).unwrap();
    let extra = serde_json::from_value(json!({"a": "hook", "b": "hook", "c": "hook"})).ok();
    let params = json!({"name": "x", "_meta": {"a": "request", "b": "request"}});
    assert_eq!(
        stamp(Some(params), extra, own),
        Some(json!({"name": "x", "_meta": {"a": "own", "b": "request", "c": "hook"}}))
    );
    assert_eq!(stamp(None, None, Map::new()), None);
    assert_eq!(stamp(Some(json!([1])), None, Map::new()), Some(json!([1])));
}

#[test]
fn a_stateless_connection_declares_no_tasks() {
    let mut capabilities = options(NoopClientHandler).capabilities;
    capabilities.tasks = Some(crate::protocol::TasksCapability::default());
    capabilities.extensions = serde_json::from_value(json!({
        TASKS_EXTENSION_ID: {},
        "com.example/kept": {},
    }))
    .unwrap();
    let stateless = Stateless::new(
        ProtocolVersion::LATEST,
        &capabilities,
        &Implementation::new("guest", "1"),
        Arc::new(NoopClientHandler),
    )
    .unwrap();

    let declared = &stateless.meta()[CLIENT_CAPABILITIES_KEY];
    assert!(declared.get("tasks").is_none());
    assert_eq!(declared["extensions"], json!({"com.example/kept": {}}));
    assert!(declared["roots"].is_object());
}

#[tokio::test]
async fn an_extension_request_is_answered_by_the_custom_handler_on_both_protocols() -> TestResult {
    for sessions_only in [false, true] {
        let pipe = Pipe::connect(&server(false));
        let (handler, mut events) = Recorder::new();
        let mut options = options(handler);
        options.protocol.sessions_only = sessions_only;
        let session = connect_with_transport(pipe.clone(), options).await?;
        assert_eq!(session.is_stateless(), !sessions_only);

        let consulted = session.call_tool("consult", None).await?;
        assert_eq!(text(consulted), "\"go for \\\"orbit\\\"\"");
        assert_eq!(
            next(&mut events).await,
            Seen::Custom("com.example/consult".into())
        );
        session.disconnect().await?;
    }
    Ok(())
}

#[tokio::test]
async fn an_undeclared_extension_request_fails_the_call() -> TestResult {
    let (handler, mut events) = Recorder::new();
    let mut capabilities = options(NoopClientHandler).capabilities;
    capabilities.extensions = Some([("com.example/other".to_owned(), json!({}))].into());
    let stateless = Stateless::new(
        ProtocolVersion::LATEST,
        &capabilities,
        &Implementation::new("guest", "1"),
        Arc::new(handler),
    )?;
    let ask = |method: &str| -> InputRequest {
        serde_json::from_value(json!({"method": method, "params": {"topic": "orbit"}})).unwrap()
    };

    let refusals = [
        ("com.example/consult", "capability not declared"),
        ("com.example/otherwise", "capability not declared"),
        ("tools/list", "method not supported: tools/list"),
    ];
    for (asked, reason) in refusals {
        let refused = stateless
            .answer("tools/call", [("k".to_owned(), ask(asked))].into())
            .await;
        std::assert_matches!(
            refused,
            Err(GuestError::Protocol(message)) if message.contains(reason)
        );
    }
    assert!(events.try_recv().is_err());
    let answered = stateless
        .answer(
            "tools/call",
            [("k".to_owned(), ask("com.example/other/deep"))].into(),
        )
        .await?;
    assert_eq!(answered["k"]["verdict"], "go for \"orbit\"");
    assert!(EXTENSION.starts_with("com.example"));
    Ok(())
}

/// MOCKED: a scripted server, so the runtime can be held while a request waits in its queue.
#[tokio::test]
async fn a_cancellation_never_loses_to_its_queued_request() -> TestResult {
    let server = Scripted::new(|request| match request.method.as_str() {
        "server/discover" => Some(Ok(Scripted::discovered())),
        _ => None,
    });
    let session = connect_with_transport(server.clone(), options(Recorder::new().0)).await?;
    for round in 0..16 {
        let noise = format!("notifications/noise-{round}");
        server
            .stall_notifications
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let notifier = session.clone();
        let stalled = noise.clone();
        let notifying = tokio::spawn(async move { notifier.notify_value(stalled, None).await });
        until("the runtime to stall", || !server.sent(&noise).is_empty()).await;

        let caller = session.clone();
        let method = format!("hang-{round}");
        let queued = method.clone();
        let hanging = tokio::spawn(async move { caller.request_value(queued, None).await });
        tokio::time::sleep(Duration::from_millis(5)).await;
        hanging.abort();
        assert!(hanging.await.unwrap_err().is_cancelled());

        server
            .stall_notifications
            .store(false, std::sync::atomic::Ordering::SeqCst);
        server.release.notify_one();
        notifying.await??;
        session.notify_value("notifications/settled", None).await?;
        assert!(server.sent(&method).is_empty(), "round {round}");
    }
    session.disconnect().await?;
    Ok(())
}

/// MOCKED: a scripted peer that asks for roots while the protocol is undecided.
#[tokio::test]
async fn requests_seen_once_initialize_is_sent_take_the_stateful_path() -> TestResult {
    let server = Arc::new(std::sync::OnceLock::<Arc<Scripted>>::new());
    let peer = Arc::clone(&server);
    let scripted = Scripted::new(move |request| match request.method.as_str() {
        "server/discover" if request.id == Some(json!(0)) => None,
        "server/discover" => Some(Ok(Scripted::discovered())),
        other => {
            let late = JsonRpcRequest::new(json!("late"), "roots/list", None);
            peer.get().unwrap().inject(JsonRpcMessage::Request(late));
            Some(Err(JsonRpcError::method_not_found(other.to_owned())))
        }
    });
    let _ = server.set(Arc::clone(&scripted));
    let early = JsonRpcRequest::new(json!("early"), "roots/list", None);
    scripted.inject(JsonRpcMessage::Request(early));
    let (handler, mut events) = Recorder::new();
    let mut options = options(handler);
    options.default_timeout = Duration::from_secs(2);
    let session = connect_with_transport(scripted.clone(), options).await?;

    assert!(session.is_stateless());
    assert_eq!(next(&mut events).await, Seen::Roots);
    assert_eq!(next(&mut events).await, Seen::Roots);
    until("both answers", || scripted.sent_responses().len() == 2).await;
    let mut answered: Vec<_> = scripted
        .sent_responses()
        .into_iter()
        .map(|response| (response.id, response.error.map(|error| error.code)))
        .collect();
    answered.sort_by_key(|(id, _)| id.as_ref().map(Value::to_string));
    assert_eq!(
        answered,
        [(Some(json!("early")), None), (Some(json!("late")), None)]
    );
    session.disconnect().await?;
    Ok(())
}

#[tokio::test]
async fn one_hook_answer_serves_a_whole_operation() -> TestResult {
    let server = server(false);
    let pipe = Pipe::connect(&server);
    let asked = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter = Arc::clone(&asked);
    let mut options = options(Recorder::new().0);
    options.protocol.request_meta = Some(Arc::new(move |method| {
        if !["tools/list", "tools/call"].contains(&method) {
            return None;
        }
        let nth = counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        serde_json::from_value(json!({TRACE_KEY: nth})).ok()
    }));
    let session = connect_with_transport(pipe.clone(), options).await?;
    until("the listen stream", || pipe.acknowledged() == 1).await;

    session.list_tools().await?;
    session.list_tools().await?;
    let listed: Vec<Value> = pipe
        .sent("tools/list")
        .iter()
        .map(|list| list["_meta"][TRACE_KEY].clone())
        .collect();
    assert_eq!(listed, [json!(0), json!(1)]);

    session.call_tool("launch", None).await?;
    let called: Vec<Value> = pipe
        .sent("tools/call")
        .iter()
        .map(|call| call["_meta"][TRACE_KEY].clone())
        .collect();
    assert_eq!(called, [json!(2), json!(2), json!(2)]);
    session.disconnect().await?;
    Ok(())
}

/// MOCKED: a scripted server that pages its tools.
#[tokio::test]
async fn one_hook_answer_serves_every_page_of_a_list() -> TestResult {
    let server = Scripted::new(|request| match request.method.as_str() {
        "server/discover" => Some(Ok(Scripted::discovered())),
        "tools/list" => {
            let params = request.params.clone().unwrap_or_default();
            let tool = |name: &str| json!({"name": name, "inputSchema": {"type": "object"}});
            Some(Ok(if params["cursor"].is_null() {
                json!({"tools": [tool("a")], "nextCursor": "2", "resultType": "complete"})
            } else {
                json!({"tools": [tool("b")], "resultType": "complete"})
            }))
        }
        _ => None,
    });
    let asked = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter = Arc::clone(&asked);
    let mut options = options(Recorder::new().0);
    options.protocol.request_meta = Some(Arc::new(move |_| {
        let nth = counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        serde_json::from_value(json!({TRACE_KEY: nth})).ok()
    }));
    let session = connect_with_transport(server.clone(), options).await?;

    assert_eq!(session.list_tools().await?.len(), 2);
    let pages = server.sent("tools/list");
    let trace = |page: &JsonRpcRequest| page.params.as_ref().unwrap()["_meta"][TRACE_KEY].clone();
    assert_eq!(pages.len(), 2);
    assert_eq!(trace(&pages[0]), trace(&pages[1]));
    session.disconnect().await?;
    Ok(())
}

/// MOCKED: a scripted server whose resource listing carries a view policy.
#[tokio::test]
async fn a_view_gets_no_listing_policy_when_lists_are_not_cached() -> TestResult {
    const VIEW: &str = "ui://example/view";
    let server = Scripted::new(|request| match request.method.as_str() {
        "server/discover" => Some(Ok(Scripted::discovered())),
        "resources/list" => Some(Ok(json!({
            "resultType": "complete",
            "ttlMs": 60_000,
            "cacheScope": "public",
            "resources": [{
                "uri": VIEW,
                "name": "view",
                "mimeType": "text/html;profile=mcp-app",
                "_meta": {"ui": {"prefersBorder": true, "permissions": {"camera": {}}}},
            }],
        }))),
        "resources/read" => Some(Ok(json!({
            "resultType": "complete",
            "contents": [
                mcp_wire::content::resource::ResourceContent::mcp_app(VIEW, "<p>hi</p>").to_value()
            ],
        }))),
        _ => None,
    });
    let session = connect_with_transport(server.clone(), options(Recorder::new().0)).await?;
    assert_eq!(session.list_ui_resources().await?.len(), 1);

    let view = session.read_ui_resource(VIEW).await?;
    assert_eq!(view.ui, crate::protocol::UiResourceMeta::default());
    session.disconnect().await?;
    Ok(())
}

#[tokio::test]
async fn a_cached_list_is_not_served_once_the_listen_scope_changed() -> TestResult {
    let pipe = Pipe::connect(&server(false));
    let scope = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let current = Arc::clone(&scope);
    let mut options = options(Recorder::new().0);
    options.protocol.request_meta = Some(Arc::new(move |method| {
        let scope = current.load(std::sync::atomic::Ordering::SeqCst);
        (method == "subscriptions/listen")
            .then(|| serde_json::from_value(json!({TRACE_KEY: scope})).unwrap())
    }));
    let session = connect_with_transport(pipe.clone(), options).await?;
    until("the listen stream", || pipe.acknowledged() == 1).await;
    session.list_tools().await?;
    session.list_tools().await?;
    assert_eq!(pipe.sent("tools/list").len(), 1);

    scope.store(1, std::sync::atomic::Ordering::SeqCst);
    session.list_tools().await?;
    assert_eq!(pipe.sent("tools/list").len(), 2);
    until("the stream to follow", || pipe.acknowledged() == 2).await;
    assert_eq!(pipe.sent("subscriptions/listen")[1]["_meta"][TRACE_KEY], 1);
    session.disconnect().await?;
    Ok(())
}

#[tokio::test]
async fn a_list_is_cached_no_longer_than_its_ttl() -> TestResult {
    let cases = [
        (0, CacheScope::Public, 2),
        (150, CacheScope::Private, 2),
        (150, CacheScope::Public, 1),
    ];
    for (ttl_ms, cache_scope, expected) in cases {
        let host = Host {
            ttl_ms,
            cache_scope,
            ..Host::default()
        };
        let pipe = Pipe::connect(&host.build());
        let session = stateless(&pipe, Recorder::new().0).await?;
        until("the listen stream", || pipe.acknowledged() == 1).await;
        session.list_tools().await?;
        session.list_tools().await?;
        assert_eq!(pipe.sent("tools/list").len(), expected, "ttl {ttl_ms}");
        if expected == 1 {
            tokio::time::sleep(Duration::from_millis(200)).await;
            assert!(session.tools().await.is_none());
            session.list_tools().await?;
            assert_eq!(pipe.sent("tools/list").len(), expected + 1);
        }
        session.disconnect().await?;
    }
    Ok(())
}

/// MOCKED: a scripted server that marks a list as needing input.
#[tokio::test]
async fn only_calls_gets_and_reads_may_ask_for_input() -> TestResult {
    let server = Scripted::new(|request| match request.method.as_str() {
        "server/discover" => Some(Ok(Scripted::discovered())),
        "tools/list" => Some(Ok(json!({
            "resultType": "input_required",
            "inputRequests": {"roots": {"method": "roots/list"}},
            "requestState": "s",
        }))),
        _ => None,
    });
    let (handler, mut events) = Recorder::new();
    let session = connect_with_transport(server.clone(), options(handler)).await?;

    let refused = session.request_value("tools/list", None).await;
    std::assert_matches!(
        refused,
        Err(GuestError::Protocol(message)) if message.contains("cannot ask for input")
    );
    assert!(events.try_recv().is_err());
    assert_eq!(server.sent("tools/list").len(), 1);
    session.disconnect().await?;
    Ok(())
}

/// MOCKED: a scripted server whose discovery result carries a malformed `_meta`.
#[tokio::test]
async fn a_malformed_discovery_meta_is_no_panic() -> TestResult {
    let server = Scripted::new(|request| match request.method.as_str() {
        "server/discover" => {
            let mut discovered = Scripted::discovered();
            discovered["_meta"] = json!("bad");
            Some(Ok(discovered))
        }
        _ => None,
    });
    let session = connect_with_transport(server.clone(), options(Recorder::new().0)).await?;
    assert!(session.is_stateless());
    assert_eq!(session.server_info().name(), "");
    session.disconnect().await?;
    Ok(())
}

/// No server: mcp-host refuses to register these tools, so only a schema shows the rule.
#[test]
fn only_annotations_mcp_host_accepts_make_a_tool_mirrorable() {
    let annotated = |property: Value| json!({"type": "object", "properties": {"a": property}});
    let header = json!({"type": "string", "x-mcp-header": "A"});
    let invalid = [
        annotated(json!({"type": "number", "x-mcp-header": "A"})),
        annotated(json!({"x-mcp-header": "A"})),
        annotated(json!({"type": ["string", "number"], "x-mcp-header": "A"})),
        annotated(json!({"type": "string", "x-mcp-header": "Not a token"})),
        json!({"type": "object", "x-mcp-header": "A"}),
        annotated(json!({"type": "array", "items": header})),
        annotated(json!({"type": "array", "prefixItems": [header]})),
        json!({"type": "object", "$defs": {"d": header}}),
        json!({"type": "object", "definitions": {"d": header}}),
        json!({"type": "object", "additionalProperties": header}),
        json!({"type": "object", "patternProperties": {"^a": header}}),
        json!({"type": "object", "anyOf": [{"properties": {"a": header}}]}),
        annotated(json!({"type": "string", "contentSchema": header})),
        json!({"type": "object", "$defs": {"d": {"properties": {"a": header}}}}),
        json!({"type": "object", "properties": {
            "a": {"type": "string", "x-mcp-header": "Zone"},
            "b": {"type": "boolean", "x-mcp-header": "zone"},
        }}),
    ];
    for schema in invalid {
        assert!(crate::stateless::annotated(&schema).is_none(), "{schema}");
    }

    let valid = json!({"type": "object", "properties": {
        "a": {"type": "integer", "x-mcp-header": "A"},
        "b": {"type": ["boolean", "null"], "x-mcp-header": "B"},
        "c": {"type": "object", "properties": {"d": {"type": "string", "x-mcp-header": "D"}}},
        "e": {"type": "string", "examples": [header], "default": {"x-mcp-header": "E"}},
        "f": {"const": {"x-mcp-header": "F"}, "enum": [{"x-mcp-header": "F"}]},
    }});
    let found = crate::stateless::annotated(&valid).map(|found| {
        found
            .into_iter()
            .map(|(name, path)| (name, path.join("/")))
            .collect::<Vec<_>>()
    });
    let pair = |name: &str, path: &str| (name.to_owned(), path.to_owned());
    assert_eq!(
        found,
        Some(vec![pair("A", "a"), pair("B", "b"), pair("D", "c/d")])
    );
}

/// MOCKED: a scripted server, so the runtime can be held while listen commands queue.
#[tokio::test]
async fn a_listen_stream_replaced_while_queued_is_never_opened() -> TestResult {
    let server = Scripted::new(|request| match request.method.as_str() {
        "server/discover" => Some(Ok(Scripted::discovered())),
        _ => None,
    });
    let session = connect_with_transport(server.clone(), options(Recorder::new().0)).await?;
    let stateless = session.shared().stateless.as_ref().unwrap();
    let asking = |uri: &'static str| {
        move || {
            let state = stateless.listening.borrow();
            let asked = &state.asked.resource_subscriptions;
            state.request.is_some() && asked.iter().any(|asked| asked == uri)
        }
    };

    server
        .stall_notifications
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let notifier = session.clone();
    let stalled =
        tokio::spawn(async move { notifier.notify_value("notifications/hold", None).await });
    until("the runtime to stall", || {
        !server.sent("notifications/hold").is_empty()
    })
    .await;
    let subscribe = |uri: &'static str| {
        let session = session.clone();
        tokio::spawn(async move { session.subscribe_resource(uri).await })
    };
    let first = subscribe("file:///a");
    until("the first stream", asking("file:///a")).await;
    let queued = stateless.listening.borrow().request.clone();
    let second = subscribe("file:///b");
    until("its replacement", || {
        asking("file:///b")() && stateless.listening.borrow().request != queued
    })
    .await;

    server
        .stall_notifications
        .store(false, std::sync::atomic::Ordering::SeqCst);
    server.release.notify_one();
    stalled.await??;
    session.notify_value("notifications/settled", None).await?;
    let listens = server.sent("subscriptions/listen");
    assert_eq!(listens.len(), 1, "{listens:?}");
    first.abort();
    second.abort();
    session.disconnect().await?;
    Ok(())
}

/// MOCKED: a scripted stateful peer that asks for roots while the protocol is undecided.
#[tokio::test]
async fn requests_held_for_a_stateful_connection_meet_its_declared_capabilities() -> TestResult {
    let scripted = Scripted::new(|request| match request.method.as_str() {
        "initialize" => Some(Ok(json!({
            "protocolVersion": "2025-11-25",
            "capabilities": {},
            "serverInfo": {"name": "stateful", "version": "1"},
        }))),
        _ => None,
    });
    scripted.inject(JsonRpcMessage::Request(JsonRpcRequest::new(
        json!("held"),
        "roots/list",
        None,
    )));
    let (handler, mut events) = Recorder::new();
    let mut options = options(handler);
    options.capabilities.roots = None;
    options.default_timeout = Duration::from_secs(2);
    let session = connect_with_transport(scripted.clone(), options).await?;
    assert!(!session.is_stateless());

    scripted.inject(JsonRpcMessage::Request(JsonRpcRequest::new(
        json!("live"),
        "roots/list",
        None,
    )));
    until("both answers", || scripted.sent_responses().len() == 2).await;
    assert!(events.try_recv().is_err());
    let codes: Vec<_> = scripted
        .sent_responses()
        .into_iter()
        .map(|response| (response.id, response.error.map(|error| error.code)))
        .collect();
    assert_eq!(
        codes,
        [
            (Some(json!("held")), Some(-32601)),
            (Some(json!("live")), Some(-32601))
        ]
    );
    session.disconnect().await?;
    Ok(())
}

/// MOCKED: a stateful peer that ignores the probe and pings before it initializes.
#[tokio::test]
async fn a_ping_during_negotiation_is_answered_at_once() -> TestResult {
    struct PingFirst(crate::transport::test_support::Inbox);
    impl crate::transport::MessageTransport for PingFirst {
        fn send<'a>(
            &'a self,
            message: JsonRpcMessage,
        ) -> crate::transport::TransportFuture<'a, ()> {
            match message {
                JsonRpcMessage::Request(request) if request.method == "initialize" => {
                    self.0.push(JsonRpcMessage::Request(JsonRpcRequest::new(
                        json!("ping-1"),
                        "ping",
                        None,
                    )));
                }
                JsonRpcMessage::Response(pong) if pong.id == Some(json!("ping-1")) => {
                    self.0.answer(
                        json!(1),
                        json!({
                            "protocolVersion": "2025-11-25",
                            "capabilities": {},
                            "serverInfo": {"name": "pinging", "version": "1"},
                        }),
                    );
                }
                _ => {}
            }
            crate::transport::test_support::closed()
        }
        fn recv<'a>(&'a self) -> crate::transport::TransportFuture<'a, JsonRpcMessage> {
            self.0.recv()
        }
        fn shutdown<'a>(&'a self) -> crate::transport::TransportFuture<'a, ()> {
            crate::transport::test_support::closed()
        }
    }
    let mut options = options(Recorder::new().0);
    options.default_timeout = Duration::from_secs(2);
    let transport = Arc::new(PingFirst(crate::transport::test_support::Inbox::new()));
    let session = connect_with_transport(transport, options).await?;
    assert!(!session.is_stateless());
    assert_eq!(session.server_info().name(), "pinging");
    session.disconnect().await?;
    Ok(())
}

/// MOCKED: a scripted stateful peer that asks the client for its tasks.
#[tokio::test]
async fn standard_task_requests_are_answered_only_as_declared() -> TestResult {
    for listing in [false, true] {
        let scripted = Scripted::new(|request| match request.method.as_str() {
            "initialize" => Some(Ok(json!({
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "serverInfo": {"name": "stateful", "version": "1"},
            }))),
            _ => None,
        });
        let (handler, mut events) = Recorder::new();
        let mut options = options(handler);
        options.protocol.sessions_only = true;
        options.capabilities.tasks = listing.then(|| crate::protocol::TasksCapability {
            list: Some(crate::protocol::EmptyObject::default()),
            ..crate::protocol::TasksCapability::default()
        });
        let session = connect_with_transport(scripted.clone(), options).await?;
        for method in ["tasks/list", "tasks/cancel", "tools/list"] {
            scripted.inject(JsonRpcMessage::Request(JsonRpcRequest::new(
                json!(method),
                method,
                Some(json!({})),
            )));
        }
        until("three answers", || scripted.sent_responses().len() == 3).await;
        let refused: Vec<_> = scripted
            .sent_responses()
            .into_iter()
            .filter(|response| {
                response
                    .error
                    .as_ref()
                    .is_some_and(|error| error.code == -32601)
            })
            .map(|response| response.id)
            .collect();
        let mut expected = vec![Some(json!("tasks/cancel")), Some(json!("tools/list"))];
        if !listing {
            expected.insert(0, Some(json!("tasks/list")));
        }
        assert_eq!(refused, expected, "listing {listing}");
        let told = events.try_recv().ok();
        assert_eq!(told, listing.then(|| Seen::Custom("tasks/list".into())));
        session.disconnect().await?;
    }
    Ok(())
}

/// No server: the admission rule alone, as a peer would exercise it.
#[test]
fn undeclared_task_augmentation_is_ignored_and_the_request_handled_synchronously() {
    use crate::runtime::ClientRequest;
    use crate::runtime::admitted;

    let declared = |tasks: Value| -> mcp_wire::protocol::capabilities::ClientCapabilities {
        serde_json::from_value(json!({
            "sampling": {},
            "elicitation": {"form": {}},
            "tasks": tasks,
        }))
        .unwrap()
    };
    let sampling = json!({
        "messages": [{"role": "user", "content": {"type": "text", "text": "hi"}}],
        "maxTokens": 8,
        "task": {"ttl": 1000},
    });
    let form = json!({
        "mode": "form",
        "message": "Name?",
        "requestedSchema": {"type": "object", "properties": {}},
        "task": {"ttl": 1000},
    });

    let undeclared = declared(Value::Null);
    let request = admitted(
        &undeclared,
        "sampling/createMessage",
        Some(sampling.clone()),
        false,
    );
    std::assert_matches!(request, Ok(ClientRequest::Sampling(params)) if params.task.is_none());
    let request = admitted(&undeclared, "elicitation/create", Some(form), false);
    std::assert_matches!(
        request,
        Ok(ClientRequest::Elicitation(crate::protocol::CreateElicitationRequest::Form(form)))
            if form.task.is_none()
    );

    let tasking = declared(json!({"requests": {"sampling": {"createMessage": {}}}}));
    let request = admitted(&tasking, "sampling/createMessage", Some(sampling), false);
    std::assert_matches!(request, Ok(ClientRequest::Sampling(params)) if params.task.is_some());
}

#[tokio::test]
async fn a_subscription_settles_under_a_hook_that_answers_differently_each_time() -> TestResult {
    let pipe = Pipe::connect(&server(false));
    let traces = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let mut options = options(Recorder::new().0);
    options.default_timeout = Duration::from_secs(1);
    options.protocol.request_meta = Some(Arc::new(move |_| {
        let trace = traces.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        serde_json::from_value(json!({TRACE_KEY: trace})).ok()
    }));
    let session = connect_with_transport(pipe.clone(), options).await?;

    session.subscribe_resource("file:///notes").await?;
    session.disconnect().await?;
    Ok(())
}

/// MOCKED: a scripted peer that cancels with the id of the client's own pending request.
#[tokio::test]
async fn a_server_cancellation_never_cancels_the_clients_own_request() -> TestResult {
    for sessions_only in [false, true] {
        let scripted = Scripted::new(|request| match request.method.as_str() {
            "server/discover" => Some(Ok(Scripted::discovered())),
            "initialize" => Some(Ok(json!({
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "serverInfo": {"name": "stateful", "version": "1"},
            }))),
            _ => None,
        });
        let mut options = options(Recorder::new().0);
        options.protocol.sessions_only = sessions_only;
        let session = connect_with_transport(scripted.clone(), options).await?;
        let caller = session.clone();
        let hanging = tokio::spawn(async move {
            caller
                .request_value_with_timeout("hang", None, Some(Duration::from_millis(300)))
                .await
        });
        until("the request", || !scripted.sent("hang").is_empty()).await;
        let id = scripted.sent("hang")[0].id.clone();
        scripted.inject(JsonRpcMessage::Notification(JsonRpcRequest::notification(
            "notifications/cancelled",
            Some(json!({"requestId": id})),
        )));
        std::assert_matches!(
            hanging.await?,
            Err(GuestError::Timeout(_)),
            "sessions only {sessions_only}"
        );
        session.disconnect().await?;
    }
    Ok(())
}

/// MOCKED: a stateful peer that ignores the probe and asks for roots before it initializes.
#[tokio::test]
async fn a_request_while_initializing_is_answered_at_once() -> TestResult {
    struct RootsFirst(crate::transport::test_support::Inbox);
    impl crate::transport::MessageTransport for RootsFirst {
        fn send<'a>(
            &'a self,
            message: JsonRpcMessage,
        ) -> crate::transport::TransportFuture<'a, ()> {
            match message {
                JsonRpcMessage::Request(request) if request.method == "initialize" => {
                    self.0.push(JsonRpcMessage::Request(JsonRpcRequest::new(
                        json!("roots-1"),
                        "roots/list",
                        None,
                    )));
                }
                JsonRpcMessage::Response(roots) if roots.id == Some(json!("roots-1")) => {
                    self.0.answer(
                        json!(1),
                        json!({
                            "protocolVersion": "2025-11-25",
                            "capabilities": {},
                            "serverInfo": {"name": "rooted", "version": "1"},
                        }),
                    );
                }
                _ => {}
            }
            crate::transport::test_support::closed()
        }
        fn recv<'a>(&'a self) -> crate::transport::TransportFuture<'a, JsonRpcMessage> {
            self.0.recv()
        }
        fn shutdown<'a>(&'a self) -> crate::transport::TransportFuture<'a, ()> {
            crate::transport::test_support::closed()
        }
    }
    let (handler, mut events) = Recorder::new();
    let mut options = options(handler);
    options.default_timeout = Duration::from_secs(2);
    let transport = Arc::new(RootsFirst(crate::transport::test_support::Inbox::new()));
    let session = connect_with_transport(transport, options).await?;
    assert_eq!(session.server_info().name(), "rooted");
    assert_eq!(events.try_recv().ok(), Some(Seen::Roots));
    session.disconnect().await?;
    Ok(())
}

#[tokio::test]
async fn a_subscription_after_the_listen_scope_changed_settles_on_the_new_stream() -> TestResult {
    let pipe = Pipe::connect(&server(false));
    let workspace = Arc::new(std::sync::Mutex::new("A"));
    let current = Arc::clone(&workspace);
    let mut options = options(Recorder::new().0);
    options.protocol.request_meta = Some(Arc::new(move |method| {
        (method == "subscriptions/listen")
            .then(|| serde_json::from_value(json!({TRACE_KEY: *current.lock().unwrap()})).ok())
            .flatten()
    }));
    let session = connect_with_transport(pipe.clone(), options).await?;
    session.subscribe_resource("file:///notes").await?;

    *workspace.lock().unwrap() = "B";
    session.subscribe_resource("file:///notes").await?;
    let stateless = session.shared().stateless.as_ref().unwrap();
    let settled = stateless.listening.borrow().meta.clone();
    assert_eq!(
        settled,
        serde_json::from_value(json!({TRACE_KEY: "B"})).ok()
    );
    session.disconnect().await?;
    Ok(())
}

/// MOCKED: a stateful peer that asks for roots during the probe and needs them to initialize.
#[tokio::test]
async fn requests_held_during_the_probe_are_released_once_initialize_is_sent() -> TestResult {
    struct RootsDuringProbe(crate::transport::test_support::Inbox);
    impl crate::transport::MessageTransport for RootsDuringProbe {
        fn send<'a>(
            &'a self,
            message: JsonRpcMessage,
        ) -> crate::transport::TransportFuture<'a, ()> {
            if let JsonRpcMessage::Response(roots) = &message
                && roots.id == Some(json!("roots-1"))
            {
                self.0.answer(
                    json!(1),
                    json!({
                        "protocolVersion": "2025-11-25",
                        "capabilities": {},
                        "serverInfo": {"name": "rooted", "version": "1"},
                    }),
                );
            }
            crate::transport::test_support::closed()
        }
        fn recv<'a>(&'a self) -> crate::transport::TransportFuture<'a, JsonRpcMessage> {
            self.0.recv()
        }
        fn shutdown<'a>(&'a self) -> crate::transport::TransportFuture<'a, ()> {
            crate::transport::test_support::closed()
        }
    }
    let inbox = crate::transport::test_support::Inbox::new();
    inbox.push(JsonRpcMessage::Request(JsonRpcRequest::new(
        json!("roots-1"),
        "roots/list",
        None,
    )));
    let mut options = options(Recorder::new().0);
    options.default_timeout = Duration::from_secs(2);
    let session = connect_with_transport(Arc::new(RootsDuringProbe(inbox)), options).await?;
    assert_eq!(session.server_info().name(), "rooted");
    session.disconnect().await?;
    Ok(())
}

/// MOCKED: a scripted stateful peer that withdraws the request it asked during the probe.
#[tokio::test]
async fn a_held_request_its_server_cancelled_is_never_answered() -> TestResult {
    let scripted = Scripted::new(|request| match request.method.as_str() {
        "initialize" => Some(Ok(json!({
            "protocolVersion": "2025-11-25",
            "capabilities": {},
            "serverInfo": {"name": "stateful", "version": "1"},
        }))),
        _ => None,
    });
    scripted.inject(JsonRpcMessage::Request(JsonRpcRequest::new(
        json!("withdrawn"),
        "roots/list",
        None,
    )));
    scripted.inject(JsonRpcMessage::Notification(JsonRpcRequest::notification(
        "notifications/cancelled",
        Some(json!({"requestId": "withdrawn"})),
    )));
    let (handler, mut events) = Recorder::new();
    let mut options = options(handler);
    options.default_timeout = Duration::from_secs(2);
    let session = connect_with_transport(scripted.clone(), options).await?;
    session.notify_value("notifications/settled", None).await?;
    assert!(scripted.sent_responses().is_empty());
    assert!(events.try_recv().is_err());
    session.disconnect().await?;
    Ok(())
}

#[tokio::test]
async fn a_stateless_ping_asks_for_discovery_since_ping_is_gone() -> TestResult {
    let pipe = Pipe::connect(&server(false));
    let session = stateless(&pipe, Recorder::new().0).await?;
    let probes = pipe.sent("server/discover").len();

    session.ping().await?;
    assert!(pipe.sent("ping").is_empty());
    assert_eq!(pipe.sent("server/discover").len(), probes + 1);
    session.disconnect().await?;
    Ok(())
}

/// No server: only the decoding differs between the protocols.
#[tokio::test]
async fn a_url_elicitation_needs_an_id_only_on_a_stateful_connection() {
    let mut capabilities = options(NoopClientHandler).capabilities;
    capabilities.elicitation = serde_json::from_value(json!({"url": {}})).ok();
    let (handler, mut events) = Recorder::new();
    let stateless = Stateless::new(
        ProtocolVersion::LATEST,
        &capabilities,
        &Implementation::new("guest", "1"),
        Arc::new(handler),
    )
    .unwrap();
    let url = json!({"mode": "url", "message": "Sign in", "url": "https://example.test/login"});

    let asked = [("login".to_owned(), InputRequest::Elicitation(url.clone()))].into();
    let _ = stateless.answer("tools/call", asked).await;
    assert_eq!(
        events.try_recv().ok(),
        Some(Seen::UrlElicitation("https://example.test/login".into()))
    );

    let declared = serde_json::from_value(json!({"elicitation": {"url": {}}})).unwrap();
    let stateful = crate::runtime::admitted(&declared, "elicitation/create", Some(url), false);
    std::assert_matches!(stateful, Err(GuestError::InvalidParams(_)));
}

/// No server: an `input_required` result as a 2026-07-28 server may send it.
#[test]
fn a_sampling_input_request_may_carry_any_structured_tool_result() {
    let mut result = json!({
        "resultType": "input_required",
        "inputRequests": {"sample": {
            "method": "sampling/createMessage",
            "params": {
                "maxTokens": 8,
                "messages": [
                    {"role": "assistant", "content": {
                        "type": "tool_use", "id": "call-1", "name": "lookup", "input": {},
                    }},
                    {"role": "user", "content": {
                        "type": "tool_result",
                        "toolUseId": "call-1",
                        "content": [],
                        "structuredContent": ["a", "b"],
                    }},
                ],
            },
        }},
    });
    let required = crate::stateless::input_required(&mut result)
        .unwrap()
        .unwrap();
    assert!(required.input_requests.contains_key("sample"));
}

/// MOCKED: a scripted stateless server that answers a call with a task handle.
#[tokio::test]
async fn a_result_of_an_undeclared_kind_fails_the_call() -> TestResult {
    let server = Scripted::new(|request| match request.method.as_str() {
        "server/discover" => Some(Ok(Scripted::discovered())),
        "tools/call" => Some(Ok(json!({
            "resultType": "task",
            "task": {"taskId": "t-1", "status": "working"},
        }))),
        _ => Some(Ok(json!({"content": []}))),
    });
    let session = connect_with_transport(server.clone(), options(Recorder::new().0)).await?;

    let refused = session.call_tool("launch", None).await;
    std::assert_matches!(
        refused,
        Err(GuestError::Protocol(message)) if message.contains("task")
    );
    session.request_value("vendor/plain", None).await?;
    session.disconnect().await?;
    Ok(())
}

/// No server: only elicitation, sampling, roots and declared extensions may be asked as input.
#[tokio::test]
async fn an_input_request_for_anything_else_is_refused() {
    let stateless = Stateless::new(
        ProtocolVersion::LATEST,
        &options(NoopClientHandler).capabilities,
        &Implementation::new("guest", "1"),
        Arc::new(NoopClientHandler),
    )
    .unwrap();
    for method in ["ping", "tasks/list"] {
        let asked: InputRequest = serde_json::from_value(json!({"method": method})).unwrap();
        let refused = stateless
            .answer("tools/call", [("k".to_owned(), asked)].into())
            .await;
        std::assert_matches!(refused, Err(GuestError::Protocol(_)), "{method}");
    }
}

/// MOCKED: a stateful peer that asks for roots while initializing, then withdraws the ask.
#[tokio::test]
async fn a_handler_answering_during_negotiation_never_stops_the_reader() -> TestResult {
    use crate::transport::test_support::Inbox;

    struct AsksRoots(Arc<Inbox>);
    impl crate::transport::MessageTransport for AsksRoots {
        fn send<'a>(
            &'a self,
            message: JsonRpcMessage,
        ) -> crate::transport::TransportFuture<'a, ()> {
            if let JsonRpcMessage::Request(request) = &message
                && request.method == "initialize"
            {
                self.0.push(JsonRpcMessage::Request(JsonRpcRequest::new(
                    json!("roots-1"),
                    "roots/list",
                    None,
                )));
            }
            crate::transport::test_support::closed()
        }
        fn recv<'a>(&'a self) -> crate::transport::TransportFuture<'a, JsonRpcMessage> {
            self.0.recv()
        }
        fn shutdown<'a>(&'a self) -> crate::transport::TransportFuture<'a, ()> {
            crate::transport::test_support::closed()
        }
    }
    struct Released(Arc<std::sync::atomic::AtomicBool>);
    impl Drop for Released {
        fn drop(&mut self) {
            self.0.store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }
    struct WaitsForTheUser {
        server: Arc<Inbox>,
        released: Arc<std::sync::atomic::AtomicBool>,
    }
    impl crate::handler::ClientHandler for WaitsForTheUser {
        fn list_roots(
            &self,
        ) -> crate::handler::ClientHandlerResultFuture<'_, crate::protocol::ListRootsResult>
        {
            Box::pin(async move {
                let _released = Released(Arc::clone(&self.released));
                self.server
                    .push(JsonRpcMessage::Notification(JsonRpcRequest::notification(
                        "notifications/cancelled",
                        Some(json!({"requestId": "roots-1"})),
                    )));
                self.server.answer(
                    json!(1),
                    json!({
                        "protocolVersion": "2025-11-25",
                        "capabilities": {},
                        "serverInfo": {"name": "patient", "version": "1"},
                    }),
                );
                std::future::pending().await
            })
        }
    }
    let server = Arc::new(Inbox::new());
    let released = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let mut options = options(WaitsForTheUser {
        server: Arc::clone(&server),
        released: Arc::clone(&released),
    });
    options.protocol.sessions_only = true;
    options.default_timeout = Duration::from_secs(2);

    let session = connect_with_transport(Arc::new(AsksRoots(server)), options).await?;
    assert_eq!(session.server_info().name(), "patient");
    until("the cancelled handler to stop", || {
        released.load(std::sync::atomic::Ordering::SeqCst)
    })
    .await;
    session.disconnect().await?;
    Ok(())
}

/// MOCKED: a scripted stateless server whose complete result carries a `task` member.
#[tokio::test]
async fn a_stateless_call_result_is_never_read_as_a_task() -> TestResult {
    let server = Scripted::new(|request| match request.method.as_str() {
        "server/discover" => Some(Ok(Scripted::discovered())),
        _ => Some(Ok(json!({
            "resultType": "complete",
            "content": [{"type": "text", "text": "done"}],
            "task": {"taskId": "t-1", "status": "working", "ttl": 1000,
                     "createdAt": "2026-01-01T00:00:00Z", "lastUpdatedAt": "2026-01-01T00:00:00Z"},
        }))),
    });
    let session = connect_with_transport(server.clone(), options(Recorder::new().0)).await?;

    let called = session.call_tool("launch", None).await?;
    assert!(called.as_task().is_none());
    assert_eq!(text(called), "done");
    session.disconnect().await?;
    Ok(())
}

/// MOCKED: a scripted peer that turns out stateless after custom requests arrived undecided.
#[tokio::test]
async fn custom_requests_wait_until_the_protocol_is_decided() -> TestResult {
    let server = Arc::new(std::sync::OnceLock::<Arc<Scripted>>::new());
    let peer = Arc::clone(&server);
    let scripted = Scripted::new(move |request| match request.method.as_str() {
        "server/discover" if request.id == Some(json!(0)) => None,
        "server/discover" => Some(Ok(Scripted::discovered())),
        other => {
            let late = JsonRpcRequest::new(json!("late"), "com.example/ask", None);
            peer.get().unwrap().inject(JsonRpcMessage::Request(late));
            Some(Err(JsonRpcError::method_not_found(other.to_owned())))
        }
    });
    let _ = server.set(Arc::clone(&scripted));
    for (id, method) in [("roots", "roots/list"), ("early", "com.example/ask")] {
        scripted.inject(JsonRpcMessage::Request(JsonRpcRequest::new(
            json!(id),
            method,
            None,
        )));
    }
    let (handler, mut events) = Recorder::new();
    let mut options = options(handler);
    options.default_timeout = Duration::from_secs(2);
    let session = connect_with_transport(scripted.clone(), options).await?;

    assert!(session.is_stateless());
    assert_eq!(next(&mut events).await, Seen::Roots);
    until("three answers", || scripted.sent_responses().len() == 3).await;
    assert!(events.try_recv().is_err());
    let mut answered: Vec<_> = scripted
        .sent_responses()
        .into_iter()
        .map(|response| (response.id, response.error.map(|error| error.code)))
        .collect();
    answered.sort_by_key(|(id, _)| id.as_ref().map(Value::to_string));
    assert_eq!(
        answered,
        [
            (Some(json!("early")), Some(-32601)),
            (Some(json!("late")), Some(-32601)),
            (Some(json!("roots")), None),
        ]
    );
    session.disconnect().await?;
    Ok(())
}

/// MOCKED: a scripted stateless server answering a call with a bare task envelope.
#[tokio::test]
async fn a_stateless_call_result_without_content_fails_the_call() -> TestResult {
    let server = Scripted::new(|request| match request.method.as_str() {
        "server/discover" => Some(Ok(Scripted::discovered())),
        _ => Some(Ok(json!({"task": {"taskId": "t-1", "status": "working"}}))),
    });
    let session = connect_with_transport(server.clone(), options(Recorder::new().0)).await?;

    let refused = session.call_tool("launch", None).await;
    std::assert_matches!(
        refused,
        Err(GuestError::Protocol(message)) if message.contains("content")
    );
    session.disconnect().await?;
    Ok(())
}

/// MOCKED: a stateful peer whose late -32601 to discovery settles the protocol mid-initialize.
#[tokio::test]
async fn a_late_discovery_refusal_releases_held_custom_requests() -> TestResult {
    struct LateRefusal(crate::transport::test_support::Inbox);
    impl crate::transport::MessageTransport for LateRefusal {
        fn send<'a>(
            &'a self,
            message: JsonRpcMessage,
        ) -> crate::transport::TransportFuture<'a, ()> {
            match message {
                JsonRpcMessage::Request(request) if request.method == "initialize" => {
                    self.0.push(JsonRpcMessage::Response(JsonRpcResponse::error(
                        Some(json!(0)),
                        JsonRpcError::method_not_found("server/discover"),
                    )));
                }
                JsonRpcMessage::Response(answer) if answer.id == Some(json!("ask-1")) => {
                    self.0.answer(
                        json!(1),
                        json!({
                            "protocolVersion": "2025-11-25",
                            "capabilities": {},
                            "serverInfo": {"name": "late", "version": "1"},
                        }),
                    );
                }
                _ => {}
            }
            crate::transport::test_support::closed()
        }
        fn recv<'a>(&'a self) -> crate::transport::TransportFuture<'a, JsonRpcMessage> {
            self.0.recv()
        }
        fn shutdown<'a>(&'a self) -> crate::transport::TransportFuture<'a, ()> {
            crate::transport::test_support::closed()
        }
    }
    let inbox = crate::transport::test_support::Inbox::new();
    inbox.push(JsonRpcMessage::Request(JsonRpcRequest::new(
        json!("ask-1"),
        "com.example/ask",
        None,
    )));
    let mut options = options(Recorder::new().0);
    options.default_timeout = Duration::from_secs(2);
    let session = connect_with_transport(Arc::new(LateRefusal(inbox)), options).await?;
    assert!(!session.is_stateless());
    assert_eq!(session.server_info().name(), "late");
    session.disconnect().await?;
    Ok(())
}

/// MOCKED: a peer that answers discovery only once `initialize` is sent.
struct LateDiscovery {
    inbox: crate::transport::test_support::Inbox,
    stateful: bool,
    sent: std::sync::Mutex<Vec<JsonRpcMessage>>,
}

impl LateDiscovery {
    fn new(stateful: bool) -> Arc<Self> {
        let peer = Arc::new(Self {
            inbox: crate::transport::test_support::Inbox::new(),
            stateful,
            sent: std::sync::Mutex::default(),
        });
        peer.inbox.push(JsonRpcMessage::Request(JsonRpcRequest::new(
            json!("ask-1"),
            "com.example/ask",
            None,
        )));
        peer
    }

    fn probes(&self) -> usize {
        let sent = self.sent.lock().unwrap();
        let probes = sent.iter().filter(|message| {
            matches!(message, JsonRpcMessage::Request(request) if request.method == "server/discover")
        });
        probes.count()
    }

    fn refused(&self) -> Vec<JsonRpcResponse> {
        crate::transport::test_support::responses(&self.sent.lock().unwrap())
    }
}

impl crate::transport::MessageTransport for LateDiscovery {
    fn send<'a>(&'a self, message: JsonRpcMessage) -> crate::transport::TransportFuture<'a, ()> {
        if let JsonRpcMessage::Request(request) = &message
            && request.method == "initialize"
        {
            self.inbox.answer(json!(0), Scripted::discovered());
            if self.stateful {
                self.inbox.answer(
                    json!(1),
                    json!({
                        "protocolVersion": "2025-11-25",
                        "capabilities": {},
                        "serverInfo": {"name": "stateful", "version": "1"},
                    }),
                );
            }
        }
        self.sent.lock().unwrap().push(message);
        crate::transport::test_support::closed()
    }
    fn recv<'a>(&'a self) -> crate::transport::TransportFuture<'a, JsonRpcMessage> {
        self.inbox.recv()
    }
    fn shutdown<'a>(&'a self) -> crate::transport::TransportFuture<'a, ()> {
        crate::transport::test_support::closed()
    }
}

async fn settled_late(stateful: bool) -> TestResult {
    let peer = LateDiscovery::new(stateful);
    let mut options = options(Recorder::new().0);
    options.default_timeout = Duration::from_secs(2);
    let session = connect_with_transport(peer.clone(), options).await?;

    assert!(session.is_stateless());
    assert_eq!(session.server_info().name(), "scripted");
    assert_eq!(peer.probes(), 1);
    let refused = peer.refused();
    assert_eq!(refused.len(), 1);
    assert_eq!(refused[0].id, Some(json!("ask-1")));
    assert_eq!(
        refused[0].error.as_ref().map(|error| error.code),
        Some(-32601)
    );
    session.disconnect().await?;
    Ok(())
}

/// MOCKED: a dual-mode peer whose late discovery answer arrives before its `initialize` answer.
#[tokio::test]
async fn a_late_stateless_discovery_settles_a_dual_mode_server_stateless() -> TestResult {
    settled_late(true).await
}

/// MOCKED: a stateless-only peer whose late discovery answer arrives while `initialize` waits.
#[tokio::test]
async fn a_late_stateless_discovery_settles_without_probing_again() -> TestResult {
    settled_late(false).await
}

/// MOCKED: a peer that refuses the first probe only after the retried probe was sent.
#[tokio::test]
async fn a_late_probe_error_leaves_the_retried_probe_to_decide() -> TestResult {
    struct Retried(crate::transport::test_support::Inbox);
    impl crate::transport::MessageTransport for Retried {
        fn send<'a>(
            &'a self,
            message: JsonRpcMessage,
        ) -> crate::transport::TransportFuture<'a, ()> {
            match message {
                JsonRpcMessage::Request(request) if request.method == "initialize" => {
                    self.0.push(JsonRpcMessage::Response(JsonRpcResponse::error(
                        Some(json!(1)),
                        JsonRpcError::internal_error("initialize failed"),
                    )));
                }
                JsonRpcMessage::Request(request) if request.id == Some(json!(-1)) => {
                    self.0.push(JsonRpcMessage::Response(JsonRpcResponse::error(
                        Some(json!(0)),
                        JsonRpcError::internal_error("probe failed"),
                    )));
                    self.0.answer(json!(-1), Scripted::discovered());
                }
                _ => {}
            }
            crate::transport::test_support::closed()
        }
        fn recv<'a>(&'a self) -> crate::transport::TransportFuture<'a, JsonRpcMessage> {
            self.0.recv()
        }
        fn shutdown<'a>(&'a self) -> crate::transport::TransportFuture<'a, ()> {
            crate::transport::test_support::closed()
        }
    }
    let mut options = options(Recorder::new().0);
    options.default_timeout = Duration::from_secs(2);
    let peer = Arc::new(Retried(crate::transport::test_support::Inbox::new()));
    let session = connect_with_transport(peer, options).await?;
    assert!(session.is_stateless());
    assert_eq!(session.server_info().name(), "scripted");
    session.disconnect().await?;
    Ok(())
}
