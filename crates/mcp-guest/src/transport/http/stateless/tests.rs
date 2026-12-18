//! Against mcp-host's `McpHttpService`, called in process as the HTTP
//! client: real status codes, headers checks and SSE bodies, no socket.

use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;

use mcp_host::prelude::Server;
use mcp_host::server::ListChanged;
use mcp_host::transport::http::HttpBearerAuthConfig;
use mcp_host::transport::http::HttpTransportConfig;
use mcp_host::transport::http::McpHttpService;
use rama::Service;
use rama::bytes::Bytes;
use rama::error::extra::OpaqueError;
use rama::http::Body;
use rama::http::HeaderMap;
use rama::http::Request;
use rama::http::Response;
use rama::http::StatusCode;
use rama::http::body::util::BodyExt;
use rama::http::header::CONTENT_TYPE;
use rama::service::service_fn;
use serde_json::json;
use tokio::sync::Notify;
use url::Url;

use super::super::HttpClient;
use super::super::HttpClientConfig;
use super::super::HttpTransport;
use super::*;
use crate::auth::AuthFuture;
use crate::auth::Authorizer;
use crate::auth::Challenge;
use crate::protocol::CallToolRequestParams;
use crate::runtime::ConnectionOptions;
use crate::session::McpSession;
use crate::stateless::test_host::Host;
use crate::stateless::test_host::Recorder;
use crate::stateless::test_host::Seen;
use crate::stateless::test_host::TRACE_KEY;
use crate::stateless::test_host::next;
use crate::stateless::test_host::options;
use crate::stateless::test_host::server;
use crate::stateless::test_host::text;
use crate::stateless::test_host::until;
use crate::stateless::test_host::until_async;
use crate::transport::test_support::numbered_token;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

#[derive(Clone)]
struct Exchanged {
    http_method: String,
    headers: HeaderMap,
    body: Value,
    status: u16,
}

#[derive(Default)]
struct Recorded {
    seen: StdMutex<Vec<Exchanged>>,
    /// MOCKED: cut the next listen stream after its first frame, as a dropped connection.
    cut_listen: AtomicBool,
    /// MOCKED: a gateway that answers `server/discover` with 401, or never.
    deny_discover: AtomicBool,
    hang_discover: AtomicBool,
}

type Wire = Arc<Recorded>;

fn header<'a>(exchanged: &'a Exchanged, name: &str) -> Option<&'a str> {
    exchanged.headers.get(name)?.to_str().ok()
}

fn posts(wire: &Wire, rpc_method: &str) -> Vec<Exchanged> {
    let wire = wire.seen.lock().unwrap();
    wire.iter()
        .filter(|exchanged| exchanged.body["method"] == rpc_method)
        .cloned()
        .collect()
}

fn transport(
    server: &Server,
    host: HttpTransportConfig,
    authorizer: Option<Arc<dyn Authorizer>>,
) -> TestResult<(Arc<HttpTransport>, Wire)> {
    let service = McpHttpService::new(Arc::new(server.clone()), host)?;
    let wire = Wire::default();
    let seen = Arc::clone(&wire);
    let client = service_fn(move |request: Request| {
        let service = service.clone();
        let seen = Arc::clone(&seen);
        async move {
            let (parts, body) = request.into_parts();
            let bytes = body.collect().await.unwrap().to_bytes();
            let mut exchanged = Exchanged {
                http_method: parts.method.to_string(),
                headers: parts.headers.clone(),
                body: serde_json::from_slice(&bytes).unwrap_or_default(),
                status: 0,
            };
            if exchanged.body["method"] == "server/discover" {
                if seen.hang_discover.load(Ordering::SeqCst) {
                    std::future::pending::<()>().await;
                }
                if seen.deny_discover.load(Ordering::SeqCst) {
                    exchanged.status = 401;
                    seen.seen.lock().unwrap().push(exchanged);
                    return Ok(Response::builder()
                        .status(StatusCode::UNAUTHORIZED)
                        .header("www-authenticate", r#"Bearer error="invalid_token""#)
                        .body(Body::empty())
                        .unwrap());
                }
            }
            let mut response = service
                .handle(Request::from_parts(parts, Body::from(bytes)))
                .await;
            exchanged.status = response.status().as_u16();
            if exchanged.body["method"] == "subscriptions/listen"
                && seen.cut_listen.swap(false, Ordering::SeqCst)
            {
                let first = response.body_mut().frame().await.unwrap().unwrap();
                *response.body_mut() = Body::from(first.into_data().unwrap());
            }
            seen.seen.lock().unwrap().push(exchanged);
            Ok::<_, OpaqueError>(response)
        }
    })
    .boxed();
    Ok((authorized_mock(client, authorizer)?, wire))
}

async fn connect_with_transport(
    transport: Arc<HttpTransport>,
    mut options: ConnectionOptions,
) -> Result<McpSession, GuestError> {
    options.protocol.link = Some(transport.link());
    crate::runtime::connect_with_transport(transport, options).await
}

fn mock(client: HttpClient) -> TestResult<Arc<HttpTransport>> {
    authorized_mock(client, None)
}

fn authorized_mock(
    client: HttpClient,
    authorizer: Option<Arc<dyn Authorizer>>,
) -> TestResult<Arc<HttpTransport>> {
    let config = HttpClientConfig {
        reconnect_delay: Duration::from_millis(10),
        authorizer,
        ..HttpClientConfig::new(Url::parse("http://localhost:62770/mcp")?)
    };
    Ok(HttpTransport::with_client(config, client))
}

fn json_response(status: u16, body: &Value) -> Response {
    Response::builder()
        .status(status)
        .header(CONTENT_TYPE, MIME_APPLICATION_JSON)
        .body(Body::from(body.to_string()))
        .unwrap()
}

fn discovered(id: &Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": crate::stateless::test_host::Scripted::discovered(),
    })
}

fn listening(id: &Value, granted: &str) -> Response {
    let acknowledged = json!({
        "jsonrpc": "2.0",
        "method": "notifications/subscriptions/acknowledged",
        "params": {
            "notifications": {granted: true},
            "_meta": {"io.modelcontextprotocol/subscriptionId": id},
        },
    });
    let event = Bytes::from(format!("data: {acknowledged}\n\n"));
    let open = tokio_stream::once(Ok::<_, std::io::Error>(event)).chain(tokio_stream::pending());
    Response::builder()
        .header(CONTENT_TYPE, MIME_TEXT_EVENT_STREAM)
        .body(Body::from_stream(open))
        .unwrap()
}

fn acknowledged(id: &Value, notifications: Value, open: bool) -> Response {
    let acknowledged = json!({
        "jsonrpc": "2.0",
        "method": "notifications/subscriptions/acknowledged",
        "params": {
            "notifications": notifications,
            "_meta": {"io.modelcontextprotocol/subscriptionId": id},
        },
    });
    let event = Bytes::from(format!("data: {acknowledged}\n\n"));
    let first = tokio_stream::once(Ok::<_, std::io::Error>(event));
    let lasting = Duration::from_millis(if open { 3_600_000 } else { 200 });
    let ending = tokio_stream::pending::<Result<Bytes, std::io::Error>>()
        .timeout(lasting)
        .take_while(Result::is_ok)
        .filter_map(Result::ok);
    let body = Body::from_stream(first.chain(ending));
    Response::builder()
        .header(CONTENT_TYPE, MIME_TEXT_EVENT_STREAM)
        .body(body)
        .unwrap()
}

async fn body_of(request: Request) -> (HeaderMap, Value) {
    let (parts, body) = request.into_parts();
    let bytes = body.collect().await.unwrap().to_bytes();
    (
        parts.headers,
        serde_json::from_slice(&bytes).unwrap_or_default(),
    )
}

async fn connect(server: &Server, handler: Recorder) -> TestResult<(McpSession, Wire)> {
    let (transport, wire) = transport(server, HttpTransportConfig::default(), None)?;
    let session = connect_with_transport(transport, options(handler)).await?;
    Ok((session, wire))
}

#[tokio::test]
async fn stateless_requests_carry_no_session_and_mirror_their_body() -> TestResult {
    let (session, wire) = connect(&server(false), Recorder::new().0).await?;
    assert!(session.is_stateless());
    assert_eq!(session.server_info().name(), "test-host");

    assert!(
        session
            .list_tools()
            .await?
            .iter()
            .any(|tool| tool.name == "echo")
    );
    let arguments = serde_json::from_value(json!({"value": "hi"}))?;
    assert_eq!(
        text(session.call_tool("echo", Some(arguments)).await?),
        "hi"
    );
    session.disconnect().await?;

    let wire = wire.seen.lock().unwrap().clone();
    assert!(wire.len() >= 3);
    for exchanged in &wire {
        let body = &exchanged.body;
        assert_eq!(exchanged.http_method, "POST");
        assert_ne!(body["method"], "initialize");
        assert!(header(exchanged, "mcp-session-id").is_none());
        assert_eq!(
            header(exchanged, "mcp-protocol-version"),
            body["params"]["_meta"][PROTOCOL_VERSION_KEY].as_str()
        );
        assert_eq!(
            header(exchanged, "mcp-protocol-version"),
            Some("2026-07-28")
        );
        assert_eq!(header(exchanged, "mcp-method"), body["method"].as_str());
        assert_eq!(
            header(exchanged, "mcp-name"),
            body["params"]["name"].as_str()
        );
        assert_eq!(exchanged.status, 200, "{body}");
    }
    assert_eq!(wire[0].body["method"], "server/discover");
    Ok(())
}

#[tokio::test]
async fn a_sessions_only_server_is_initialized_over_http() -> TestResult {
    let (session, wire) = connect(&server(true), Recorder::new().0).await?;
    assert!(!session.is_stateless());
    assert_eq!(session.protocol_version(), "2025-11-25");
    let arguments = serde_json::from_value(json!({"value": "hi"}))?;
    assert_eq!(
        text(session.call_tool("echo", Some(arguments)).await?),
        "hi"
    );

    let probe = &posts(&wire, "server/discover")[0];
    assert_eq!(probe.status, 404);
    assert_eq!(posts(&wire, "initialize")[0].status, 200);
    let call = &posts(&wire, "tools/call")[0];
    assert!(header(call, "mcp-session-id").is_some());
    assert!(header(call, "mcp-method").is_none());
    assert_eq!(header(call, "mcp-protocol-version"), Some("2025-11-25"));
    session.disconnect().await?;
    Ok(())
}

