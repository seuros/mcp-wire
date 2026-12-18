use std::assert_matches;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Mutex;

use rama::Service;
use rama::error::extra::OpaqueError;
use rama::http::Body;
use rama::http::Request;
use rama::http::Response;
use rama::http::StatusCode;
use rama::http::body::util::BodyExt;
use rama::service::service_fn;
use serde_json::Value;
use serde_json::json;
use tokio::io::AsyncReadExt;
use tokio::io::AsyncWriteExt;
use url::form_urlencoded;

use super::discovery::discover_with;
use super::fetch::Fetcher;
use super::*;
use crate::auth::Authorizer;
use crate::auth::Challenge;

const ORIGIN: &str = "https://mcp.example";
const ENDPOINT: &str = "https://mcp.example/play_mcp";

#[derive(Debug, Clone)]
struct Seen {
    method: String,
    path: String,
    authorization: Option<String>,
    body: String,
}

type Routes = HashMap<&'static str, (StatusCode, Value)>;

/// Answers the routes it was given and 404 for the rest; records each request.
fn server(routes: Routes) -> (Fetcher, Arc<Mutex<Vec<Seen>>>) {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let routes = Arc::new(routes);
    let client = {
        let seen = Arc::clone(&seen);
        service_fn(move |req: Request| {
            let seen = Arc::clone(&seen);
            let routes = Arc::clone(&routes);
            async move {
                let method = req.method().as_str().to_owned();
                let path = req
                    .uri()
                    .path()
                    .map(|path| path.as_encoded_str().into_owned())
                    .unwrap_or_default();
                let authorization = req
                    .headers()
                    .get("authorization")
                    .and_then(|value| value.to_str().ok())
                    .map(ToOwned::to_owned);
                let body = req.into_body().collect().await.unwrap().to_bytes();
                tokio::task::yield_now().await;
                seen.lock().unwrap().push(Seen {
                    method,
                    path: path.clone(),
                    authorization,
                    body: String::from_utf8_lossy(&body).into_owned(),
                });
                let (status, value) = routes
                    .get(path.as_str())
                    .cloned()
                    .unwrap_or((StatusCode::NOT_FOUND, json!({"error": "not_found"})));
                Ok::<_, OpaqueError>(
                    Response::builder()
                        .status(status)
                        .header("content-type", "application/json")
                        .body(Body::from(serde_json::to_vec(&value).unwrap()))
                        .unwrap(),
                )
            }
        })
        .boxed()
    };
    (Fetcher::with_client(client), seen)
}

fn resource_metadata() -> Value {
    json!({
        "resource": ENDPOINT,
        "authorization_servers": [ORIGIN],
        "scopes_supported": ["mcp"],
    })
}

fn server_metadata() -> Value {
    json!({
        "issuer": ORIGIN,
        "authorization_endpoint": format!("{ORIGIN}/oauth/authorize"),
        "token_endpoint": format!("{ORIGIN}/oauth/token"),
        "registration_endpoint": format!("{ORIGIN}/oauth/register"),
        "code_challenge_methods_supported": ["S256"],
        "token_endpoint_auth_methods_supported": ["none"],
        "authorization_response_iss_parameter_supported": true,
        "client_id_metadata_document_supported": true,
    })
}

fn spec_routes() -> Routes {
    HashMap::from([
        (
            "/.well-known/oauth-protected-resource/play_mcp",
            (StatusCode::OK, resource_metadata()),
        ),
        (
            "/.well-known/oauth-authorization-server",
            (StatusCode::OK, server_metadata()),
        ),
    ])
}

fn form(body: &str) -> HashMap<String, String> {
    form_urlencoded::parse(body.as_bytes())
        .into_owned()
        .collect()
}

#[tokio::test]
async fn discovers_through_path_inserted_metadata() {
    let (http, seen) = server(spec_routes());

    let discovery = discover_with(http, ENDPOINT, None).await.unwrap();

    assert_eq!(discovery.resource, ENDPOINT);
    assert_eq!(discovery.server.issuer, ORIGIN);
    assert_eq!(discovery.scopes(), ["mcp"]);
    assert!(discovery.supports_registration());
    assert!(discovery.supports_client_metadata_documents());
    assert!(discovery.advertised());
    let paths: Vec<_> = seen
        .lock()
        .unwrap()
        .iter()
        .map(|s| s.path.clone())
        .collect();
    assert_eq!(
        paths,
        [
            "/.well-known/oauth-protected-resource/play_mcp",
            "/.well-known/oauth-authorization-server"
        ]
    );
}

