use std::assert_matches;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use rama::service::service_fn;
use serde_json::json;

use super::*;
use crate::auth::AuthFuture;
use crate::transport::test_support::numbered_token;

/// Hands out `token-N`; a refresh bumps N.
struct CountingAuthorizer {
    generation: AtomicUsize,
    refreshes: AtomicUsize,
    can_refresh: bool,
}

impl CountingAuthorizer {
    fn new(can_refresh: bool) -> Arc<Self> {
        Arc::new(Self {
            generation: AtomicUsize::new(1),
            refreshes: AtomicUsize::new(0),
            can_refresh,
        })
    }
}

impl Authorizer for CountingAuthorizer {
    fn authorization(&self) -> AuthFuture<'_, Option<String>> {
        numbered_token(&self.generation)
    }

    fn unauthorized<'a>(
        &'a self,
        _rejected: Option<&'a str>,
        _challenge: &'a Challenge,
    ) -> AuthFuture<'a, bool> {
        Box::pin(async move {
            if !self.can_refresh {
                return Ok(false);
            }
            self.refreshes.fetch_add(1, Ordering::SeqCst);
            self.generation.fetch_add(1, Ordering::SeqCst);
            Ok(true)
        })
    }
}

fn unauthorized() -> Response {
    Response::builder()
        .status(StatusCode::UNAUTHORIZED)
        .header(
            WWW_AUTHENTICATE,
            r#"Bearer error="invalid_token", resource_metadata="http://localhost:62770/.well-known/oauth-protected-resource/mcp""#,
        )
        .body(Body::from(r#"{"error":"Unauthorized"}"#))
        .unwrap()
}

/// Accepts only `accepted`; records every `Authorization` it saw.
fn gatekeeper(accepted: &'static str, seen: Arc<Mutex<Vec<Option<String>>>>) -> HttpClient {
    service_fn(move |req: Request| {
        let seen = Arc::clone(&seen);
        async move {
            let authorization = header_value(req.headers(), AUTHORIZATION).map(ToOwned::to_owned);
            let allowed = authorization.as_deref() == Some(accepted);
            seen.lock().unwrap().push(authorization);
            Ok::<_, OpaqueError>(if allowed {
                super::tests::initialize_http_response("session-1")
            } else {
                unauthorized()
            })
        }
    })
    .boxed()
}

fn transport(client: HttpClient, authorizer: Option<Arc<dyn Authorizer>>) -> Arc<HttpTransport> {
    HttpTransport::with_client(
        HttpClientConfig {
            endpoint: Url::parse("http://localhost:62770/mcp").unwrap(),
            open_sse_stream: false,
            reconnect_delay: Duration::from_millis(5),
            default_headers: vec![("Authorization".into(), "Bearer static".into())],
            authorizer,
        },
        client,
    )
}

fn initialize() -> JsonRpcMessage {
    JsonRpcMessage::Request(JsonRpcRequest::new(json!(1), "initialize", Some(json!({}))))
}

#[tokio::test]
async fn the_authorizer_replaces_a_static_authorization_header() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let authorizer = CountingAuthorizer::new(false);
    let transport = transport(
        gatekeeper("Bearer token-1", Arc::clone(&seen)),
        Some(authorizer),
    );

    transport.send(initialize()).await.unwrap();

    assert_eq!(*seen.lock().unwrap(), [Some("Bearer token-1".to_owned())]);
}

#[tokio::test]
async fn a_401_refreshes_once_and_replays_the_request() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let authorizer = CountingAuthorizer::new(true);
    let transport = transport(
        gatekeeper("Bearer token-2", Arc::clone(&seen)),
        Some(Arc::clone(&authorizer) as Arc<dyn Authorizer>),
    );

    transport.send(initialize()).await.unwrap();

    assert_eq!(authorizer.refreshes.load(Ordering::SeqCst), 1);
    assert_eq!(
        *seen.lock().unwrap(),
        [
            Some("Bearer token-1".to_owned()),
            Some("Bearer token-2".to_owned())
        ]
    );
}

#[tokio::test]
async fn a_second_401_is_unauthorized_with_the_challenge() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let authorizer = CountingAuthorizer::new(true);
    let transport = transport(
        gatekeeper("never", Arc::clone(&seen)),
        Some(Arc::clone(&authorizer) as Arc<dyn Authorizer>),
    );

    let error = transport.send(initialize()).await.unwrap_err();

    assert_matches!(&error, GuestError::Unauthorized(challenge)
        if challenge.error.as_deref() == Some("invalid_token")
            && challenge.resource_metadata.as_deref()
                == Some("http://localhost:62770/.well-known/oauth-protected-resource/mcp"));
    assert_eq!(authorizer.refreshes.load(Ordering::SeqCst), 1);
    assert_eq!(seen.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn without_an_authorizer_a_401_is_unauthorized() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let transport = transport(gatekeeper("never", Arc::clone(&seen)), None);

    let error = transport.send(initialize()).await.unwrap_err();

    assert_matches!(error, GuestError::Unauthorized(_));
    assert!(!error.is_retryable());
    assert_eq!(*seen.lock().unwrap(), [Some("Bearer static".to_owned())]);
}

struct FailingRefresh(fn() -> GuestError);