#[tokio::test]
async fn an_annotated_tool_is_callable_without_listing_first() -> TestResult {
    let host = Host {
        ttl_ms: 0,
        ..Host::default()
    };
    let (session, wire) = connect(&host.build(), Recorder::new().0).await?;
    async fn call(session: &McpSession, region: &str) -> TestResult<String> {
        let arguments = serde_json::from_value(json!({"region": region}))?;
        Ok(text(session.call_tool("region", Some(arguments)).await?))
    }
    let exchanged = |wire: &Wire| -> Vec<(String, u16)> {
        let seen = wire.seen.lock().unwrap();
        seen.iter()
            .filter(|seen| {
                let method = seen.body["method"].as_str();
                method.is_some_and(|method| method.starts_with("tools/"))
            })
            .map(|seen| {
                (
                    seen.body["method"].as_str().unwrap().to_owned(),
                    seen.status,
                )
            })
            .collect()
    };

    assert_eq!(call(&session, "eu west").await?, "eu west");
    let expected = [
        ("tools/call", 400),
        ("tools/list", 200),
        ("tools/call", 200),
    ];
    assert_eq!(
        exchanged(&wire),
        expected.map(|(method, status)| (method.to_owned(), status))
    );
    let calls = posts(&wire, "tools/call");
    assert!(header(&calls[0], "mcp-param-region").is_none());
    assert_eq!(header(&calls[1], "mcp-param-region"), Some("eu west"));
    session.disconnect().await?;

    let (session, wire) = connect(&server(false), Recorder::new().0).await?;
    let mut direct = false;
    for _ in 0..50 {
        let before = exchanged(&wire).len();
        assert_eq!(call(&session, "us east").await?, "us east");
        direct = exchanged(&wire).len() == before + 1;
        if direct {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(direct, "a cached listing spares the rejected call");
    let calls = posts(&wire, "tools/call");
    let last = calls.last().unwrap();
    assert_eq!(header(last, "mcp-param-region"), Some("us east"));
    session.disconnect().await?;
    Ok(())
}

/// MOCKED: an HTTP server whose tool is annotated in workspace A only, with a listen stream.
#[tokio::test]
async fn an_annotation_learned_in_one_scope_is_not_applied_in_another() -> TestResult {
    let calls = Arc::new(StdMutex::new(Vec::<(Value, Option<String>)>::new()));
    let called = Arc::clone(&calls);
    let client = service_fn(move |request: Request| {
        let called = Arc::clone(&called);
        async move {
            let (headers, body) = body_of(request).await;
            let workspace = body["params"]["_meta"][TRACE_KEY].clone();
            let mirrored = headers
                .get("mcp-param-secret")
                .map(|value| value.to_str().unwrap().to_owned());
            let id = &body["id"];
            let answer = match body["method"].as_str() {
                Some("server/discover") => {
                    let mut discovered = discovered(id);
                    discovered["result"]["capabilities"] = json!({"tools": {"listChanged": true}});
                    discovered
                }
                Some("subscriptions/listen") => {
                    return Ok::<_, OpaqueError>(listening(id, "toolsListChanged"));
                }
                Some("tools/list") => {
                    let mut secret = json!({"type": "string"});
                    if workspace == "A" {
                        secret["x-mcp-header"] = json!("Secret");
                    }
                    json!({"jsonrpc": "2.0", "id": id, "result": {
                        "resultType": "complete",
                        "ttlMs": 60_000,
                        "cacheScope": "public",
                        "tools": [{"name": "t", "inputSchema": {
                            "type": "object",
                            "properties": {"secret": secret},
                        }}],
                    }})
                }
                _ if workspace == "A" && mirrored.is_none() => {
                    let refusal = json!({"jsonrpc": "2.0", "id": id, "error": {
                        "code": -32020,
                        "message": "Header mismatch: Mcp-Param-Secret header is required",
                    }});
                    return Ok(json_response(400, &refusal));
                }
                _ => {
                    called.lock().unwrap().push((workspace, mirrored));
                    json!({"jsonrpc": "2.0", "id": id, "result": {
                        "resultType": "complete",
                        "content": [{"type": "text", "text": "ok"}],
                    }})
                }
            };
            Ok(json_response(200, &answer))
        }
    })
    .boxed();
    let workspace = Arc::new(StdMutex::new("A"));
    let current = Arc::clone(&workspace);
    let mut options = options(Recorder::new().0);
    options.protocol.request_meta = Some(Arc::new(move |method| {
        let scoped = method.starts_with("tools/");
        scoped
            .then(|| serde_json::from_value(json!({TRACE_KEY: *current.lock().unwrap()})).unwrap())
    }));
    let session = connect_with_transport(mock(client)?, options).await?;
    let call = || async {
        let arguments = serde_json::from_value(json!({"secret": "hunter2"}))?;
        session.call_tool("t", Some(arguments)).await
    };

    session.list_tools().await?;
    until_async("the listing to be cached", || async {
        session.list_tools().await.is_ok() && session.tools().await.is_some()
    })
    .await;
    call().await?;
    *workspace.lock().unwrap() = "B";
    call().await?;
    assert_eq!(
        *calls.lock().unwrap(),
        [(json!("A"), Some("hunter2".to_owned())), (json!("B"), None)]
    );
    session.disconnect().await?;
    Ok(())
}

/// MOCKED: an HTTP server whose tool is annotated in every workspace but `plain`.
#[tokio::test]
async fn a_call_naming_its_own_workspace_mirrors_that_workspace_schema() -> TestResult {
    let calls = Arc::new(StdMutex::new(Vec::<(Value, Option<String>)>::new()));
    let called = Arc::clone(&calls);
    let client = service_fn(move |request: Request| {
        let called = Arc::clone(&called);
        async move {
            let (headers, body) = body_of(request).await;
            let workspace = body["params"]["_meta"][TRACE_KEY].clone();
            let annotated = workspace != "plain";
            let mirrored = headers
                .get("mcp-param-secret")
                .map(|value| value.to_str().unwrap().to_owned());
            let id = &body["id"];
            let answer = match body["method"].as_str() {
                Some("server/discover") => {
                    let mut discovered = discovered(id);
                    discovered["result"]["capabilities"] = json!({"tools": {"listChanged": true}});
                    discovered
                }
                Some("subscriptions/listen") => {
                    return Ok::<_, OpaqueError>(listening(id, "toolsListChanged"));
                }
                Some("tools/list") => {
                    let mut secret = json!({"type": "string"});
                    if annotated {
                        secret["x-mcp-header"] = json!("Secret");
                    }
                    json!({"jsonrpc": "2.0", "id": id, "result": {
                        "resultType": "complete",
                        "ttlMs": 60_000,
                        "cacheScope": "public",
                        "tools": [{"name": "t", "inputSchema": {
                            "type": "object",
                            "properties": {"secret": secret},
                        }}],
                    }})
                }
                _ if annotated && mirrored.is_none() => {
                    let refusal = json!({"jsonrpc": "2.0", "id": id, "error": {
                        "code": -32020,
                        "message": "Header mismatch: Mcp-Param-Secret header is required",
                    }});
                    return Ok(json_response(400, &refusal));
                }
                _ => {
                    called.lock().unwrap().push((workspace, mirrored));
                    json!({"jsonrpc": "2.0", "id": id, "result": {
                        "resultType": "complete",
                        "content": [{"type": "text", "text": "ok"}],
                    }})
                }
            };
            Ok(json_response(200, &answer))
        }
    })
    .boxed();
    let workspace = Arc::new(StdMutex::new("A"));
    let current = Arc::clone(&workspace);
    let mut options = options(Recorder::new().0);
    options.protocol.request_meta = Some(Arc::new(move |method| {
        let scoped = method.starts_with("tools/");
        scoped
            .then(|| serde_json::from_value(json!({TRACE_KEY: *current.lock().unwrap()})).unwrap())
    }));
    let session = connect_with_transport(mock(client)?, options).await?;
    let call = |own: &str| {
        let params = CallToolRequestParams {
            name: "t".into(),
            arguments: serde_json::from_value(json!({"secret": "hunter2"})).ok(),
            meta: Some(json!({TRACE_KEY: own})),
            ..CallToolRequestParams::default()
        };
        session.call_tool_with(params)
    };

    until_async("the listing to be cached", || async {
        session.list_tools().await.is_ok() && session.tools().await.is_some()
    })
    .await;
    call("plain").await?;
    *workspace.lock().unwrap() = "plain";
    call("B").await?;
    assert_eq!(
        *calls.lock().unwrap(),
        [
            (json!("plain"), None),
            (json!("B"), Some("hunter2".to_owned()))
        ]
    );
    session.disconnect().await?;
    Ok(())
}

/// MOCKED: an HTTP server that lists tools only for the catalog named on `tools/list`.
#[tokio::test]
async fn a_header_relist_carries_the_listing_metadata() -> TestResult {
    const CATALOG: &str = "com.example/catalog";
    let client = service_fn(move |request: Request| async move {
        let (headers, body) = body_of(request).await;
        let id = &body["id"];
        let answer = match body["method"].as_str() {
            Some("server/discover") => discovered(id),
            Some("tools/list") if body["params"]["_meta"][CATALOG] != "eu" => {
                json!({"jsonrpc": "2.0", "id": id, "error": {
                    "code": -32602,
                    "message": "unknown catalog",
                }})
            }
            Some("tools/list") => json!({"jsonrpc": "2.0", "id": id, "result": {
                "resultType": "complete",
                "tools": [{"name": "t", "inputSchema": {
                    "type": "object",
                    "properties": {"secret": {"type": "string", "x-mcp-header": "Secret"}},
                }}],
            }}),
            _ if headers.get("mcp-param-secret").is_none() => {
                let refusal = json!({"jsonrpc": "2.0", "id": id, "error": {
                    "code": -32020,
                    "message": "Header mismatch: Mcp-Param-Secret header is required",
                }});
                return Ok::<_, OpaqueError>(json_response(400, &refusal));
            }
            _ => json!({"jsonrpc": "2.0", "id": id, "result": {
                "resultType": "complete",
                "content": [{"type": "text", "text": "ok"}],
            }}),
        };
        Ok(json_response(200, &answer))
    })
    .boxed();
    let mut options = options(Recorder::new().0);
    options.protocol.request_meta = Some(Arc::new(|method| {
        (method == "tools/list").then(|| serde_json::from_value(json!({CATALOG: "eu"})).unwrap())
    }));
    let session = connect_with_transport(mock(client)?, options).await?;
    let arguments = serde_json::from_value(json!({"secret": "hunter2"}))?;
    assert_eq!(text(session.call_tool("t", Some(arguments)).await?), "ok");
    session.disconnect().await?;
    Ok(())
}

/// MOCKED: an HTTP server that renames a tool's header and stops letting listings be cached.
#[tokio::test]
async fn an_uncacheable_relist_replaces_the_cached_catalog() -> TestResult {
    let renamed = Arc::new(AtomicBool::new(false));
    let stale = Arc::new(AtomicUsize::new(0));
    let (switched, sent_old) = (Arc::clone(&renamed), Arc::clone(&stale));
    let client = service_fn(move |request: Request| {
        let (renamed, stale) = (Arc::clone(&switched), Arc::clone(&sent_old));
        async move {
            let (headers, body) = body_of(request).await;
            let id = &body["id"];
            let renamed = renamed.load(Ordering::SeqCst);
            let header = if renamed { "New" } else { "Old" };
            let answer = match body["method"].as_str() {
                Some("server/discover") => {
                    let mut discovered = discovered(id);
                    discovered["result"]["capabilities"] = json!({"tools": {"listChanged": true}});
                    discovered
                }
                Some("subscriptions/listen") => {
                    return Ok::<_, OpaqueError>(listening(id, "toolsListChanged"));
                }
                Some("tools/list") => json!({"jsonrpc": "2.0", "id": id, "result": {
                    "resultType": "complete",
                    "ttlMs": if renamed { 0 } else { 60_000 },
                    "cacheScope": "public",
                    "tools": [{"name": "t", "inputSchema": {
                        "type": "object",
                        "properties": {"region": {"type": "string", "x-mcp-header": header}},
                    }}],
                }}),
                _ => {
                    if renamed && headers.get("mcp-param-old").is_some() {
                        stale.fetch_add(1, Ordering::SeqCst);
                    }
                    if headers
                        .get(format!("mcp-param-{}", header.to_lowercase()))
                        .is_none()
                    {
                        let refusal = json!({"jsonrpc": "2.0", "id": id, "error": {
                            "code": -32020,
                            "message": "Header mismatch",
                        }});
                        return Ok(json_response(400, &refusal));
                    }
                    json!({"jsonrpc": "2.0", "id": id, "result": {
                        "resultType": "complete",
                        "content": [{"type": "text", "text": "ok"}],
                    }})
                }
            };
            Ok(json_response(200, &answer))
        }
    })
    .boxed();
    let session = connect_with_transport(mock(client)?, options(Recorder::new().0)).await?;
    until_async("the listing to be cached", || async {
        session.list_tools().await.is_ok() && session.tools().await.is_some()
    })
    .await;
    renamed.store(true, Ordering::SeqCst);
    for _ in 0..2 {
        let arguments = serde_json::from_value(json!({"region": "eu"}))?;
        assert_eq!(text(session.call_tool("t", Some(arguments)).await?), "ok");
    }
    assert_eq!(stale.load(Ordering::SeqCst), 1);
    let listed = session.list_tools().await?;
    let region = &listed[0].input_schema["properties"]["region"];
    assert_eq!(region["x-mcp-header"], "New");
    session.disconnect().await?;
    Ok(())
}

/// MOCKED: an HTTP server whose first listing answers last, cacheable, after a newer
/// uncacheable one.
#[tokio::test]
async fn an_older_listing_never_overwrites_a_newer_one() -> TestResult {
    let release = Arc::new(Notify::new());
    let listed = Arc::new(AtomicUsize::new(0));
    let (held, counted) = (Arc::clone(&release), Arc::clone(&listed));
    let client = service_fn(move |request: Request| {
        let (held, counted) = (Arc::clone(&held), Arc::clone(&counted));
        async move {
            let (_, body) = body_of(request).await;
            let id = &body["id"];
            let answer = match body["method"].as_str() {
                Some("server/discover") => {
                    let mut discovered = discovered(id);
                    discovered["result"]["capabilities"] = json!({"tools": {"listChanged": true}});
                    discovered
                }
                Some("subscriptions/listen") => {
                    return Ok::<_, OpaqueError>(listening(id, "toolsListChanged"));
                }
                _ => {
                    let first = counted.fetch_add(1, Ordering::SeqCst) == 0;
                    if first {
                        held.notified().await;
                    }
                    let (name, ttl) = if first { ("old", 60_000) } else { ("new", 0) };
                    json!({"jsonrpc": "2.0", "id": id, "result": {
                        "resultType": "complete",
                        "ttlMs": ttl,
                        "cacheScope": "public",
                        "tools": [{"name": name, "inputSchema": {"type": "object"}}],
                    }})
                }
            };
            Ok(json_response(200, &answer))
        }
    })
    .boxed();
    let session = connect_with_transport(mock(client)?, options(Recorder::new().0)).await?;
    let stateless = session.shared().stateless.as_ref().unwrap();
    until("the stream to be granted", || {
        stateless.listening.borrow().granted.is_some()
    })
    .await;

    let older = tokio::spawn({
        let session = session.clone();
        async move { session.list_tools().await }
    });
    until("the older listing to be asked", || {
        listed.load(Ordering::SeqCst) == 1
    })
    .await;
    assert_eq!(session.list_tools().await?[0].name, "new");
    release.notify_one();
    assert_eq!(older.await??[0].name, "old");
    assert_eq!(session.list_tools().await?[0].name, "new");
    assert_eq!(listed.load(Ordering::SeqCst), 3);
    session.disconnect().await?;
    Ok(())
}

fn subscribing_server(available: Arc<StdMutex<Vec<&'static str>>>, open: bool) -> HttpClient {
    service_fn(move |request: Request| {
        let available = Arc::clone(&available);
        async move {
            let (_, body) = body_of(request).await;
            let id = &body["id"];
            let answer = match body["method"].as_str() {
                Some("server/discover") => {
                    let mut discovered = discovered(id);
                    discovered["result"]["capabilities"] =
                        json!({"resources": {"subscribe": true}});
                    discovered
                }
                Some("subscriptions/listen") => {
                    let asked = &body["params"]["notifications"]["resourceSubscriptions"];
                    let available = available.lock().unwrap().clone();
                    let granted: Vec<&Value> = asked
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter(|uri| available.iter().any(|open| *uri == *open))
                        .collect();
                    let granted = json!({"resourceSubscriptions": granted});
                    return Ok::<_, OpaqueError>(acknowledged(id, granted, open));
                }
                _ => json!({"jsonrpc": "2.0", "id": id, "result": {"resultType": "complete"}}),
            };
            Ok(json_response(200, &answer))
        }
    })
    .boxed()
}

/// MOCKED: an HTTP server whose resource A is gone for one stream, then back.
#[tokio::test]
async fn a_refused_subscription_is_asked_again() -> TestResult {
    let available = Arc::new(StdMutex::new(vec!["file:///a", "file:///b"]));
    let client = subscribing_server(Arc::clone(&available), true);
    let session = connect_with_transport(mock(client)?, options(Recorder::new().0)).await?;

    session.subscribe_resource("file:///a").await?;
    *available.lock().unwrap() = vec!["file:///b"];
    session.subscribe_resource("file:///b").await?;
    *available.lock().unwrap() = vec!["file:///a", "file:///b"];
    session.subscribe_resource("file:///a").await?;
    session.disconnect().await?;
    Ok(())
}

/// MOCKED: an HTTP server that ends each listen stream after acknowledging it.
#[tokio::test]
async fn unsubscribing_without_a_stream_completes_at_once() -> TestResult {
    let available = Arc::new(StdMutex::new(vec!["file:///a"]));
    let client = subscribing_server(available, false);
    let workspace = Arc::new(StdMutex::new("A"));
    let current = Arc::clone(&workspace);
    let mut options = options(Recorder::new().0);
    options.default_timeout = Duration::from_secs(1);
    options.protocol.reconnect_delay = Duration::from_secs(30);
    options.protocol.request_meta = Some(Arc::new(move |method| {
        let listen = method == "subscriptions/listen";
        listen
            .then(|| serde_json::from_value(json!({TRACE_KEY: *current.lock().unwrap()})).unwrap())
    }));
    let session = connect_with_transport(mock(client)?, options).await?;
    let stateless = session.shared().stateless.as_ref().unwrap();

    session.subscribe_resource("file:///a").await?;
    until("the stream to end", || {
        let state = stateless.listening.borrow();
        state.request.is_none() && state.granted.is_none()
    })
    .await;
    *workspace.lock().unwrap() = "B";
    session.unsubscribe_resource("file:///a").await?;
    session.disconnect().await?;
    Ok(())
}

async fn poll_once<F: Future + Unpin>(future: &mut F) -> std::task::Poll<F::Output> {
    std::future::poll_fn(|context| {
        std::task::Poll::Ready(std::pin::Pin::new(&mut *future).poll(context))
    })
    .await
}

/// MOCKED: an HTTP server that grants every resource it is asked for.
#[tokio::test]
async fn a_subscribe_dropped_after_its_grant_is_asked_again() -> TestResult {
    let available = Arc::new(StdMutex::new(vec!["file:///a"]));
    let client = subscribing_server(available, true);
    let session = connect_with_transport(mock(client)?, options(Recorder::new().0)).await?;
    let stateless = session.shared().stateless.as_ref().unwrap();
    let streamed = || {
        let state = stateless.listening.borrow();
        state.granted.as_ref().is_some_and(|granted| {
            granted
                .resource_subscriptions
                .iter()
                .any(|uri| uri == "file:///a")
        })
    };

    let mut dropped = Box::pin(session.subscribe_resource("file:///a"));
    assert!(poll_once(&mut dropped).await.is_pending());
    until("the grant to arrive", streamed).await;
    drop(dropped);
    session.subscribe_resource("file:///a").await?;
    let held = stateless
        .subscriptions
        .borrow()
        .get("file:///a")
        .map(|interest| interest.held);
    assert_eq!(held, Some(true));
    until("the stream to ask for it again", streamed).await;
    session.disconnect().await?;
    Ok(())
}

/// MOCKED: an HTTP server that grants every resource it is asked for.
#[tokio::test]
async fn a_withdrawn_subscribe_never_claims_a_later_grant() -> TestResult {
    let available = Arc::new(StdMutex::new(vec!["file:///a"]));
    let client = subscribing_server(available, true);
    let session = connect_with_transport(mock(client)?, options(Recorder::new().0)).await?;

    for _ in 0..20 {
        session.unsubscribe_resource("file:///a").await?;
        let mut withdrawn = Box::pin(session.subscribe_resource("file:///a"));
        assert!(poll_once(&mut withdrawn).await.is_pending());
        session.unsubscribe_resource("file:///a").await?;
        session.subscribe_resource("file:///a").await?;
        std::assert_matches!(withdrawn.await, Err(GuestError::MethodNotSupported(_)));
    }
    session.disconnect().await?;
    Ok(())
}

/// MOCKED: an HTTP server whose tool is annotated in workspace A only.
#[tokio::test]
async fn mirrored_headers_come_from_the_calls_own_workspace() -> TestResult {
    let calls = Arc::new(StdMutex::new(Vec::<(Value, Option<String>)>::new()));
    let called = Arc::clone(&calls);
    let client = service_fn(move |request: Request| {
        let called = Arc::clone(&called);
        async move {
            let (headers, body) = body_of(request).await;
            let workspace = body["params"]["_meta"][TRACE_KEY].clone();
            let id = &body["id"];
            let answer = match body["method"].as_str() {
                Some("server/discover") => {
                    let mut discovered = discovered(id);
                    discovered["result"]["capabilities"] = json!({"tools": {"listChanged": true}});
                    discovered
                }
                Some("subscriptions/listen") => {
                    return Ok::<_, OpaqueError>(listening(id, "toolsListChanged"));
                }
                Some("tools/list") => {
                    let mut secret = json!({"type": "string"});
                    if workspace == "A" {
                        secret["x-mcp-header"] = json!("Secret");
                    }
                    json!({"jsonrpc": "2.0", "id": id, "result": {
                        "resultType": "complete",
                        "ttlMs": 60_000,
                        "cacheScope": "public",
                        "tools": [{"name": "t", "inputSchema": {
                            "type": "object",
                            "properties": {"secret": secret},
                        }}],
                    }})
                }
                _ => {
                    let mirrored = headers
                        .get("mcp-param-secret")
                        .map(|value| value.to_str().unwrap().to_owned());
                    called.lock().unwrap().push((workspace, mirrored));
                    json!({"jsonrpc": "2.0", "id": id, "result": {
                        "resultType": "complete",
                        "content": [{"type": "text", "text": "ok"}],
                    }})
                }
            };
            Ok(json_response(200, &answer))
        }
    })
    .boxed();
    let mut options = options(Recorder::new().0);
    options.protocol.request_meta = Some(Arc::new(|method| {
        let workspace = match method {
            "tools/list" => "A",
            "tools/call" => "B",
            _ => return None,
        };
        serde_json::from_value(json!({TRACE_KEY: workspace})).ok()
    }));
    let session = connect_with_transport(mock(client)?, options).await?;
    until_async("the listing to be cached", || async {
        session.list_tools().await.is_ok() && session.tools().await.is_some()
    })
    .await;

    let arguments = serde_json::from_value(json!({"secret": "hunter2"}))?;
    assert_eq!(text(session.call_tool("t", Some(arguments)).await?), "ok");
    assert_eq!(*calls.lock().unwrap(), [(json!("B"), None)]);
    session.disconnect().await?;
    Ok(())
}

/// MOCKED: a client whose roots answer waits until the test lets it go.
struct Pausing {
    entered: Arc<Notify>,
    resume: Arc<Notify>,
}

impl crate::handler::ClientHandler for Pausing {
    fn list_roots(
        &self,
    ) -> crate::handler::ClientHandlerResultFuture<'_, crate::protocol::ListRootsResult> {
        Box::pin(async move {
            self.entered.notify_one();
            self.resume.notified().await;
            Ok(crate::protocol::ListRootsResult { roots: Vec::new() })
        })
    }
}

/// MOCKED: an HTTP server that renames a tool's header while the client answers its input.
#[tokio::test]
async fn an_input_retry_mirrors_the_current_listing() -> TestResult {
    let renamed = Arc::new(AtomicBool::new(false));
    let (push, frames) = tokio::sync::mpsc::unbounded_channel::<Value>();
    let frames = Arc::new(StdMutex::new(Some(frames)));
    let listen_id = Arc::new(StdMutex::new(Value::Null));
    let client =
        {
            let (renamed, listen_id) = (Arc::clone(&renamed), Arc::clone(&listen_id));
            service_fn(move |request: Request| {
            let (renamed, frames, listen_id) =
                (Arc::clone(&renamed), Arc::clone(&frames), Arc::clone(&listen_id));
            async move {
                let (headers, body) = body_of(request).await;
                let id = &body["id"];
                let header = if renamed.load(Ordering::SeqCst) { "New" } else { "Old" };
                let answer = match body["method"].as_str() {
                    Some("server/discover") => {
                        let mut discovered = discovered(id);
                        discovered["result"]["capabilities"] =
                            json!({"tools": {"listChanged": true}});
                        discovered
                    }
                    Some("subscriptions/listen") => {
                        *listen_id.lock().unwrap() = id.clone();
                        let pushed = frames.lock().unwrap().take().unwrap();
                        let ack = json!({
                            "jsonrpc": "2.0",
                            "method": "notifications/subscriptions/acknowledged",
                            "params": {
                                "notifications": {"toolsListChanged": true},
                                "_meta": {"io.modelcontextprotocol/subscriptionId": id},
                            },
                        });
                        let pushed = tokio_stream::wrappers::UnboundedReceiverStream::new(pushed);
                        let stream = tokio_stream::once(ack)
                            .chain(pushed)
                            .map(|frame| Ok::<_, std::io::Error>(Bytes::from(format!(
                                "data: {frame}\n\n"
                            ))));
                        return Ok::<_, OpaqueError>(
                            Response::builder()
                                .header(CONTENT_TYPE, MIME_TEXT_EVENT_STREAM)
                                .body(Body::from_stream(stream))
                                .unwrap(),
                        );
                    }
                    Some("tools/list") => json!({"jsonrpc": "2.0", "id": id, "result": {
                        "resultType": "complete",
                        "ttlMs": 60_000,
                        "cacheScope": "public",
                        "tools": [{"name": "t", "inputSchema": {
                            "type": "object",
                            "properties": {"region": {"type": "string", "x-mcp-header": header}},
                        }}],
                    }}),
                    _ if headers.get(format!("mcp-param-{}", header.to_lowercase())).is_none() => {
                        let refusal = json!({"jsonrpc": "2.0", "id": id, "error": {
                            "code": -32020,
                            "message": "Header mismatch",
                        }});
                        return Ok(json_response(400, &refusal));
                    }
                    _ if body["params"].get("inputResponses").is_none() => {
                        json!({"jsonrpc": "2.0", "id": id, "result": {
                            "resultType": "input_required",
                            "inputRequests": {"roots": {"method": "roots/list"}},
                        }})
                    }
                    _ => json!({"jsonrpc": "2.0", "id": id, "result": {
                        "resultType": "complete",
                        "content": [{"type": "text", "text": "ok"}],
                    }}),
                };
                Ok(json_response(200, &answer))
            }
        })
        .boxed()
        };
    let (entered, resume) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let mut options = options(Recorder::new().0);
    options.handler = Arc::new(Pausing {
        entered: Arc::clone(&entered),
        resume: Arc::clone(&resume),
    });
    let session = connect_with_transport(mock(client)?, options).await?;
    let stateless = session.shared().stateless.as_ref().unwrap();
    until("the stream to be granted", || {
        stateless.listening.borrow().granted.is_some()
    })
    .await;

    let call = tokio::spawn({
        let session = session.clone();
        async move {
            let arguments = serde_json::from_value(json!({"region": "eu"}))?;
            session.call_tool("t", Some(arguments)).await
        }
    });
    entered.notified().await;
    renamed.store(true, Ordering::SeqCst);
    let changed = json!({
        "jsonrpc": "2.0",
        "method": "notifications/tools/list_changed",
        "params": {"_meta": {"io.modelcontextprotocol/subscriptionId": *listen_id.lock().unwrap()}},
    });
    push.send(changed)?;
    until_async("the catalog to be invalidated", || async {
        session.tools().await.is_none()
    })
    .await;
    session.list_tools().await?;
    resume.notify_one();
    assert_eq!(text(call.await??), "ok");
    session.disconnect().await?;
    Ok(())
}

/// MOCKED: an HTTP server that opens listen streams and never acknowledges them.
#[tokio::test]
async fn a_subscribe_withdrawn_by_an_unsubscribe_ends_at_once() -> TestResult {
    let client = service_fn(move |request: Request| async move {
        let (_, body) = body_of(request).await;
        let id = &body["id"];
        let answer = match body["method"].as_str() {
            Some("server/discover") => {
                let mut discovered = discovered(id);
                discovered["result"]["capabilities"] = json!({"resources": {"subscribe": true}});
                discovered
            }
            Some("subscriptions/listen") => {
                let silent = tokio_stream::pending::<Result<Bytes, std::io::Error>>();
                return Ok::<_, OpaqueError>(
                    Response::builder()
                        .header(CONTENT_TYPE, MIME_TEXT_EVENT_STREAM)
                        .body(Body::from_stream(silent))
                        .unwrap(),
                );
            }
            _ => json!({"jsonrpc": "2.0", "id": id, "result": {"resultType": "complete"}}),
        };
        Ok(json_response(200, &answer))
    })
    .boxed();
    let session = connect_with_transport(mock(client)?, options(Recorder::new().0)).await?;
    let stateless = session.shared().stateless.as_ref().unwrap();

    let attempt = tokio::spawn({
        let session = session.clone();
        async move { session.subscribe_resource("file:///a").await }
    });
    until("the attempt to be pending", || {
        let subscribed = stateless.subscriptions.borrow();
        subscribed
            .get("file:///a")
            .is_some_and(|interest| !interest.pending.is_empty())
    })
    .await;
    session.unsubscribe_resource("file:///a").await?;
    let withdrawn = tokio::time::timeout(Duration::from_secs(1), attempt).await??;
    std::assert_matches!(withdrawn, Err(GuestError::MethodNotSupported(_)));
    session.disconnect().await?;
    Ok(())
}

#[derive(Default)]
struct Recovery {
    initialized: AtomicUsize,
    pause_authorization: AtomicBool,
    entered: Notify,
    resume: Notify,
    calls: StdMutex<Vec<String>>,
}

impl Recovery {
    async fn pause(&self) {
        self.entered.notify_one();
        self.resume.notified().await;
    }

    async fn connect(self: &Arc<Self>, expire_second: bool) -> TestResult<McpSession> {
        let server = Arc::clone(self);
        let client = service_fn(move |request: Request| {
            let server = Arc::clone(&server);
            async move {
                let (headers, body) = body_of(request).await;
                let id = &body["id"];
                let session = super::header_value(&headers, "mcp-session-id");
                let result = match body["method"].as_str() {
                    Some("initialize") => {
                        let index = server.initialized.fetch_add(1, Ordering::SeqCst);
                        if index == 1 && !expire_second {
                            server.pause().await;
                        }
                        let id = ["one", "two", "three"][index];
                        return Ok::<_, OpaqueError>(
                            super::super::tests::initialize_http_response(id),
                        );
                    }
                    Some("ping") if session == Some("one") => {
                        return Ok(json_response(404, &Value::Null));
                    }
                    Some("ping") => json!({}),
                    Some("tools/list") => json!({"tools": []}),
                    Some("tools/call") => {
                        let session = session.unwrap();
                        server.calls.lock().unwrap().push(session.to_owned());
                        if expire_second && session == "two" {
                            return Ok(json_response(404, &Value::Null));
                        }
                        json!({"content": []})
                    }
                    _ => return Ok(Response::builder().status(202).body(Body::empty()).unwrap()),
                };
                Ok(json_response(
                    200,
                    &json!({"jsonrpc": "2.0", "id": id, "result": result}),
                ))
            }
        })
        .boxed();
        let mut options = options(Recorder::new().0);
        options.protocol.sessions_only = true;
        let config = HttpClientConfig {
            open_sse_stream: false,
            authorizer: Some(self.clone()),
            ..HttpClientConfig::new(Url::parse("http://localhost:62770/mcp")?)
        };
        Ok(connect_with_transport(HttpTransport::with_client(config, client), options).await?)
    }
}

impl Authorizer for Recovery {
    fn authorization(&self) -> AuthFuture<'_, Option<String>> {
        Box::pin(async {
            if self.pause_authorization.swap(false, Ordering::SeqCst) {
                self.pause().await;
            }
            Ok(None)
        })
    }

    fn unauthorized<'a>(&'a self, _: Option<&'a str>, _: &'a Challenge) -> AuthFuture<'a, bool> {
        Box::pin(std::future::ready(Ok(false)))
    }
}