#[tokio::test]
async fn the_challenge_points_at_metadata_and_picks_scopes() {
    let mut routes = spec_routes();
    routes.insert("/custom/prm", (StatusCode::OK, resource_metadata()));
    let (http, seen) = server(routes);
    let challenge = Challenge::parse(&format!(
        r#"Bearer resource_metadata="{ORIGIN}/custom/prm", scope="mcp:read mcp:write""#
    ));

    let discovery = discover_with(http, ENDPOINT, Some(&challenge))
        .await
        .unwrap();

    assert_eq!(discovery.scopes(), ["mcp:read", "mcp:write"]);
    assert_eq!(seen.lock().unwrap()[0].path, "/custom/prm");
}

#[tokio::test]
async fn falls_back_to_root_metadata_and_openid_configuration() {
    let routes = HashMap::from([
        (
            "/.well-known/oauth-protected-resource",
            (StatusCode::OK, resource_metadata()),
        ),
        (
            "/.well-known/openid-configuration",
            (StatusCode::OK, server_metadata()),
        ),
    ]);
    let (http, _) = server(routes);

    let discovery = discover_with(http, ENDPOINT, None).await.unwrap();

    assert_eq!(
        discovery.server.token_endpoint,
        format!("{ORIGIN}/oauth/token")
    );
}

#[tokio::test]
async fn a_server_without_metadata_gets_the_legacy_endpoints() {
    let (http, _) = server(HashMap::new());

    let discovery = discover_with(http, ENDPOINT, None).await.unwrap();

    assert!(discovery.resource_metadata.is_none());
    assert!(!discovery.advertised());
    assert!(!discovery.supports_client_metadata_documents());
    assert_eq!(discovery.resource, ENDPOINT);
    assert_eq!(
        discovery.server.authorization_endpoint,
        format!("{ORIGIN}/authorize")
    );
    assert_eq!(discovery.server.token_endpoint, format!("{ORIGIN}/token"));
}

#[tokio::test]
async fn refuses_a_server_without_s256() {
    let mut metadata = server_metadata();
    metadata["code_challenge_methods_supported"] = json!(["plain"]);
    let mut routes = spec_routes();
    routes.insert(
        "/.well-known/oauth-authorization-server",
        (StatusCode::OK, metadata),
    );
    let (http, _) = server(routes);

    let error = discover_with(http, ENDPOINT, None).await.unwrap_err();

    assert_matches!(error, OAuthError::Discovery(message) if message.contains("PKCE"));
}

#[tokio::test]
async fn refuses_metadata_claiming_another_issuer() {
    let mut metadata = server_metadata();
    metadata["issuer"] = json!("https://evil.example");
    let mut routes = spec_routes();
    routes.insert(
        "/.well-known/oauth-authorization-server",
        (StatusCode::OK, metadata),
    );
    let (http, _) = server(routes);

    let error = discover_with(http, ENDPOINT, None).await.unwrap_err();

    assert_matches!(error, OAuthError::Discovery(message) if message.contains("evil"));
}

