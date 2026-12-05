use std::assert_matches;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use rama::service::service_fn;
use serde_json::json;

use super::*;
use crate::auth::AuthFuture;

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
        let generation = self.generation.load(Ordering::SeqCst);
        Box::pin(async move { Ok(Some(format!("Bearer token-{generation}"))) })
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

fn initialized() -> Response {
    let body = serde_json::to_vec(&JsonRpcMessage::Response(JsonRpcResponse::success(
        json!(1),
        json!({
            "protocolVersion": "2025-11-25",
            "capabilities": {},
            "serverInfo": {"name": "test-server", "version": "0.1.0"}
        }),
    )))
    .unwrap();
    Response::builder()
        .status(StatusCode::OK)
        .header(CONTENT_TYPE, MIME_APPLICATION_JSON)
        .header(HEADER_SESSION_ID, "session-1")
        .body(Body::from(body))
        .unwrap()
}

/// Accepts only `accepted`; records every `Authorization` it saw.
fn gatekeeper(accepted: &'static str, seen: Arc<Mutex<Vec<Option<String>>>>) -> HttpClient {
    service_fn(move |req: Request| {
        let seen = Arc::clone(&seen);
        async move {
            let authorization = req
                .headers()
                .get(AUTHORIZATION)
                .and_then(|value| value.to_str().ok())
                .map(ToOwned::to_owned);
            let allowed = authorization.as_deref() == Some(accepted);
            seen.lock().unwrap().push(authorization);
            Ok::<_, OpaqueError>(if allowed {
                initialized()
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