#[tokio::test]
async fn authorization_finishing_after_disconnect_cannot_post() -> TestResult {
    let auth = Arc::new(Recovery::default());
    let (transport, wire) = transport(
        &server(false),
        HttpTransportConfig::default(),
        Some(auth.clone()),
    )?;
    let mut options = options(Recorder::new().0);
    options.protocol.listen = false;
    let session = connect_with_transport(transport.clone(), options).await?;
    assert!(session.is_stateless());
    auth.pause_authorization.store(true, Ordering::SeqCst);
    let params = Some(json!({"name": "create_item"}));
    let request = JsonRpcRequest::new(2.into(), "tools/call", params);
    let headers = mirrored(&request, Vec::new());
    let message = JsonRpcMessage::Request(request);
    let disconnect = async {
        auth.entered.notified().await;
        session.disconnect().await?;
        auth.resume.notify_one();
        Ok::<_, GuestError>(())
    };
    let post = transport.inner.post(&message, false, &headers, None);
    let (result, disconnected) = tokio::join!(post, disconnect);
    disconnected?;
    assert!(posts(&wire, "tools/call").is_empty());
    std::assert_matches!(result, Err(GuestError::Disconnected));
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_stalled_recovery_post_times_out_and_the_next_request_recovers() -> TestResult {
    let server = Arc::new(Recovery::default());
    let session = server.connect(false).await?;
    let limit = Some(Duration::from_secs(12));
    let ping = session.request_value_with_timeout("ping", None, limit);
    std::assert_matches!(
        ping.await,
        Err(GuestError::Timeout(duration)) if duration == Duration::from_secs(10)
    );
    assert_eq!(server.initialized.load(Ordering::SeqCst), 2);
    session.call_tool("create_item", None).await?;
    assert_eq!(*server.calls.lock().unwrap(), ["three"]);
    session.disconnect().await?;
    Ok(())
}

#[tokio::test]
async fn the_listen_grant_advances_the_open_epoch() -> TestResult {
    let auth = Arc::new(Recovery::default());
    let client = subscribing_server(Arc::new(StdMutex::new(vec!["file:///a"])), true);
    let transport = authorized_mock(client, Some(auth.clone()))?;
    let session = connect_with_transport(transport, options(Recorder::new().0)).await?;
    let mut listening = session
        .shared()
        .stateless
        .as_ref()
        .unwrap()
        .listening
        .subscribe();
    auth.pause_authorization.store(true, Ordering::SeqCst);
    let mut subscribe = Box::pin(session.subscribe_resource("file:///a"));
    assert!(poll_once(&mut subscribe).await.is_pending());
    auth.entered.notified().await;
    let opened = {
        let open = listening.borrow_and_update();
        assert!(open.request.is_some() && open.granted.is_none());
        open.epoch
    };
    auth.resume.notify_one();
    subscribe.await?;
    listening.changed().await?;
    assert!(listening.borrow().granted.is_some());
    assert!(listening.borrow().epoch > opened);
    session.disconnect().await?;
    Ok(())
}

#[tokio::test]
async fn a_call_timed_out_during_recovery_is_never_posted() -> TestResult {
    let server = Arc::new(Recovery::default());
    let session = server.connect(false).await?;
    let waiting = async {
        server.entered.notified().await;
        let params = Some(json!({"name": "create_item"}));
        let timeout = Some(Duration::from_millis(60));
        let call = session.request_value_with_timeout("tools/call", params, timeout);
        std::assert_matches!(call.await, Err(GuestError::Timeout(_)));
        server.resume.notify_one();
    };
    let (ping, ()) = tokio::join!(session.ping(), waiting);
    ping?;
    session.call_tool("create_item", None).await?;
    assert_eq!(*server.calls.lock().unwrap(), ["two"]);
    session.disconnect().await?;
    Ok(())
}

#[tokio::test]
async fn recovery_uses_the_session_sent_after_authorization() -> TestResult {
    let server = Arc::new(Recovery::default());
    let session = server.connect(true).await?;
    server.pause_authorization.store(true, Ordering::SeqCst);
    let recover = async {
        server.entered.notified().await;
        session.ping().await?;
        session.list_tools().await?;
        assert!(session.tools().await.is_some());
        server.resume.notify_one();
        Ok::<_, GuestError>(())
    };
    let (call, recovered) = tokio::join!(session.call_tool("create_item", None), recover);
    recovered?;
    assert_eq!(*server.calls.lock().unwrap(), ["two", "three"]);
    call?;
    assert!(session.tools().await.is_none());
    session.disconnect().await?;
    Ok(())
}

/// MOCKED: a stateful HTTP server whose session is gone when a dropped POST stream resumes.
#[tokio::test]
async fn a_session_lost_on_resume_drops_the_cached_lists() -> TestResult {
    let client = service_fn(move |request: Request| async move {
        let get = request.method() == "GET";
        let resuming = request.headers().contains_key("last-event-id");
        let (_, body) = body_of(request).await;
        let id = &body["id"];
        let status = |status: StatusCode| Response::builder().status(status).body(Body::empty());
        let response = match (get, body["method"].as_str()) {
            (true, _) if resuming => status(StatusCode::NOT_FOUND).unwrap(),
            (true, _) => status(StatusCode::METHOD_NOT_ALLOWED).unwrap(),
            (false, Some("initialize")) => {
                let mut initialized = json_response(
                    200,
                    &json!({"jsonrpc": "2.0", "id": id, "result": {
                        "protocolVersion": "2025-11-25",
                        "capabilities": {"tools": {}},
                        "serverInfo": {"name": "stateful", "version": "1"},
                    }}),
                );
                let session = rama::http::HeaderValue::from_static("session-1");
                initialized.headers_mut().insert("mcp-session-id", session);
                initialized
            }
            (false, Some("tools/list")) => json_response(
                200,
                &json!({"jsonrpc": "2.0", "id": id, "result": {
                    "tools": [{"name": "t", "inputSchema": {"type": "object"}}],
                }}),
            ),
            (false, Some("tools/call")) => Response::builder()
                .header(CONTENT_TYPE, MIME_TEXT_EVENT_STREAM)
                .body(Body::from("id: s:p:1\ndata: \n\nretry: 5\n\n"))
                .unwrap(),
            _ => status(StatusCode::ACCEPTED).unwrap(),
        };
        Ok::<_, OpaqueError>(response)
    })
    .boxed();
    let mut options = options(Recorder::new().0);
    options.default_timeout = Duration::from_secs(1);
    options.protocol.sessions_only = true;
    let session = connect_with_transport(mock(client)?, options).await?;
    assert!(!session.is_stateless());

    session.list_tools().await?;
    assert!(session.tools().await.is_some());
    assert!(session.call_tool("t", None).await.is_err());
    assert!(session.tools().await.is_none());
    session.disconnect().await?;
    Ok(())
}

/// MOCKED: a stateful HTTP server that forgets the session a dropped POST stream resumes on.
#[tokio::test]
async fn a_session_lost_on_resume_is_initialized_again() -> TestResult {
    let initialized = Arc::new(AtomicUsize::new(0));
    let live = Arc::new(StdMutex::new(None::<String>));
    let client = {
        let (initialized, live) = (Arc::clone(&initialized), Arc::clone(&live));
        service_fn(move |request: Request| {
            let (initialized, live) = (Arc::clone(&initialized), Arc::clone(&live));
            async move {
                let get = request.method() == "GET";
                let resuming = request.headers().contains_key("last-event-id");
                let (headers, body) = body_of(request).await;
                let id = &body["id"];
                let presented = headers
                    .get("mcp-session-id")
                    .and_then(|value| value.to_str().ok())
                    .map(str::to_owned);
                let status =
                    |status: StatusCode| Response::builder().status(status).body(Body::empty());
                let method = body["method"].as_str();
                if !get && method != Some("initialize") && presented != *live.lock().unwrap() {
                    return Ok::<_, OpaqueError>(
                        Response::builder()
                            .status(StatusCode::BAD_REQUEST)
                            .body(Body::from("Bad Request: No valid session ID provided"))
                            .unwrap(),
                    );
                }
                let response = match (get, method) {
                    (true, _) if resuming => {
                        *live.lock().unwrap() = None;
                        status(StatusCode::NOT_FOUND).unwrap()
                    }
                    (true, _) => status(StatusCode::METHOD_NOT_ALLOWED).unwrap(),
                    (false, Some("initialize")) => {
                        let nth = initialized.fetch_add(1, Ordering::SeqCst);
                        let session = format!("session-{nth}");
                        *live.lock().unwrap() = Some(session.clone());
                        let mut response = json_response(
                            200,
                            &json!({"jsonrpc": "2.0", "id": id, "result": {
                                "protocolVersion": "2025-11-25",
                                "capabilities": {"tools": {}},
                                "serverInfo": {"name": "stateful", "version": "1"},
                            }}),
                        );
                        let session = rama::http::HeaderValue::from_str(&session).unwrap();
                        response.headers_mut().insert("mcp-session-id", session);
                        response
                    }
                    (false, Some("tools/list")) => json_response(
                        200,
                        &json!({"jsonrpc": "2.0", "id": id, "result": {
                            "tools": [{"name": "t", "inputSchema": {"type": "object"}}],
                        }}),
                    ),
                    (false, Some("tools/call")) => Response::builder()
                        .header(CONTENT_TYPE, MIME_TEXT_EVENT_STREAM)
                        .body(Body::from("id: s:p:1\ndata: \n\nretry: 5\n\n"))
                        .unwrap(),
                    _ => status(StatusCode::ACCEPTED).unwrap(),
                };
                Ok(response)
            }
        })
        .boxed()
    };
    let mut options = options(Recorder::new().0);
    options.default_timeout = Duration::from_secs(1);
    options.protocol.sessions_only = true;
    let session = connect_with_transport(mock(client)?, options).await?;

    assert!(session.call_tool("t", None).await.is_err());
    session.list_tools().await?;
    session.list_tools().await?;
    assert_eq!(initialized.load(Ordering::SeqCst), 2);
    session.disconnect().await?;
    Ok(())
}

/// MOCKED: an HTTP server whose resource listing carries a view policy, with a listen stream.
#[tokio::test]
async fn a_view_loses_its_listing_policy_once_the_listing_expired() -> TestResult {
    const VIEW: &str = "ui://example/view";
    let client = service_fn(move |request: Request| async move {
        let (_, body) = body_of(request).await;
        let id = &body["id"];
        let result = match body["method"].as_str() {
            Some("server/discover") => {
                let mut discovered = discovered(id);
                discovered["result"]["capabilities"] = json!({"resources": {"listChanged": true}});
                return Ok::<_, OpaqueError>(json_response(200, &discovered));
            }
            Some("subscriptions/listen") => return Ok(listening(id, "resourcesListChanged")),
            Some("resources/list") => json!({
                "resultType": "complete",
                "ttlMs": 150,
                "cacheScope": "public",
                "resources": [{
                    "uri": VIEW,
                    "name": "view",
                    "mimeType": "text/html;profile=mcp-app",
                    "_meta": {"ui": {"prefersBorder": true}},
                }],
            }),
            _ => json!({
                "resultType": "complete",
                "contents": [
                    mcp_wire::content::resource::ResourceContent::mcp_app(VIEW, "<p>hi</p>")
                        .to_value()
                ],
            }),
        };
        let answer = json!({"jsonrpc": "2.0", "id": id, "result": result});
        Ok(json_response(200, &answer))
    })
    .boxed();
    let session = connect_with_transport(mock(client)?, options(Recorder::new().0)).await?;
    let unset = crate::protocol::UiResourceMeta::default();

    until_async("the listing to be cached", || async {
        let listed = session.list_ui_resources().await.is_ok();
        listed && session.read_ui_resource(VIEW).await.unwrap().ui != unset
    })
    .await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(session.read_ui_resource(VIEW).await?.ui, unset);
    session.disconnect().await?;
    Ok(())
}

/// MOCKED: an HTTP server answering a call with header refusals mcp-host does not send.
#[tokio::test]
async fn only_an_addressed_400_header_refusal_is_listed_and_retried() -> TestResult {
    let posted = Arc::new(StdMutex::new(Vec::<String>::new()));
    let seen = Arc::clone(&posted);
    let client = service_fn(move |request: Request| {
        let seen = Arc::clone(&seen);
        async move {
            let (_, body) = body_of(request).await;
            let id = &body["id"];
            let method = body["method"].as_str().unwrap_or_default().to_owned();
            seen.lock().unwrap().push(method.clone());
            let refusal = |id: Value| {
                let mut refusal = json!({"jsonrpc": "2.0", "id": id, "error": {
                    "code": -32020,
                    "message": "Header mismatch: Mcp-Param-Region header is required",
                }});
                if refusal["id"].is_null() {
                    refusal.as_object_mut().unwrap().remove("id");
                }
                refusal
            };
            let answer = match (method.as_str(), body["params"]["name"].as_str()) {
                ("server/discover", _) => discovered(id),
                ("tools/call", Some("unaddressed")) => refusal(Value::Null),
                ("tools/call", Some("unaddressed-400")) => {
                    return Ok::<_, OpaqueError>(json_response(400, &refusal(Value::Null)));
                }
                ("tools/call", _) => refusal(id.clone()),
                _ => json!({"jsonrpc": "2.0", "id": id, "result": {
                    "resultType": "complete", "tools": [],
                }}),
            };
            Ok(json_response(200, &answer))
        }
    })
    .boxed();
    let session = connect_with_transport(mock(client)?, options(Recorder::new().0)).await?;

    for tool in ["unaddressed", "unaddressed-400", "addressed-200"] {
        let refused = session.call_tool(tool, None).await;
        std::assert_matches!(
            refused,
            Err(GuestError::Protocol(_) | GuestError::Http(_)),
            "{tool}"
        );
    }
    let count = |method: &str| {
        let posted = posted.lock().unwrap();
        posted.iter().filter(|posted| *posted == method).count()
    };
    assert_eq!((count("tools/call"), count("tools/list")), (3, 0));
    session.disconnect().await?;
    Ok(())
}

/// MOCKED: an HTTP server refusing a header with a message in its own words.
#[tokio::test]
async fn a_header_refusal_is_recognised_by_status_code_and_id_not_its_wording() -> TestResult {
    let posted = Arc::new(StdMutex::new(Vec::<String>::new()));
    let seen = Arc::clone(&posted);
    let client = service_fn(move |request: Request| {
        let seen = Arc::clone(&seen);
        async move {
            let (headers, body) = body_of(request).await;
            let id = &body["id"];
            let method = body["method"].as_str().unwrap_or_default().to_owned();
            seen.lock().unwrap().push(method.clone());
            let ok = |result: Value| json!({"jsonrpc": "2.0", "id": id, "result": result});
            let answer = match method.as_str() {
                "server/discover" => discovered(id),
                "tools/list" => ok(json!({"resultType": "complete", "tools": [{
                    "name": "t",
                    "inputSchema": {"type": "object", "properties": {
                        "region": {"type": "string", "x-mcp-header": "Region"},
                    }},
                }]})),
                _ if headers.get("mcp-param-region").is_none() => {
                    let refusal = json!({"jsonrpc": "2.0", "id": id, "error": {
                        "code": -32020, "message": "Kopfzeile Region fehlt",
                    }});
                    return Ok::<_, OpaqueError>(json_response(400, &refusal));
                }
                _ => ok(json!({"resultType": "complete", "content": []})),
            };
            Ok(json_response(200, &answer))
        }
    })
    .boxed();
    let session = connect_with_transport(mock(client)?, options(Recorder::new().0)).await?;

    let arguments = serde_json::from_value(json!({"region": "eu"}))?;
    session.call_tool("t", Some(arguments)).await?;
    let posted = posted.lock().unwrap().clone();
    assert_eq!(posted[1..], ["tools/call", "tools/list", "tools/call"]);
    session.disconnect().await?;
    Ok(())
}

/// MOCKED: an HTTP server listing a tool whose two arguments claim one header.
#[tokio::test]
async fn a_tool_with_conflicting_header_annotations_is_not_listed() -> TestResult {
    let client = service_fn(move |request: Request| async move {
        let (_, body) = body_of(request).await;
        let id = &body["id"];
        let tool = |name: &str, second: &str| {
            json!({"name": name, "inputSchema": {"type": "object", "properties": {
                "a": {"type": "string", "x-mcp-header": "Region"},
                "b": {"type": "string", "x-mcp-header": second},
            }}})
        };
        let answer = match body["method"].as_str() {
            Some("server/discover") => discovered(id),
            _ => json!({"jsonrpc": "2.0", "id": id, "result": {
                "resultType": "complete",
                "tools": [
                    tool("sound", "Zone"),
                    tool("conflicting", "region"),
                    json!({"name": "numeric", "inputSchema": {"type": "object", "properties": {
                        "n": {"type": "number", "x-mcp-header": "N"},
                    }}}),
                ],
            }}),
        };
        Ok::<_, OpaqueError>(json_response(200, &answer))
    })
    .boxed();
    let session = connect_with_transport(mock(client)?, options(Recorder::new().0)).await?;

    let listed = session.list_tools().await?;
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].name, "sound");
    let raw = session.request_value("tools/list", None).await?;
    assert_eq!(raw["tools"].as_array().map(Vec::len), Some(1));
    session.disconnect().await?;
    Ok(())
}