#[tokio::test]
async fn registers_authorizes_and_exchanges() {
    let mut routes = spec_routes();
    routes.insert(
        "/oauth/register",
        (StatusCode::CREATED, json!({"client_id": "client-1"})),
    );
    routes.insert(
        "/oauth/token",
        (
            StatusCode::OK,
            json!({
                "access_token": "access-1",
                "token_type": "Bearer",
                "expires_in": 3600,
                "refresh_token": "refresh-1",
                "scope": "mcp",
            }),
        ),
    );
    let (http, seen) = server(routes);
    let discovery = discover_with(http, ENDPOINT, None).await.unwrap();
    let redirect = "http://127.0.0.1:9999/callback";

    let client = discovery
        .register(&ClientRegistration::new("probe", redirect))
        .await
        .unwrap();
    let pkce = Pkce::generate();
    let url = client
        .authorization_url(redirect, &pkce, "state-1", &discovery.scopes())
        .unwrap();
    let query: HashMap<_, _> = url.query_pairs().into_owned().collect();
    let tokens = client
        .exchange(
            &Callback {
                code: "code-1".into(),
                iss: Some(ORIGIN.into()),
            },
            redirect,
            &pkce,
        )
        .await
        .unwrap();

    assert_eq!(client.credentials, ClientCredentials::public("client-1"));
    assert_eq!(url.path(), "/oauth/authorize");
    assert_eq!(query["client_id"], "client-1");
    assert_eq!(query["code_challenge"], pkce.challenge());
    assert_eq!(query["code_challenge_method"], "S256");
    assert_eq!(query["resource"], ENDPOINT);
    assert_eq!(query["scope"], "mcp");
    assert_eq!(query["state"], "state-1");
    assert_eq!(tokens.access_token, "access-1");
    assert_eq!(tokens.refresh_token.as_deref(), Some("refresh-1"));
    assert!(!tokens.expires_within(std::time::Duration::from_secs(60)));

    let seen = seen.lock().unwrap();
    let register: Value = serde_json::from_str(&seen[2].body).unwrap();
    assert_eq!(register["redirect_uris"], json!([redirect]));
    assert_eq!(register["token_endpoint_auth_method"], "none");
    let token = form(&seen[3].body);
    assert_eq!(seen[3].method, "POST");
    assert_eq!(token["grant_type"], "authorization_code");
    assert_eq!(token["code"], "code-1");
    assert_eq!(token["code_verifier"], pkce.verifier());
    assert_eq!(token["client_id"], "client-1");
    assert_eq!(token["resource"], ENDPOINT);
    assert_eq!(seen[3].authorization, None);
}

#[tokio::test]
async fn exchange_rejects_a_foreign_or_missing_issuer() {
    let (http, _) = server(spec_routes());
    let discovery = discover_with(http, ENDPOINT, None).await.unwrap();
    let client = discovery.client(ClientCredentials::public("client-1"));
    let pkce = Pkce::generate();

    for iss in [Some("https://evil.example".to_owned()), None] {
        let callback = Callback {
            code: "code".into(),
            iss,
        };
        let error = client
            .exchange(&callback, "http://x", &pkce)
            .await
            .unwrap_err();
        assert_matches!(error, OAuthError::Callback(_));
    }
}

#[tokio::test]
async fn refresh_keeps_an_unrotated_refresh_token_and_reports_provider_errors() {
    let mut routes = spec_routes();
    routes.insert(
        "/oauth/token",
        (StatusCode::OK, json!({"access_token": "access-2"})),
    );
    let (http, seen) = server(routes);
    let discovery = discover_with(http, ENDPOINT, None).await.unwrap();
    let client = discovery.client(ClientCredentials {
        client_id: "client-1".into(),
        client_secret: Some("secret".into()),
    });
    let old = OAuthTokens {
        access_token: "access-1".into(),
        refresh_token: Some("refresh-1".into()),
        expires_at: Some(0),
        scope: Some("mcp".into()),
    };

    let fresh = client.refresh(&old).await.unwrap();

    assert_eq!(fresh.access_token, "access-2");
    assert_eq!(fresh.refresh_token.as_deref(), Some("refresh-1"));
    assert_eq!(fresh.scope.as_deref(), Some("mcp"));
    let request = seen.lock().unwrap().last().cloned().unwrap();
    assert!(request.authorization.unwrap().starts_with("Basic "));
    assert_eq!(form(&request.body)["refresh_token"], "refresh-1");

    let mut routes = spec_routes();
    routes.insert(
        "/oauth/token",
        (
            StatusCode::BAD_REQUEST,
            json!({"error": "invalid_grant", "error_description": "revoked"}),
        ),
    );
    let (http, _) = server(routes);
    let client = discover_with(http, ENDPOINT, None)
        .await
        .unwrap()
        .client(ClientCredentials::public("client-1"));
    let error = client.refresh(&old).await.unwrap_err();
    assert_matches!(error, OAuthError::Provider { error, .. } if error == "invalid_grant");
}