impl Authorizer for FailingRefresh {
    fn authorization(&self) -> AuthFuture<'_, Option<String>> {
        Box::pin(async { Ok(Some("Bearer token-1".to_owned())) })
    }

    fn unauthorized<'a>(
        &'a self,
        _rejected: Option<&'a str>,
        _challenge: &'a Challenge,
    ) -> AuthFuture<'a, bool> {
        Box::pin(async move { Err((self.0)()) })
    }
}

#[tokio::test]
async fn a_failed_refresh_keeps_its_own_error() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let authorizer = Arc::new(FailingRefresh(|| {
        GuestError::Timeout(Duration::from_secs(1))
    }));
    let transport = transport(gatekeeper("never", Arc::clone(&seen)), Some(authorizer));

    let error = transport.send(initialize()).await.unwrap_err();

    assert_matches!(error, GuestError::Timeout(_));
    assert!(error.is_retryable());
}

/// MOCKED: a stateful HTTP server whose standalone stream answers 401.
#[tokio::test]
async fn a_failed_refresh_leaves_the_stateful_stream_retrying() {
    let gets = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&gets);
    let client = service_fn(move |req: Request| {
        let counted = Arc::clone(&counted);
        async move {
            Ok::<_, OpaqueError>(match req.method().as_str() {
                "GET" => {
                    counted.fetch_add(1, Ordering::SeqCst);
                    unauthorized()
                }
                _ if header_value(req.headers(), HEADER_SESSION_ID).is_some() => {
                    Response::builder()
                        .status(StatusCode::ACCEPTED)
                        .body(Body::empty())
                        .unwrap()
                }
                _ => super::tests::initialize_http_response("session-1"),
            })
        }
    })
    .boxed();
    let authorizer = Arc::new(FailingRefresh(|| GuestError::Http("issuer down".into())));
    let transport = HttpTransport::with_client(
        HttpClientConfig {
            endpoint: Url::parse("http://localhost:62770/mcp").unwrap(),
            open_sse_stream: true,
            reconnect_delay: Duration::from_millis(5),
            default_headers: Vec::new(),
            authorizer: Some(authorizer),
        },
        client,
    );

    transport.send(initialize()).await.unwrap();
    transport
        .send(JsonRpcMessage::Notification(JsonRpcRequest::notification(
            "notifications/initialized",
            None,
        )))
        .await
        .unwrap();

    for _ in 0..200 {
        if gets.load(Ordering::SeqCst) >= 3 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(gets.load(Ordering::SeqCst) >= 3, "the stream gave up");
    transport.force_shutdown().await.unwrap();
}

#[tokio::test]
async fn a_malformed_refresh_answer_leaves_the_stateful_stream_retrying() {
    let gets = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&gets);
    let client = service_fn(move |req: Request| {
        let counted = Arc::clone(&counted);
        async move {
            Ok::<_, OpaqueError>(match req.method().as_str() {
                "GET" => {
                    counted.fetch_add(1, Ordering::SeqCst);
                    unauthorized()
                }
                _ if header_value(req.headers(), HEADER_SESSION_ID).is_some() => {
                    Response::builder()
                        .status(StatusCode::ACCEPTED)
                        .body(Body::empty())
                        .unwrap()
                }
                _ => super::tests::initialize_http_response("session-1"),
            })
        }
    })
    .boxed();
    let authorizer = Arc::new(FailingRefresh(|| {
        GuestError::Json(serde_json::from_str::<serde_json::Value>("{").unwrap_err())
    }));
    let transport = HttpTransport::with_client(
        HttpClientConfig {
            endpoint: Url::parse("http://localhost:62770/mcp").unwrap(),
            open_sse_stream: true,
            reconnect_delay: Duration::from_millis(5),
            default_headers: Vec::new(),
            authorizer: Some(authorizer),
        },
        client,
    );

    transport.send(initialize()).await.unwrap();
    transport
        .send(JsonRpcMessage::Notification(JsonRpcRequest::notification(
            "notifications/initialized",
            None,
        )))
        .await
        .unwrap();
    for _ in 0..200 {
        if gets.load(Ordering::SeqCst) >= 3 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(gets.load(Ordering::SeqCst) >= 3, "the stream gave up");
    transport.force_shutdown().await.unwrap();
}

struct OutageThenCount(AtomicUsize);

impl Authorizer for OutageThenCount {
    fn authorization(&self) -> AuthFuture<'_, Option<String>> {
        Box::pin(async { Ok(Some("Bearer token-1".to_owned())) })
    }

    fn unauthorized<'a>(
        &'a self,
        _rejected: Option<&'a str>,
        _challenge: &'a Challenge,
    ) -> AuthFuture<'a, bool> {
        Box::pin(async move {
            self.0.fetch_add(1, Ordering::SeqCst);
            Err(GuestError::Http("issuer down".into()))
        })
    }
}

#[tokio::test]
async fn every_initialize_outside_a_connect_gets_its_own_refresh() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let authorizer = Arc::new(OutageThenCount(AtomicUsize::new(0)));
    let transport = transport(
        gatekeeper("never", Arc::clone(&seen)),
        Some(Arc::clone(&authorizer) as Arc<dyn Authorizer>),
    );

    for _ in 0..2 {
        assert_matches!(transport.send(initialize()).await, Err(GuestError::Http(_)));
    }
    assert_eq!(authorizer.0.load(Ordering::SeqCst), 2);
}