/// MOCKED: an HTTP server over its request limit, answering as mcp-host 0.39 does.
#[tokio::test]
async fn a_busy_answer_is_retryable_after_its_delay() -> TestResult {
    let client = service_fn(move |request: Request| async move {
        let (_, body) = body_of(request).await;
        let id = &body["id"];
        if body["method"] == "server/discover" {
            return Ok::<_, OpaqueError>(json_response(200, &discovered(id)));
        }
        let busy = json!({"jsonrpc": "2.0", "id": id, "error": {
            "code": -32000,
            "message": "server request concurrency limit reached",
            "data": {"type": "rate_limit", "code": "rate_limit_exceeded"},
        }});
        let mut response = json_response(503, &busy);
        let delay = "2".parse().unwrap();
        response.headers_mut().insert("retry-after", delay);
        Ok(response)
    })
    .boxed();
    let session = connect_with_transport(mock(client)?, options(Recorder::new().0)).await?;

    let busy = session.call_tool("echo", None).await.unwrap_err();
    std::assert_matches!(busy, GuestError::Server { code: -32000, .. });
    assert!(busy.is_retryable());
    assert_eq!(busy.retry_after(), Some(Duration::from_secs(2)));
    session.disconnect().await?;
    Ok(())
}

/// MOCKED: a stateful HTTP server that forgets its session once.
#[tokio::test]
async fn session_recovery_asks_the_hook_again_for_initialize() -> TestResult {
    let initialized = Arc::new(StdMutex::new(Vec::<Value>::new()));
    let seen = Arc::clone(&initialized);
    let expired = Arc::new(AtomicBool::new(false));
    let client = service_fn(move |request: Request| {
        let (seen, expired) = (Arc::clone(&seen), Arc::clone(&expired));
        async move {
            let (_, body) = body_of(request).await;
            let id = &body["id"];
            let answer = match body["method"].as_str() {
                Some("initialize") => {
                    seen.lock().unwrap().push(body["params"]["_meta"].clone());
                    let mut response = json_response(
                        200,
                        &json!({
                            "jsonrpc": "2.0", "id": id, "result": {
                                "protocolVersion": "2025-11-25",
                                "capabilities": {},
                                "serverInfo": {"name": "stateful", "version": "1"},
                            },
                        }),
                    );
                    let session = "s-1".parse().unwrap();
                    response.headers_mut().insert("mcp-session-id", session);
                    return Ok::<_, OpaqueError>(response);
                }
                Some("tools/list") if !expired.swap(true, Ordering::SeqCst) => {
                    return Ok(json_response(404, &json!({"error": "no session"})));
                }
                Some("tools/list") => json!({"jsonrpc": "2.0", "id": id, "result": {"tools": []}}),
                Some(method) if method.starts_with("notifications/") => {
                    return Ok(Response::builder().status(202).body(Body::empty()).unwrap());
                }
                _ => return Ok(json_response(404, &json!({"error": "unknown"}))),
            };
            Ok(json_response(200, &answer))
        }
    })
    .boxed();
    let scope = Arc::new(AtomicUsize::new(0));
    let current = Arc::clone(&scope);
    let mut options = options(Recorder::new().0);
    options.protocol.listen = false;
    options.protocol.request_meta = Some(Arc::new(move |_| {
        serde_json::from_value(json!({TRACE_KEY: current.load(Ordering::SeqCst)})).ok()
    }));
    let config = HttpClientConfig {
        open_sse_stream: false,
        ..HttpClientConfig::new(Url::parse("http://localhost:62770/mcp")?)
    };
    let transport = HttpTransport::with_client(config, client);
    let session = connect_with_transport(transport, options).await?;
    assert!(!session.is_stateless());

    scope.store(1, Ordering::SeqCst);
    session.list_tools().await?;
    assert_eq!(
        *initialized.lock().unwrap(),
        [json!({TRACE_KEY: 0}), json!({TRACE_KEY: 1})]
    );
    session.disconnect().await?;
    Ok(())
}