#[tokio::test]
async fn the_authorizer_refreshes_expired_tokens_and_rejected_ones_once() {
    let mut routes = spec_routes();
    routes.insert(
        "/oauth/token",
        (
            StatusCode::OK,
            json!({"access_token": "access-2", "expires_in": 3600}),
        ),
    );
    let (http, seen) = server(routes);
    let client = discover_with(http, ENDPOINT, None)
        .await
        .unwrap()
        .client(ClientCredentials::public("client-1"));
    let store = MemoryStore::default();
    let authorizer = OAuthAuthorizer::new(client, expired_tokens()).store(store.clone());

    let header = authorizer.authorization().await.unwrap();
    assert_eq!(header.as_deref(), Some("Bearer access-2"));
    assert_eq!(store.saved(), ["access-2"]);

    let challenge = Challenge::default();
    assert!(
        authorizer
            .unauthorized(Some("Bearer access-1"), &challenge)
            .await
            .unwrap(),
        "an already replaced token is retried without refreshing"
    );
    let token_requests = || {
        seen.lock()
            .unwrap()
            .iter()
            .filter(|seen| seen.path == "/oauth/token")
            .count()
    };
    assert_eq!(token_requests(), 1);

    assert!(
        authorizer
            .unauthorized(Some("Bearer access-2"), &challenge)
            .await
            .unwrap()
    );
    assert_eq!(token_requests(), 2);

    let insufficient = Challenge::parse(r#"Bearer error="insufficient_scope""#);
    assert!(
        !authorizer
            .unauthorized(Some("Bearer access-2"), &insufficient)
            .await
            .unwrap()
    );
}

#[derive(Clone, Default)]
struct MemoryStore(Arc<Mutex<Vec<OAuthTokens>>>);

impl MemoryStore {
    fn saved(&self) -> Vec<String> {
        self.0
            .lock()
            .unwrap()
            .iter()
            .map(|tokens| tokens.access_token.clone())
            .collect()
    }
}

impl TokenStore for MemoryStore {
    fn load(&self) -> Option<OAuthTokens> {
        self.0.lock().unwrap().last().cloned()
    }

    fn save(&self, tokens: &OAuthTokens) {
        self.0.lock().unwrap().push(tokens.clone());
    }
}

fn expired_tokens() -> OAuthTokens {
    OAuthTokens {
        access_token: "access-1".into(),
        refresh_token: Some("refresh-1".into()),
        expires_at: Some(1),
        scope: None,
    }
}

#[tokio::test]
async fn a_second_holder_adopts_a_rotated_refresh_instead_of_spending_a_dead_token() {
    let mut routes = spec_routes();
    routes.insert(
        "/oauth/token",
        (
            StatusCode::OK,
            json!({"access_token": "access-2", "refresh_token": "refresh-2", "expires_in": 3600}),
        ),
    );
    let (http, seen) = server(routes);
    let client = discover_with(http, ENDPOINT, None)
        .await
        .unwrap()
        .client(ClientCredentials::public("client-1"));
    let store = MemoryStore::default();
    let first = OAuthAuthorizer::new(client.clone(), expired_tokens()).store(store.clone());
    let second = OAuthAuthorizer::new(client, expired_tokens()).store(store.clone());

    assert_eq!(
        first.authorization().await.unwrap().as_deref(),
        Some("Bearer access-2")
    );
    assert_eq!(
        second.authorization().await.unwrap().as_deref(),
        Some("Bearer access-2")
    );
    assert!(
        second
            .unauthorized(Some("Bearer access-1"), &Challenge::default())
            .await
            .unwrap()
    );

    let refreshes: Vec<_> = seen
        .lock()
        .unwrap()
        .iter()
        .filter(|seen| seen.path == "/oauth/token")
        .map(|seen| form(&seen.body)["refresh_token"].clone())
        .collect();
    assert_eq!(refreshes, ["refresh-1"]);
    assert_eq!(
        second.tokens().await.refresh_token.as_deref(),
        Some("refresh-2")
    );
}

async fn redirect(listener: &LoopbackListener, target: &str) -> String {
    let address = listener
        .redirect_uri()
        .trim_start_matches("http://")
        .split('/')
        .next()
        .unwrap()
        .to_owned();
    let mut stream = tokio::net::TcpStream::connect(address).await.unwrap();
    stream
        .write_all(format!("GET {target} HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n").as_bytes())
        .await
        .unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).await.unwrap();
    response
}

#[tokio::test]
async fn loopback_ignores_strays_and_returns_the_code() {
    let listener = Arc::new(LoopbackListener::bind(0).await.unwrap());
    assert!(listener.redirect_uri().starts_with("http://127.0.0.1:"));
    let waiting = {
        let listener = Arc::clone(&listener);
        tokio::spawn(async move { listener.accept("s1").await })
    };

    let stray = redirect(&listener, "/favicon.ico").await;
    let done = redirect(
        &listener,
        "/callback?code=c%2B1&state=s1&iss=https%3A%2F%2Fa",
    )
    .await;

    assert!(stray.starts_with("HTTP/1.1 404"));
    assert!(done.contains("Authorization complete"));
    let callback = waiting.await.unwrap().unwrap();
    assert_eq!(callback.code, "c+1");
    assert_eq!(callback.iss.as_deref(), Some("https://a"));
}

#[tokio::test]
async fn loopback_answers_on_the_path_of_a_custom_redirect() {
    let redirect_uri = url::Url::parse("https://tunnel.example/oauth/done").unwrap();
    let listener = LoopbackListener::bind(0).await.unwrap();
    let address = listener.redirect_uri().to_owned();
    let listener = Arc::new(listener.redirect_to(&redirect_uri));
    assert_eq!(listener.redirect_uri(), "https://tunnel.example/oauth/done");
    let waiting = {
        let listener = Arc::clone(&listener);
        tokio::spawn(async move { listener.accept("s").await })
    };

    let host = address
        .trim_start_matches("http://")
        .split('/')
        .next()
        .unwrap();
    let mut stream = tokio::net::TcpStream::connect(host).await.unwrap();
    stream
        .write_all(b"GET /oauth/done?code=c&state=s HTTP/1.1\r\n\r\n")
        .await
        .unwrap();

    assert_eq!(waiting.await.unwrap().unwrap().code, "c");
}

#[tokio::test]
async fn loopback_rejects_a_forged_state_and_reports_denial() {
    let listener = Arc::new(LoopbackListener::bind(0).await.unwrap());

    let waiting = {
        let listener = Arc::clone(&listener);
        tokio::spawn(async move { listener.accept("s1").await })
    };
    redirect(&listener, "/callback?code=c&state=forged").await;
    assert_matches!(waiting.await.unwrap(), Err(OAuthError::Callback(_)));

    let waiting = {
        let listener = Arc::clone(&listener);
        tokio::spawn(async move { listener.accept("s2").await })
    };
    let page = redirect(&listener, "/callback?error=access_denied&state=s2").await;
    assert!(page.contains("Authorization failed"));
    assert_matches!(
        waiting.await.unwrap(),
        Err(OAuthError::Provider { error, .. }) if error == "access_denied"
    );
}

#[test]
fn pkce_challenge_is_the_s256_of_the_verifier() {
    use base64::Engine;
    use sha2::Digest;

    let pkce = Pkce::generate();
    assert_eq!(pkce.verifier().len(), 43);
    assert_eq!(
        pkce.challenge(),
        base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(sha2::Sha256::digest(pkce.verifier().as_bytes()))
    );
    assert_ne!(Pkce::generate().verifier(), pkce.verifier());
    assert_ne!(random_state(), random_state());
}

#[test]
fn tokens_round_trip_without_leaking_in_debug() {
    let tokens = OAuthTokens {
        access_token: "secret-access".into(),
        refresh_token: Some("secret-refresh".into()),
        expires_at: Some(42),
        scope: None,
    };
    let stored: OAuthTokens =
        serde_json::from_str(&serde_json::to_string(&tokens).unwrap()).unwrap();
    assert_eq!(stored, tokens);
    assert!(!format!("{tokens:?}").contains("secret"));
}