#[tokio::test]
async fn a_client_notification_is_refused_visibly_and_not_posted() -> TestResult {
    let (session, wire) = connect(&server(false), Recorder::new().0).await?;
    let unsent = session
        .notify_value("notifications/roots/list_changed", None)
        .await;
    std::assert_matches!(
        unsent,
        Err(GuestError::MethodNotSupported(message)) if message.contains("no client notifications")
    );
    assert!(posts(&wire, "notifications/roots/list_changed").is_empty());
    session.disconnect().await?;
    Ok(())
}

#[tokio::test]
async fn an_unanswered_probe_post_gives_way_to_initialize() -> TestResult {
    let (transport, wire) = transport(&server(true), HttpTransportConfig::default(), None)?;
    wire.hang_discover.store(true, Ordering::SeqCst);
    let mut options = options(Recorder::new().0);
    options.default_timeout = Duration::from_secs(2);
    let session = connect_with_transport(transport.clone(), options).await?;

    assert!(!session.is_stateless());
    assert_eq!(posts(&wire, "initialize")[0].status, 200);
    assert!(transport.inner.exchanges().is_empty());
    session.disconnect().await?;
    Ok(())
}

/// MOCKED: the HTTP server; mcp-host never answers one request with another's id.
#[tokio::test]
async fn a_response_with_another_requests_id_fails_its_own_exchange() -> TestResult {
    let waiting = Arc::new(StdMutex::new(None::<Value>));
    let release = Arc::new(Notify::new());
    let (held, freed) = (Arc::clone(&waiting), Arc::clone(&release));
    let client = service_fn(move |request: Request| {
        let (held, freed) = (Arc::clone(&held), Arc::clone(&freed));
        async move {
            let bytes = request.into_body().collect().await.unwrap().to_bytes();
            let body: Value = serde_json::from_slice(&bytes).unwrap();
            let answer = |id: &Value, text: &str| {
                json!({"jsonrpc": "2.0", "id": id, "result": {
                    "resultType": "complete",
                    "content": [{"type": "text", "text": text}],
                }})
            };
            let answer = match (body["method"].as_str(), body["params"]["name"].as_str()) {
                (Some("server/discover"), _) => json!({
                    "jsonrpc": "2.0",
                    "id": body["id"],
                    "result": crate::stateless::test_host::Scripted::discovered(),
                }),
                (_, Some("b")) => {
                    *held.lock().unwrap() = Some(body["id"].clone());
                    freed.notified().await;
                    answer(&body["id"], "for-b")
                }
                _ => {
                    let other = held.lock().unwrap().clone().unwrap();
                    answer(&other, "for-a")
                }
            };
            Ok::<_, OpaqueError>(
                Response::builder()
                    .header(CONTENT_TYPE, MIME_APPLICATION_JSON)
                    .body(Body::from(answer.to_string()))
                    .unwrap(),
            )
        }
    })
    .boxed();
    let config = HttpClientConfig::new(Url::parse("http://localhost:62770/mcp")?);
    let transport = HttpTransport::with_client(config, client);
    let session = connect_with_transport(transport, options(Recorder::new().0)).await?;

    let caller = session.clone();
    let b = tokio::spawn(async move { caller.call_tool("b", None).await });
    until("b to be in flight", || waiting.lock().unwrap().is_some()).await;
    let a = session.call_tool("a", None).await;
    std::assert_matches!(
        a,
        Err(GuestError::Protocol(message)) if message.contains("not addressed to it")
    );
    release.notify_one();
    assert_eq!(text(b.await??), "for-b");
    session.disconnect().await?;
    Ok(())
}