#[test]
fn a_pasted_redirect_completes_like_the_listener() {
    let callback = Callback::from_redirect(
        " http://127.0.0.1:1/callback?code=c%2B1&state=s1&iss=https%3A%2F%2Fa ",
        "s1",
    )
    .unwrap();
    assert_eq!(callback.code, "c+1");
    assert_eq!(callback.iss.as_deref(), Some("https://a"));

    assert_matches!(
        Callback::from_redirect("http://127.0.0.1:1/callback?code=c&state=forged", "s1"),
        Err(OAuthError::Callback(_))
    );
    assert_matches!(
        Callback::from_redirect("http://x/callback?error=access_denied&state=s1", "s1"),
        Err(OAuthError::Provider { error, .. }) if error == "access_denied"
    );
    assert_matches!(
        Callback::from_redirect("code=c&state=s1", "s1"),
        Err(OAuthError::Callback(_))
    );
}

/// A store whose holders take turns, like the vault's file lock.
#[derive(Clone, Default)]
struct LockedStore(MemoryStore, Arc<tokio::sync::Mutex<()>>);

impl TokenStore for LockedStore {
    fn load(&self) -> Option<OAuthTokens> {
        self.0.load()
    }

    fn save(&self, tokens: &OAuthTokens) {
        self.0.save(tokens);
    }

    fn lock(&self) -> LockFuture<'_> {
        Box::pin(async { Box::new(Arc::clone(&self.1).lock_owned().await) as StoreLock })
    }
}

#[tokio::test]
async fn holders_renewing_at_once_spend_the_refresh_token_once() {
    let mut routes = spec_routes();
    routes.insert(
        "/oauth/token",
        (
            StatusCode::OK,
            json!({"access_token": "access-2", "refresh_token": "refresh-2", "expires_in": 3600}),
        ),
    );
    let (http, seen) = server(routes);
    let client = discover_with(http, ENDPOINT, None)
        .await
        .unwrap()
        .client(ClientCredentials::public("client-1"));
    let store = LockedStore::default();
    let first = OAuthAuthorizer::new(client.clone(), expired_tokens()).store(store.clone());
    let second = OAuthAuthorizer::new(client, expired_tokens()).store(store.clone());

    let (a, b) = tokio::join!(first.authorization(), second.authorization());
    assert_eq!(a.unwrap().as_deref(), Some("Bearer access-2"));
    assert_eq!(b.unwrap().as_deref(), Some("Bearer access-2"));
    let refreshes = seen
        .lock()
        .unwrap()
        .iter()
        .filter(|seen| seen.path == "/oauth/token")
        .count();
    assert_eq!(refreshes, 1);
}

/// MOCKED: an issuer that rotates on receipt, then answers slowly.
#[tokio::test]
async fn a_refresh_its_caller_gave_up_on_is_kept_for_the_next() {
    let spent = Arc::new(Mutex::new(Vec::<String>::new()));
    let token_endpoint = {
        let spent = Arc::clone(&spent);
        let routes = Arc::new(spec_routes());
        service_fn(move |req: Request| {
            let (spent, routes) = (Arc::clone(&spent), Arc::clone(&routes));
            async move {
                let path = req
                    .uri()
                    .path()
                    .map(|path| path.as_encoded_str().into_owned())
                    .unwrap_or_default();
                let body = req.into_body().collect().await.unwrap().to_bytes();
                let (status, value) = if path == "/oauth/token" {
                    let refresh = form(&String::from_utf8_lossy(&body))["refresh_token"].clone();
                    let reused = spent.lock().unwrap().contains(&refresh);
                    spent.lock().unwrap().push(refresh);
                    if reused {
                        (StatusCode::BAD_REQUEST, json!({"error": "invalid_grant"}))
                    } else {
                        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                        (
                            StatusCode::OK,
                            json!({
                                "access_token": "access-2",
                                "refresh_token": "refresh-2",
                                "expires_in": 3600,
                            }),
                        )
                    }
                } else {
                    routes
                        .get(path.as_str())
                        .cloned()
                        .unwrap_or((StatusCode::NOT_FOUND, json!({"error": "not_found"})))
                };
                Ok::<_, OpaqueError>(
                    Response::builder()
                        .status(status)
                        .header("content-type", "application/json")
                        .body(Body::from(serde_json::to_vec(&value).unwrap()))
                        .unwrap(),
                )
            }
        })
        .boxed()
    };
    let client = discover_with(Fetcher::with_client(token_endpoint), ENDPOINT, None)
        .await
        .unwrap()
        .client(ClientCredentials::public("client-1"));
    let store = MemoryStore::default();
    let authorizer = OAuthAuthorizer::new(client, expired_tokens()).store(store.clone());

    let gave_up = tokio::time::timeout(
        std::time::Duration::from_millis(50),
        authorizer.authorization(),
    )
    .await;
    assert!(gave_up.is_err());
    assert_eq!(
        authorizer.authorization().await.unwrap().as_deref(),
        Some("Bearer access-2")
    );
    assert_eq!(*spent.lock().unwrap(), ["refresh-1"]);
    assert_eq!(store.saved(), ["access-2"]);
}

/// MOCKED: an issuer that never answers a refresh.
#[tokio::test]
async fn a_stalled_issuer_does_not_wedge_the_authorizer() {
    let routes = Arc::new(spec_routes());
    let stalled = service_fn(move |req: Request| {
        let routes = Arc::clone(&routes);
        async move {
            let path = req
                .uri()
                .path()
                .map(|path| path.as_encoded_str().into_owned())
                .unwrap_or_default();
            if path == "/oauth/token" {
                std::future::pending::<()>().await;
            }
            let (status, value) = routes
                .get(path.as_str())
                .cloned()
                .unwrap_or((StatusCode::NOT_FOUND, json!({"error": "not_found"})));
            Ok::<_, OpaqueError>(
                Response::builder()
                    .status(status)
                    .header("content-type", "application/json")
                    .body(Body::from(serde_json::to_vec(&value).unwrap()))
                    .unwrap(),
            )
        }
    })
    .boxed();
    let http = Fetcher::with_client(stalled).with_timeout(std::time::Duration::from_millis(100));
    let client = discover_with(http, ENDPOINT, None)
        .await
        .unwrap()
        .client(ClientCredentials::public("client-1"));
    let authorizer = OAuthAuthorizer::new(client, expired_tokens());

    let gave_up = tokio::time::timeout(
        std::time::Duration::from_millis(20),
        authorizer.authorization(),
    )
    .await;
    assert!(gave_up.is_err());
    let next = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        authorizer.authorization(),
    )
    .await
    .expect("the authorizer is wedged");
    assert_eq!(next.unwrap().as_deref(), Some("Bearer access-1"));
}

/// MOCKED: an authorization server that registers anyone.
#[tokio::test]
async fn registration_names_the_application_type_its_redirect_implies() {
    let mut routes = spec_routes();
    routes.insert(
        "/oauth/register",
        (StatusCode::CREATED, json!({"client_id": "client-1"})),
    );
    let (http, seen) = server(routes);
    let discovery = discover_with(http, ENDPOINT, None).await.unwrap();
    let redirects = [
        ("http://127.0.0.1:9999/callback", "native"),
        ("http://localhost:9999/callback", "native"),
        ("http://[::1]:9999/callback", "native"),
        ("com.example.app:/callback", "native"),
        ("https://app.example/callback", "web"),
    ];
    for (redirect, _) in redirects {
        let registration = ClientRegistration {
            client_name: "probe".into(),
            redirect_uri: redirect.into(),
            client_uri: None,
            scope: None,
        };
        discovery.register(&registration).await.unwrap();
    }
    let overridden = discovery.with_application_type(ApplicationType::Web);
    overridden
        .register(&ClientRegistration::new("probe", redirects[0].0))
        .await
        .unwrap();

    let sent: Vec<Value> = seen
        .lock()
        .unwrap()
        .iter()
        .filter(|seen| seen.path == "/oauth/register")
        .map(|seen| serde_json::from_str::<Value>(&seen.body).unwrap()["application_type"].clone())
        .collect();
    let mut expected: Vec<Value> = redirects.iter().map(|(_, kind)| json!(kind)).collect();
    expected.push(json!("web"));
    assert_eq!(sent, expected);
}