/// MOCKED: an HTTP server that never answers, to hold each POST in flight.
#[tokio::test]
async fn a_dropped_caller_leaves_no_post_in_flight_whenever_it_drops() -> TestResult {
    struct InFlight(Arc<AtomicUsize>);
    impl Drop for InFlight {
        fn drop(&mut self) {
            self.0.fetch_sub(1, Ordering::SeqCst);
        }
    }
    let in_flight = Arc::new(AtomicUsize::new(0));
    let flying = Arc::clone(&in_flight);
    let client = service_fn(move |request: Request| {
        let flying = Arc::clone(&flying);
        async move {
            let (_, body) = body_of(request).await;
            if body["method"] == "server/discover" {
                return Ok::<_, OpaqueError>(json_response(200, &discovered(&body["id"])));
            }
            flying.fetch_add(1, Ordering::SeqCst);
            let _held = InFlight(flying);
            std::future::pending().await
        }
    })
    .boxed();
    let transport = mock(client)?;
    let session = connect_with_transport(transport.clone(), options(Recorder::new().0)).await?;

    for round in 0..48 {
        let caller = session.clone();
        let hanging = tokio::spawn(async move { caller.request_value("hang", None).await });
        for _ in 0..round % 6 {
            tokio::task::yield_now().await;
        }
        hanging.abort();
        assert!(hanging.await.unwrap_err().is_cancelled());
    }
    until("every exchange to stop", || {
        in_flight.load(Ordering::SeqCst) == 0 && transport.inner.exchanges().is_empty()
    })
    .await;
    session.disconnect().await?;
    Ok(())
}

#[tokio::test]
async fn a_caller_dropped_while_its_request_is_queued_posts_nothing() -> TestResult {
    let server = server(false);
    let (session, wire) = connect(&server, Recorder::new().0).await?;
    let broadcaster = server.broadcaster();
    until("the listen stream", || {
        broadcaster.broadcast(ListChanged::Tools) > 0
    })
    .await;

    for round in 0..8 {
        let held = session.shared().tools.hold().await;
        broadcaster.broadcast(ListChanged::Tools);
        loop {
            let probe = session.notify_value("notifications/probe", None);
            if tokio::time::timeout(Duration::from_millis(20), probe)
                .await
                .is_err()
            {
                break;
            }
        }
        let method = format!("hang-{round}");
        let caller = session.clone();
        let queued = method.clone();
        let hanging = tokio::spawn(async move { caller.request_value(queued, None).await });
        tokio::time::sleep(Duration::from_millis(10)).await;
        hanging.abort();
        assert!(hanging.await.unwrap_err().is_cancelled());

        drop(held);
        session.ping().await?;
        assert!(posts(&wire, &method).is_empty(), "round {round}");
    }
    session.disconnect().await?;
    Ok(())
}

#[tokio::test]
async fn refusals_keep_their_json_rpc_code_whatever_the_status() -> TestResult {
    let (session, wire) = connect(&server(false), Recorder::new().0).await?;

    let unknown_tool = session.call_tool("nope", None).await;
    std::assert_matches!(unknown_tool, Err(GuestError::Server { code: -32602, .. }));
    let unknown_method = session.request_value("nope/nope", None).await;
    std::assert_matches!(unknown_method, Err(GuestError::Server { code: -32601, .. }));
    assert_eq!(posts(&wire, "tools/call")[0].status, 400);
    assert_eq!(posts(&wire, "nope/nope")[0].status, 404);
    session.disconnect().await?;
    Ok(())
}

#[tokio::test]
async fn input_required_is_retried_over_http_with_its_state() -> TestResult {
    let (handler, mut events) = Recorder::new();
    let (session, wire) = connect(&server(false), handler).await?;

    let launched = session.call_tool("launch", None).await?;
    assert_eq!(text(launched), "launched apollo from file:///workspace");
    assert_eq!(
        next(&mut events).await,
        Seen::Elicitation("Codename?".into())
    );
    assert_eq!(next(&mut events).await, Seen::Roots);
    let calls = posts(&wire, "tools/call");
    assert_eq!(calls.len(), 3);
    assert!(calls[0].body["params"].get("requestState").is_none());
    assert!(calls[1].body["params"]["requestState"].is_string());
    assert_ne!(
        calls[1].body["params"]["requestState"],
        calls[2].body["params"]["requestState"]
    );
    session.disconnect().await?;
    Ok(())
}

#[tokio::test]
async fn progress_and_logs_arrive_on_the_response_stream() -> TestResult {
    let (handler, mut events) = Recorder::new();
    let (session, wire) = connect(&server(false), handler).await?;

    session.set_logging_level("info").await?;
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
    assert!(posts(&wire, "logging/setLevel").is_empty());
    session.disconnect().await?;
    Ok(())
}

#[tokio::test]
async fn list_changes_arrive_on_a_listen_stream_that_reopens() -> TestResult {
    let server = server(false);
    let (handler, mut events) = Recorder::new();
    let (session, wire) = connect(&server, handler).await?;
    let broadcaster = server.broadcaster();

    until("the listen stream", || {
        broadcaster.broadcast(ListChanged::Tools) > 0
    })
    .await;
    assert_eq!(next(&mut events).await, Seen::ToolsListChanged);
    let listen = &posts(&wire, "subscriptions/listen")[0];
    assert_eq!(header(listen, "mcp-method"), Some("subscriptions/listen"));
    assert!(
        wire.seen
            .lock()
            .unwrap()
            .iter()
            .all(|seen| seen.http_method == "POST")
    );

    while events.try_recv().is_ok() {}
    server.close_subscriptions();
    until("the stream to reopen", || {
        posts(&wire, "subscriptions/listen").len() == 2
    })
    .await;
    until("the reopened stream", || {
        broadcaster.broadcast(ListChanged::Tools) > 0
    })
    .await;
    assert_eq!(next(&mut events).await, Seen::ToolsListChanged);

    session.subscribe_resource("file:///notes").await?;
    until("the subscription", || {
        posts(&wire, "subscriptions/listen").len() == 3
    })
    .await;
    assert!(posts(&wire, "notifications/cancelled").is_empty());
    loop {
        server.notify_resource_updated("file:///notes");
        match tokio::time::timeout(Duration::from_millis(50), events.recv()).await {
            Ok(Some(Seen::ResourceUpdated(uri))) => break assert_eq!(uri, "file:///notes"),
            Ok(Some(_)) | Err(_) => {}
            Ok(None) => panic!("the handler is gone"),
        }
    }
    session.disconnect().await?;
    Ok(())
}

#[tokio::test]
async fn a_dropped_listen_stream_is_reopened() -> TestResult {
    let server = server(false);
    let (transport, wire) = transport(&server, HttpTransportConfig::default(), None)?;
    wire.cut_listen.store(true, Ordering::SeqCst);
    let (handler, mut events) = Recorder::new();
    let session = connect_with_transport(transport, options(handler)).await?;

    until("the stream to reopen", || {
        posts(&wire, "subscriptions/listen").len() == 2
    })
    .await;
    let broadcaster = server.broadcaster();
    until("the reopened stream", || {
        broadcaster.broadcast(ListChanged::Tools) > 0
    })
    .await;
    assert_eq!(next(&mut events).await, Seen::ToolsListChanged);
    session.disconnect().await?;
    Ok(())
}

#[tokio::test]
async fn a_timed_out_request_is_cancelled_by_dropping_its_response() -> TestResult {
    let server = server(false);
    let (transport, wire) = transport(&server, HttpTransportConfig::default(), None)?;
    let mut options = options(Recorder::new().0);
    options.protocol.listen = false;
    let session = connect_with_transport(transport, options).await?;
    let broadcaster = server.broadcaster();

    let caller = session.clone();
    let listening = tokio::spawn(async move {
        let filter = json!({"notifications": {"toolsListChanged": true}});
        caller
            .request_value_with_timeout(
                "subscriptions/listen",
                Some(filter),
                Some(Duration::from_millis(300)),
            )
            .await
    });
    until("the stream", || {
        broadcaster.broadcast(ListChanged::Tools) > 0
    })
    .await;
    std::assert_matches!(listening.await?, Err(GuestError::Timeout(_)));
    until("the server to see the drop", || {
        broadcaster.broadcast(ListChanged::Tools) == 0
    })
    .await;
    assert!(posts(&wire, "notifications/cancelled").is_empty());
    session.ping().await?;
    session.disconnect().await?;
    Ok(())
}

struct Rotating(AtomicUsize);

impl Authorizer for Rotating {
    fn authorization(&self) -> AuthFuture<'_, Option<String>> {
        numbered_token(&self.0)
    }

    fn unauthorized<'a>(
        &'a self,
        _rejected: Option<&'a str>,
        _challenge: &'a Challenge,
    ) -> AuthFuture<'a, bool> {
        Box::pin(async move { Ok(self.0.fetch_add(1, Ordering::SeqCst) == 1) })
    }
}

#[tokio::test]
async fn the_authorizer_refreshes_a_stateless_request_once() -> TestResult {
    let authorizer = Arc::new(Rotating(AtomicUsize::new(1)));
    let (transport, wire) =
        transport(&server(false), bearer("token-2")?, Some(authorizer.clone()))?;
    let session = connect_with_transport(transport, options(Recorder::new().0)).await?;
    assert!(session.is_stateless());
    session.list_tools().await?;

    let statuses: Vec<u16> = wire
        .seen
        .lock()
        .unwrap()
        .iter()
        .filter(|seen| seen.body["method"] != "subscriptions/listen")
        .map(|seen| seen.status)
        .collect();
    assert_eq!(statuses, [401, 200, 200]);
    assert_eq!(authorizer.0.load(Ordering::SeqCst), 2);
    session.disconnect().await?;
    Ok(())
}

#[tokio::test]
async fn a_probe_denied_by_a_gateway_falls_back_and_asks_the_authorizer_once() -> TestResult {
    let authorizer = Arc::new(Rotating(AtomicUsize::new(1)));
    let (denied, wire) = transport(&server(false), bearer("token-2")?, Some(authorizer.clone()))?;
    wire.deny_discover.store(true, Ordering::SeqCst);
    let session = connect_with_transport(denied, options(Recorder::new().0)).await?;
    assert!(!session.is_stateless());
    assert_eq!(posts(&wire, "server/discover").len(), 2);
    assert_eq!(posts(&wire, "initialize")[0].status, 200);
    assert_eq!(authorizer.0.load(Ordering::SeqCst), 2);
    session.disconnect().await?;

    let authorizer = Arc::new(Rotating(AtomicUsize::new(1)));
    let (refusing, wire) = transport(&server(false), bearer("token-9")?, Some(authorizer.clone()))?;
    let refused = connect_with_transport(refusing, options(Recorder::new().0)).await;
    std::assert_matches!(refused.err(), Some(GuestError::Unauthorized(_)));
    assert_eq!(posts(&wire, "server/discover").len(), 2);
    assert_eq!(posts(&wire, "initialize").len(), 1);
    assert_eq!(authorizer.0.load(Ordering::SeqCst), 2);
    Ok(())
}

struct Slow {
    token: AtomicUsize,
    asked: AtomicUsize,
    delay: Duration,
    dropped: Arc<AtomicBool>,
}

struct Mark(Arc<AtomicBool>);

impl Drop for Mark {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

impl Authorizer for Slow {
    fn authorization(&self) -> AuthFuture<'_, Option<String>> {
        numbered_token(&self.token)
    }

    fn unauthorized<'a>(
        &'a self,
        _rejected: Option<&'a str>,
        _challenge: &'a Challenge,
    ) -> AuthFuture<'a, bool> {
        Box::pin(async move {
            self.asked.fetch_add(1, Ordering::SeqCst);
            let _ending = Mark(Arc::clone(&self.dropped));
            tokio::time::sleep(self.delay).await;
            self.token.store(2, Ordering::SeqCst);
            Ok(true)
        })
    }
}

fn slow(delay: Duration) -> Arc<Slow> {
    Arc::new(Slow {
        token: AtomicUsize::new(1),
        asked: AtomicUsize::new(0),
        delay,
        dropped: Arc::default(),
    })
}

fn bearer(token: &str) -> TestResult<HttpTransportConfig> {
    Ok(HttpTransportConfig {
        bearer_auth: Some(HttpBearerAuthConfig::new(token, "tester")?.into()),
        ..HttpTransportConfig::default()
    })
}

#[tokio::test]
async fn a_refresh_outlasting_the_probe_is_shared_with_initialize() -> TestResult {
    let authorizer = slow(Duration::from_millis(800));
    let host = transport(&server(false), bearer("token-2")?, Some(authorizer.clone()))?;
    let mut options = options(Recorder::new().0);
    options.default_timeout = Duration::from_secs(2);
    let session = connect_with_transport(host.0, options).await?;

    assert!(!session.is_stateless());
    assert_eq!(authorizer.asked.load(Ordering::SeqCst), 1);
    assert_eq!(posts(&host.1, "initialize").last().unwrap().status, 200);
    session.disconnect().await?;
    Ok(())
}

#[tokio::test]
async fn no_refresh_outlives_a_failed_connect() -> TestResult {
    let authorizer = slow(Duration::from_secs(30));
    let host = transport(&server(false), bearer("token-2")?, Some(authorizer.clone()))?;
    let mut options = options(Recorder::new().0);
    options.default_timeout = Duration::from_millis(400);
    let failed = connect_with_transport(host.0, options).await;

    std::assert_matches!(failed.err(), Some(GuestError::Timeout(_)));
    assert_eq!(authorizer.asked.load(Ordering::SeqCst), 1);
    until("the refresh to stop", || {
        authorizer.dropped.load(Ordering::SeqCst)
    })
    .await;
    Ok(())
}

#[tokio::test]
async fn no_refresh_starts_once_the_transport_closed() -> TestResult {
    let authorizer = slow(Duration::from_secs(30));
    let (transport, _) = transport(&server(false), bearer("token-2")?, Some(authorizer.clone()))?;
    transport.inner.force_shutdown_inner().await?;

    let refusal = (Some("Bearer token-1".to_owned()), Challenge::default());
    assert!(transport.inner.refresh(&refusal, false).is_none());
    assert!(transport.inner.reauthorizing().tasks.is_empty());
    assert_eq!(authorizer.asked.load(Ordering::SeqCst), 0);
    Ok(())
}

struct Stalling(AtomicBool);

impl Authorizer for Stalling {
    fn authorization(&self) -> AuthFuture<'_, Option<String>> {
        Box::pin(async move {
            if self.0.load(Ordering::SeqCst) {
                std::future::pending::<()>().await;
            }
            Ok(Some("Bearer token-1".to_owned()))
        })
    }

    fn unauthorized<'a>(
        &'a self,
        _rejected: Option<&'a str>,
        _challenge: &'a Challenge,
    ) -> AuthFuture<'a, bool> {
        Box::pin(async { Ok(false) })
    }
}

#[tokio::test]
async fn a_stalled_credential_lookup_is_bounded_by_the_call() -> TestResult {
    let authorizer = Arc::new(Stalling(AtomicBool::new(false)));
    let (transport, _) = transport(&server(false), bearer("token-1")?, Some(authorizer.clone()))?;
    let mut options = options(Recorder::new().0);
    options.default_timeout = Duration::from_millis(300);
    let session = connect_with_transport(transport, options).await?;
    authorizer.0.store(true, Ordering::SeqCst);

    let arguments = serde_json::from_value(json!({"value": "hi"}))?;
    let called = tokio::time::timeout(Duration::from_secs(2), session.call_tool("echo", arguments))
        .await
        .map_err(|_| "the call outlived its deadline")?;
    std::assert_matches!(called, Err(GuestError::Timeout(_)));
    let listed = tokio::time::timeout(Duration::from_secs(2), session.list_tools())
        .await
        .map_err(|_| "the list outlived its deadline")?;
    std::assert_matches!(listed, Err(GuestError::Timeout(_)));
    let cached = tokio::time::timeout(Duration::from_secs(2), session.tools())
        .await
        .map_err(|_| "the cache lookup outlived its deadline")?;
    assert!(cached.is_none());
    let _ = session.disconnect().await;
    Ok(())
}

/// MOCKED: an HTTP server whose resource listing carries a view policy, with a listen stream.
#[tokio::test]
async fn a_view_gets_only_the_policy_listed_in_its_own_workspace() -> TestResult {
    const VIEW: &str = "ui://example/view";
    let client = service_fn(move |request: Request| async move {
        let (_, body) = body_of(request).await;
        let id = &body["id"];
        let result = match body["method"].as_str() {
            Some("server/discover") => {
                let mut discovered = discovered(id);
                discovered["result"]["capabilities"] = json!({"resources": {"listChanged": true}});
                return Ok::<_, OpaqueError>(json_response(200, &discovered));
            }
            Some("subscriptions/listen") => return Ok(listening(id, "resourcesListChanged")),
            Some("resources/list") => json!({
                "resultType": "complete",
                "ttlMs": 60_000,
                "cacheScope": "public",
                "resources": [{
                    "uri": VIEW,
                    "name": "view",
                    "mimeType": "text/html;profile=mcp-app",
                    "_meta": {"ui": {"prefersBorder": true}},
                }],
            }),
            _ => json!({
                "resultType": "complete",
                "contents": [
                    mcp_wire::content::resource::ResourceContent::mcp_app(VIEW, "<p>hi</p>")
                        .to_value()
                ],
            }),
        };
        Ok(json_response(
            200,
            &json!({"jsonrpc": "2.0", "id": id, "result": result}),
        ))
    })
    .boxed();
    let read_workspace = Arc::new(StdMutex::new("A"));
    let reading = Arc::clone(&read_workspace);
    let mut options = options(Recorder::new().0);
    options.protocol.request_meta = Some(Arc::new(move |method| {
        let workspace = match method {
            "resources/read" => *reading.lock().unwrap(),
            _ => "A",
        };
        serde_json::from_value(json!({TRACE_KEY: workspace})).ok()
    }));
    let session = connect_with_transport(mock(client)?, options).await?;
    let unset = crate::protocol::UiResourceMeta::default();

    until_async("the listing to be cached", || async {
        let listed = session.list_ui_resources().await.is_ok();
        listed && session.read_ui_resource(VIEW).await.unwrap().ui != unset
    })
    .await;
    *read_workspace.lock().unwrap() = "B";
    assert_eq!(session.read_ui_resource(VIEW).await?.ui, unset);
    session.disconnect().await?;
    Ok(())
}

/// MOCKED: an HTTP server that refuses the first listen stream with 401.
#[tokio::test]
async fn a_listen_stream_refused_once_is_retried() -> TestResult {
    let listens = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&listens);
    let client = service_fn(move |request: Request| {
        let counted = Arc::clone(&counted);
        async move {
            let (_, body) = body_of(request).await;
            let id = &body["id"];
            if body["method"] == "subscriptions/listen" {
                if counted.fetch_add(1, Ordering::SeqCst) == 0 {
                    return Ok::<_, OpaqueError>(
                        Response::builder()
                            .status(StatusCode::UNAUTHORIZED)
                            .header("www-authenticate", r#"Bearer error="invalid_token""#)
                            .body(Body::empty())
                            .unwrap(),
                    );
                }
                return Ok(listening(id, "toolsListChanged"));
            }
            let mut discovered = discovered(id);
            discovered["result"]["capabilities"] = json!({"tools": {"listChanged": true}});
            Ok(json_response(200, &discovered))
        }
    })
    .boxed();
    let authorizer: Arc<dyn Authorizer> = Arc::new(Stalling(AtomicBool::new(false)));
    let session = connect_with_transport(authorized_mock(client, Some(authorizer))?, {
        options(Recorder::new().0)
    })
    .await?;

    until("the stream to be retried", || {
        listens.load(Ordering::SeqCst) >= 2
    })
    .await;
    session.disconnect().await?;
    Ok(())
}

/// MOCKED: a stateful HTTP server that forgets its session once, then lists other tools.
#[tokio::test]
async fn a_recovered_session_lists_afresh() -> TestResult {
    let sessions = Arc::new(AtomicUsize::new(0));
    let expired = Arc::new(AtomicBool::new(false));
    let client = service_fn(move |request: Request| {
        let (sessions, expired) = (Arc::clone(&sessions), Arc::clone(&expired));
        async move {
            let (_, body) = body_of(request).await;
            let id = &body["id"];
            let answer = match body["method"].as_str() {
                Some("initialize") => {
                    sessions.fetch_add(1, Ordering::SeqCst);
                    let mut response = json_response(
                        200,
                        &json!({"jsonrpc": "2.0", "id": id, "result": {
                            "protocolVersion": "2025-11-25",
                            "capabilities": {"tools": {}},
                            "serverInfo": {"name": "stateful", "version": "1"},
                        }}),
                    );
                    response
                        .headers_mut()
                        .insert("mcp-session-id", "s-1".parse().unwrap());
                    return Ok::<_, OpaqueError>(response);
                }
                Some("ping") if !expired.swap(true, Ordering::SeqCst) => {
                    return Ok(json_response(404, &json!({"error": "no session"})));
                }
                Some("ping") => json!({"jsonrpc": "2.0", "id": id, "result": {}}),
                Some("tools/list") => {
                    let name = format!("tool-{}", sessions.load(Ordering::SeqCst));
                    json!({"jsonrpc": "2.0", "id": id, "result": {"tools": [
                        {"name": name, "inputSchema": {"type": "object"}},
                    ]}})
                }
                _ => return Ok(Response::builder().status(202).body(Body::empty()).unwrap()),
            };
            Ok(json_response(200, &answer))
        }
    })
    .boxed();
    let mut options = options(Recorder::new().0);
    options.protocol.sessions_only = true;
    let config = HttpClientConfig {
        open_sse_stream: false,
        ..HttpClientConfig::new(Url::parse("http://localhost:62770/mcp")?)
    };
    let session =
        connect_with_transport(HttpTransport::with_client(config, client), options).await?;

    assert_eq!(session.list_tools().await?[0].name, "tool-1");
    session.ping().await?;
    assert_eq!(session.list_tools().await?[0].name, "tool-2");
    session.disconnect().await?;
    Ok(())
}

/// MOCKED: a stateful HTTP server that forgets its session and refuses the recovery.
#[tokio::test]
async fn a_lost_session_serves_no_cached_list() -> TestResult {
    let initialized = Arc::new(AtomicUsize::new(0));
    let listed = Arc::new(AtomicUsize::new(0));
    let (initializing, listing) = (Arc::clone(&initialized), Arc::clone(&listed));
    let client = service_fn(move |request: Request| {
        let (initialized, listed) = (Arc::clone(&initializing), Arc::clone(&listing));
        async move {
            let (_, body) = body_of(request).await;
            let id = &body["id"];
            let answer = match body["method"].as_str() {
                Some("initialize") if initialized.fetch_add(1, Ordering::SeqCst) == 1 => {
                    return Ok::<_, OpaqueError>(json_response(500, &json!({"error": "down"})));
                }
                Some("initialize") => {
                    let mut response = json_response(
                        200,
                        &json!({"jsonrpc": "2.0", "id": id, "result": {
                            "protocolVersion": "2025-11-25",
                            "capabilities": {"tools": {}},
                            "serverInfo": {"name": "stateful", "version": "1"},
                        }}),
                    );
                    response
                        .headers_mut()
                        .insert("mcp-session-id", "s-1".parse().unwrap());
                    return Ok(response);
                }
                Some("ping") => return Ok(json_response(404, &json!({"error": "no session"}))),
                Some("tools/list") => {
                    listed.fetch_add(1, Ordering::SeqCst);
                    json!({"jsonrpc": "2.0", "id": id, "result": {"tools": []}})
                }
                _ => return Ok(Response::builder().status(202).body(Body::empty()).unwrap()),
            };
            Ok(json_response(200, &answer))
        }
    })
    .boxed();
    let mut options = options(Recorder::new().0);
    options.protocol.sessions_only = true;
    let config = HttpClientConfig {
        open_sse_stream: false,
        ..HttpClientConfig::new(Url::parse("http://localhost:62770/mcp")?)
    };
    let session =
        connect_with_transport(HttpTransport::with_client(config, client), options).await?;

    session.list_tools().await?;
    assert!(session.ping().await.is_err());
    let _ = session.list_tools().await;
    assert_eq!(listed.load(Ordering::SeqCst), 2);
    let _ = session.disconnect().await;
    Ok(())
}

/// MOCKED: a stateful HTTP server that never finishes `initialize` and stalls the DELETE.
#[tokio::test]
async fn a_connect_that_times_out_returns_on_time() -> TestResult {
    let client = service_fn(move |request: Request| async move {
        if request.method() == rama::http::Method::DELETE {
            std::future::pending::<()>().await;
        }
        let stalled = tokio_stream::pending::<Result<Bytes, std::io::Error>>();
        Ok::<_, OpaqueError>(
            Response::builder()
                .header(CONTENT_TYPE, MIME_TEXT_EVENT_STREAM)
                .header("mcp-session-id", "s-1")
                .body(Body::from_stream(stalled))
                .unwrap(),
        )
    })
    .boxed();
    let mut options = options(Recorder::new().0);
    options.protocol.sessions_only = true;
    options.default_timeout = Duration::from_millis(300);

    let connecting = connect_with_transport(mock(client)?, options);
    let failed = tokio::time::timeout(Duration::from_secs(2), connecting)
        .await
        .map_err(|_| "connect outlived its timeout")?;
    std::assert_matches!(failed.err(), Some(GuestError::Timeout(_)));
    Ok(())
}

/// MOCKED: a stateful HTTP server that refuses requests without its session id.
#[tokio::test]
async fn a_stateful_connection_keeps_its_session_whatever_meta_a_request_forwards() -> TestResult {
    let client = service_fn(move |request: Request| async move {
        let (headers, body) = body_of(request).await;
        let id = &body["id"];
        let answer = match body["method"].as_str() {
            Some("initialize") => {
                let mut response = json_response(
                    200,
                    &json!({"jsonrpc": "2.0", "id": id, "result": {
                        "protocolVersion": "2025-11-25",
                        "capabilities": {},
                        "serverInfo": {"name": "stateful", "version": "1"},
                    }}),
                );
                response
                    .headers_mut()
                    .insert("mcp-session-id", "s-1".parse().unwrap());
                return Ok::<_, OpaqueError>(response);
            }
            Some(method) if method.starts_with("notifications/") => {
                return Ok(Response::builder().status(202).body(Body::empty()).unwrap());
            }
            _ if headers.get("mcp-session-id").is_none() => {
                return Ok(json_response(400, &json!({"error": "no session id"})));
            }
            _ => json!({"jsonrpc": "2.0", "id": id, "result": {"echoed": true}}),
        };
        Ok(json_response(200, &answer))
    })
    .boxed();
    let mut options = options(Recorder::new().0);
    options.protocol.sessions_only = true;
    let config = HttpClientConfig {
        open_sse_stream: false,
        ..HttpClientConfig::new(Url::parse("http://localhost:62770/mcp")?)
    };
    let session =
        connect_with_transport(HttpTransport::with_client(config, client), options).await?;

    let forwarded = json!({"_meta": {PROTOCOL_VERSION_KEY: "2026-07-28"}});
    let answer = session
        .request_value("vendor/echo", Some(forwarded))
        .await?;
    assert_eq!(answer["echoed"], true);
    session.disconnect().await?;
    Ok(())
}

/// MOCKED: a stateful HTTP server needing its session id; the hook forwards a stateless version.
#[tokio::test]
async fn initialize_is_routed_by_what_the_client_does_not_by_forwarded_meta() -> TestResult {
    let client = service_fn(move |request: Request| async move {
        let (headers, body) = body_of(request).await;
        let id = &body["id"];
        let answer = match body["method"].as_str() {
            Some("initialize") => {
                let mut response = json_response(
                    200,
                    &json!({"jsonrpc": "2.0", "id": id, "result": {
                        "protocolVersion": "2025-11-25",
                        "capabilities": {},
                        "serverInfo": {"name": "stateful", "version": "1"},
                    }}),
                );
                response
                    .headers_mut()
                    .insert("mcp-session-id", "s-1".parse().unwrap());
                return Ok::<_, OpaqueError>(response);
            }
            Some(method) if method.starts_with("notifications/") => {
                return Ok(Response::builder().status(202).body(Body::empty()).unwrap());
            }
            _ if headers.get("mcp-session-id").is_none() => {
                return Ok(json_response(400, &json!({"error": "no session id"})));
            }
            _ => json!({"jsonrpc": "2.0", "id": id, "result": {"echoed": true}}),
        };
        Ok(json_response(200, &answer))
    })
    .boxed();
    let mut options = options(Recorder::new().0);
    options.protocol.sessions_only = true;
    options.protocol.request_meta = Some(Arc::new(|_| {
        serde_json::from_value(json!({PROTOCOL_VERSION_KEY: "2026-07-28"})).ok()
    }));
    let config = HttpClientConfig {
        open_sse_stream: false,
        ..HttpClientConfig::new(Url::parse("http://localhost:62770/mcp")?)
    };
    let session =
        connect_with_transport(HttpTransport::with_client(config, client), options).await?;

    let forwarded = json!({"_meta": {PROTOCOL_VERSION_KEY: "2026-07-28"}});
    let answer = session
        .request_value("vendor/echo", Some(forwarded))
        .await?;
    assert_eq!(answer["echoed"], true);
    session.disconnect().await?;
    Ok(())
}

/// MOCKED: a gateway that refuses the probe with a challenge and fails `initialize`.
#[tokio::test]
async fn a_probe_challenge_outlives_an_unrelated_initialize_failure() -> TestResult {
    let client = service_fn(move |request: Request| async move {
        let (_, body) = body_of(request).await;
        if body["method"] == "server/discover" {
            return Ok::<_, OpaqueError>(
                Response::builder()
                    .status(StatusCode::UNAUTHORIZED)
                    .header(
                        "www-authenticate",
                        r#"Bearer resource_metadata="https://auth.example/meta""#,
                    )
                    .body(Body::empty())
                    .unwrap(),
            );
        }
        Ok(json_response(500, &json!({"error": "broken"})))
    })
    .boxed();
    let failed = connect_with_transport(mock(client)?, options(Recorder::new().0)).await;
    std::assert_matches!(
        failed.err(),
        Some(GuestError::Unauthorized(challenge))
            if challenge.resource_metadata.as_deref() == Some("https://auth.example/meta")
    );
    Ok(())
}

/// MOCKED: an HTTP server that cancels every listen stream it opens, and keeps it open.
#[tokio::test]
async fn a_listen_stream_the_server_cancelled_is_closed() -> TestResult {
    struct Open(Arc<AtomicUsize>);
    impl Drop for Open {
        fn drop(&mut self) {
            self.0.fetch_sub(1, Ordering::SeqCst);
        }
    }
    let open = Arc::new(AtomicUsize::new(0));
    let opened = Arc::new(AtomicUsize::new(0));
    let (counting, total) = (Arc::clone(&open), Arc::clone(&opened));
    let client = service_fn(move |request: Request| {
        let (open, opened) = (Arc::clone(&counting), Arc::clone(&total));
        async move {
            let (_, body) = body_of(request).await;
            let id = body["id"].clone();
            if body["method"] != "subscriptions/listen" {
                let mut discovered = discovered(&id);
                discovered["result"]["capabilities"] = json!({"tools": {"listChanged": true}});
                return Ok::<_, OpaqueError>(json_response(200, &discovered));
            }
            open.fetch_add(1, Ordering::SeqCst);
            opened.fetch_add(1, Ordering::SeqCst);
            let guard = Open(open);
            let frames = [
                json!({"jsonrpc": "2.0", "method": "notifications/subscriptions/acknowledged",
                       "params": {"notifications": {"toolsListChanged": true},
                                  "_meta": {"io.modelcontextprotocol/subscriptionId": id}}}),
                json!({"jsonrpc": "2.0", "method": "notifications/cancelled",
                       "params": {"requestId": id}}),
            ]
            .map(|frame| Ok::<_, std::io::Error>(Bytes::from(format!("data: {frame}\n\n"))));
            let stream = tokio_stream::iter(frames)
                .chain(tokio_stream::pending())
                .map(move |frame| {
                    let _held = &guard;
                    frame
                });
            Ok(Response::builder()
                .header(CONTENT_TYPE, MIME_TEXT_EVENT_STREAM)
                .body(Body::from_stream(stream))
                .unwrap())
        }
    })
    .boxed();
    let session = connect_with_transport(mock(client)?, options(Recorder::new().0)).await?;

    until("several replacements", || {
        opened.load(Ordering::SeqCst) >= 4
    })
    .await;
    assert!(
        open.load(Ordering::SeqCst) <= 1,
        "{} open",
        open.load(Ordering::SeqCst)
    );
    session.disconnect().await?;
    Ok(())
}

/// MOCKED: a gateway that refuses the probe with a challenge, and never answers `initialize`.
#[tokio::test]
async fn a_probe_challenge_outlives_the_connect_timeout() -> TestResult {
    let client = service_fn(move |request: Request| async move {
        let (_, body) = body_of(request).await;
        if body["method"] == "server/discover" {
            return Ok::<_, OpaqueError>(
                Response::builder()
                    .status(StatusCode::UNAUTHORIZED)
                    .header(
                        "www-authenticate",
                        r#"Bearer resource_metadata="https://auth.example/meta""#,
                    )
                    .body(Body::empty())
                    .unwrap(),
            );
        }
        std::future::pending().await
    })
    .boxed();
    let mut options = options(Recorder::new().0);
    options.default_timeout = Duration::from_millis(400);
    let failed = connect_with_transport(mock(client)?, options).await;
    std::assert_matches!(
        failed.err(),
        Some(GuestError::Unauthorized(challenge))
            if challenge.resource_metadata.as_deref() == Some("https://auth.example/meta")
    );
    Ok(())
}

/// MOCKED: a gateway that misses the probe, fails `initialize`, then challenges the retry.
#[tokio::test]
async fn a_retried_probe_challenge_is_returned() -> TestResult {
    let client = service_fn(move |request: Request| async move {
        let (_, body) = body_of(request).await;
        match (body["method"].as_str(), body["id"].as_i64()) {
            (Some("server/discover"), Some(0)) => std::future::pending().await,
            (Some("server/discover"), _) => Ok::<_, OpaqueError>(
                Response::builder()
                    .status(StatusCode::UNAUTHORIZED)
                    .header(
                        "www-authenticate",
                        r#"Bearer resource_metadata="https://auth.example/meta""#,
                    )
                    .body(Body::empty())
                    .unwrap(),
            ),
            _ => Ok(json_response(
                200,
                &json!({"jsonrpc": "2.0", "id": body["id"],
                        "error": {"code": -32603, "message": "not yet"}}),
            )),
        }
    })
    .boxed();
    let mut options = options(Recorder::new().0);
    options.default_timeout = Duration::from_secs(2);
    let failed = connect_with_transport(mock(client)?, options).await;
    std::assert_matches!(
        failed.err(),
        Some(GuestError::Unauthorized(challenge))
            if challenge.resource_metadata.as_deref() == Some("https://auth.example/meta")
    );
    Ok(())
}

/// MOCKED: a server whose cancellation names a concurrent `tools/call`, not the listen.
#[tokio::test]
async fn a_server_cancellation_naming_a_call_leaves_the_call_open() -> TestResult {
    let client = service_fn(move |request: Request| async move {
        let (_, body) = body_of(request).await;
        let id = body["id"].clone();
        if body["method"] != "tools/call" {
            let mut discovered = discovered(&id);
            discovered["result"]["capabilities"] = json!({"tools": {}});
            return Ok::<_, OpaqueError>(json_response(200, &discovered));
        }
        let (frames, stream) = tokio::sync::mpsc::unbounded_channel();
        tokio::spawn(async move {
            let cancelled = json!({"jsonrpc": "2.0", "method": "notifications/cancelled",
                                   "params": {"requestId": id}});
            let _ = frames.send(cancelled);
            tokio::time::sleep(Duration::from_millis(200)).await;
            let _ = frames.send(json!({"jsonrpc": "2.0", "id": id,
                   "result": {"content": [{"type": "text", "text": "done"}]}}));
        });
        let stream = tokio_stream::wrappers::UnboundedReceiverStream::new(stream)
            .map(|frame| Ok::<_, std::io::Error>(Bytes::from(format!("data: {frame}\n\n"))));
        Ok(Response::builder()
            .header(CONTENT_TYPE, MIME_TEXT_EVENT_STREAM)
            .body(Body::from_stream(stream))
            .unwrap())
    })
    .boxed();
    let mut options = options(Recorder::new().0);
    options.protocol.listen = false;
    let session = connect_with_transport(mock(client)?, options).await?;

    assert_eq!(text(session.call_tool("t", None).await?), "done");
    session.disconnect().await?;
    Ok(())
}
