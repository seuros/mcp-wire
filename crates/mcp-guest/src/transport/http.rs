use rama::telemetry::tracing;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Duration;

use rama::Service;
use rama::bytes::Bytes;
use rama::error::extra::OpaqueError;
use rama::http::Body;
use rama::http::Request;
use rama::http::Response;
use rama::http::StatusCode;
use rama::http::body::util::BodyExt;
use rama::http::client::EasyHttpWebClient;
use rama::http::header::ACCEPT;
use rama::http::header::AUTHORIZATION;
use rama::http::header::CONTENT_TYPE;
use rama::http::header::WWW_AUTHENTICATE;
use rama::service::BoxService;
use tokio::sync::Mutex;
use tokio::sync::Notify;
use tokio::sync::mpsc;
use tokio_stream::StreamExt;
use url::Url;

use crate::auth::Authorizer;
use crate::auth::Challenge;
use crate::error::GuestError;
use crate::lock::lock;
use crate::protocol::InitializeResult;
use crate::stateless::HttpLink;
use serde::Deserialize;
use serde_json::Value;

const MIME_APPLICATION_JSON: &str = "application/json";
const MIME_TEXT_EVENT_STREAM: &str = "text/event-stream";
use crate::protocol::JsonRpcMessage;
use crate::protocol::JsonRpcRequest;
use crate::protocol::JsonRpcResponse;
use crate::transport::MessageTransport;
use crate::transport::RequestLifetime;
use crate::transport::TransportFuture;

const HEADER_SESSION_ID: &str = "Mcp-Session-Id";
const HEADER_PROTOCOL_VERSION: &str = "Mcp-Protocol-Version";
const HEADER_LAST_EVENT_ID: &str = "Last-Event-ID";
const RECOVERY_DEADLINE: Duration = Duration::from_secs(10);

const SESSION_HEADERS: [&str; 3] = [
    HEADER_SESSION_ID,
    HEADER_PROTOCOL_VERSION,
    HEADER_LAST_EVENT_ID,
];

async fn abort_and_join(task: Option<tokio::task::JoinHandle<()>>) {
    if let Some(task) = task {
        task.abort();
        let _ = task.await;
    }
}

fn with_headers<'a>(
    builder: rama::http::request::Builder,
    headers: impl IntoIterator<Item = (&'a str, Option<&'a str>)>,
) -> rama::http::request::Builder {
    headers
        .into_iter()
        .filter_map(|(name, value)| Some((name, value?)))
        .fold(builder, |builder, (name, value)| {
            builder.header(name, value)
        })
}

pub(crate) type HttpClient = BoxService<Request, Response, OpaqueError>;

type Refusal = (Option<String>, Challenge);
type Refreshed = tokio::sync::watch::Receiver<Option<Result<bool, GuestError>>>;

#[derive(Default)]
struct Reauthorizing {
    last: Option<(Refusal, Refreshed)>,
    tasks: tokio::task::JoinSet<()>,
}

#[derive(Debug, Default)]
struct StreamCursor {
    last_event_id: Option<String>,
    retry: Option<Duration>,
    answered: bool,
}

mod lifecycle;
use lifecycle::{HttpSessionEvent, HttpSseEvent, Lifecycle, SessionIdentity};

mod stateless;
use stateless::Exchange;
use stateless::stateless_request;

#[derive(Clone)]
pub struct HttpClientConfig {
    pub endpoint: Url,
    pub open_sse_stream: bool,
    pub reconnect_delay: Duration,
    pub default_headers: Vec<(String, String)>,
    pub authorizer: Option<Arc<dyn Authorizer>>,
}

impl std::fmt::Debug for HttpClientConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HttpClientConfig")
            .field("endpoint", &self.endpoint)
            .field("open_sse_stream", &self.open_sse_stream)
            .field("reconnect_delay", &self.reconnect_delay)
            .field("default_headers", &self.default_headers.len())
            .field("authorizer", &self.authorizer.is_some())
            .finish()
    }
}

impl HttpClientConfig {
    pub fn new(endpoint: Url) -> Self {
        Self {
            endpoint,
            open_sse_stream: true,
            reconnect_delay: Duration::from_millis(500),
            default_headers: Vec::new(),
            authorizer: None,
        }
    }
}

pub struct HttpTransport {
    inner: Arc<HttpTransportInner>,
}

struct HttpTransportInner {
    client: HttpClient,
    endpoint: Url,
    open_sse_stream: bool,
    reconnect_delay: Duration,
    recovery_lock: Mutex<()>,
    default_headers: Vec<(String, String)>,
    authorizer: Option<Arc<dyn Authorizer>>,
    inbound_tx: mpsc::Sender<JsonRpcMessage>,
    inbound_rx: Mutex<mpsc::Receiver<JsonRpcMessage>>,
    lifecycle: std::sync::Mutex<Lifecycle>,
    closed: AtomicBool,
    initialize_ready: Notify,
    shutdown_notify: Notify,
    exchanges: std::sync::Mutex<std::collections::HashMap<String, (Arc<Notify>, bool)>>,
    reauthorizing: std::sync::Mutex<Reauthorizing>,
    after_probe: AtomicBool,
    link: Arc<HttpLink>,
}

impl HttpTransport {
    pub fn new(config: HttpClientConfig) -> Arc<Self> {
        Self::with_client(config, EasyHttpWebClient::default().boxed())
    }

    pub(crate) fn link(&self) -> Arc<HttpLink> {
        Arc::clone(&self.inner.link)
    }

    fn with_client(config: HttpClientConfig, client: HttpClient) -> Arc<Self> {
        let (inbound_tx, inbound_rx) = mpsc::channel(256);
        Arc::new(Self {
            inner: Arc::new(HttpTransportInner {
                client,
                endpoint: config.endpoint,
                open_sse_stream: config.open_sse_stream,
                reconnect_delay: config.reconnect_delay,
                recovery_lock: Mutex::new(()),
                default_headers: config.default_headers,
                link: Arc::default(),
                authorizer: config.authorizer,
                inbound_tx,
                inbound_rx: Mutex::new(inbound_rx),
                lifecycle: std::sync::Mutex::new(Lifecycle::new(config.reconnect_delay)),
                closed: AtomicBool::new(false),
                initialize_ready: Notify::new(),
                shutdown_notify: Notify::new(),
                exchanges: std::sync::Mutex::default(),
                reauthorizing: std::sync::Mutex::default(),
                after_probe: AtomicBool::new(false),
            }),
        })
    }
}

impl Drop for HttpTransport {
    fn drop(&mut self) {
        self.inner.closed.store(true, Ordering::SeqCst);
        self.inner.lifecycle().close();
        self.inner.shutdown_notify.notify_waiters();
        self.inner.initialize_ready.notify_waiters();
    }
}

impl HttpTransportInner {
    fn endpoint_request<'a>(
        &self,
        method: &str,
        headers: impl IntoIterator<Item = (&'a str, Option<&'a str>)>,
    ) -> rama::http::request::Builder {
        let builder = Request::builder()
            .method(method)
            .uri(self.endpoint.as_str());
        with_headers(builder, headers)
    }

    fn ensure_open(&self) -> Result<(), GuestError> {
        if self.closed.load(Ordering::Acquire) {
            return Err(GuestError::Disconnected);
        }
        Ok(())
    }

    fn lifecycle(&self) -> std::sync::MutexGuard<'_, Lifecycle> {
        lock(&self.lifecycle)
    }

    fn current_lifecycle(
        &self,
        generation: u64,
    ) -> Result<std::sync::MutexGuard<'_, Lifecycle>, GuestError> {
        let lifecycle = self.lifecycle();
        self.ensure_open()?;
        let data = lifecycle.data().ok_or(GuestError::Disconnected)?;
        if data.session.generation != generation {
            return Err(GuestError::SessionExpired);
        }
        Ok(lifecycle)
    }

    async fn send_message(
        self: Arc<Self>,
        message: JsonRpcMessage,
        exchange: Option<Exchange>,
        lifetime: Option<&RequestLifetime>,
    ) -> Result<(), GuestError> {
        self.ensure_open()?;
        if let Some(request) = stateless_request(&message, &self.link) {
            return self
                .send_stateless(&message, request, exchange, lifetime)
                .await;
        }

        let recovering = !is_initialize_request(&message);
        if recovering && self.lifecycle().data().is_some_and(|data| data.lost) {
            self.recover_session().await?;
        }
        match self.send_message_once(&message, true, lifetime).await {
            Err(GuestError::SessionExpired) if recovering => {
                self.recover_session().await?;
                self.send_message_once(&message, true, lifetime).await?;
            }
            result => result?,
        }

        if is_initialized_notification(&message) {
            self.lifecycle().advance(HttpSessionEvent::Initialized)?;
            self.ensure_sse_task().await;
        }

        Ok(())
    }

    async fn send_message_once(
        self: &Arc<Self>,
        message: &JsonRpcMessage,
        deliver_inbound: bool,
        lifetime: Option<&RequestLifetime>,
    ) -> Result<(), GuestError> {
        self.ensure_open()?;
        let initialize_request = is_initialize_request(message);
        if initialize_request {
            let mut lifecycle = self.lifecycle();
            lifecycle.advance(HttpSessionEvent::BeginInitialization)?;
            lifecycle
                .data_mut()
                .ok_or(GuestError::Disconnected)?
                .cached_initialize
                .get_or_insert_with(|| message.clone());
        }

        let (response, session) = self
            .post(message, initialize_request, &[], lifetime)
            .await?;

        self.handle_post_response(response, initialize_request, deliver_inbound, session)
            .await
    }

    async fn post(
        &self,
        message: &JsonRpcMessage,
        initialize_request: bool,
        mirrored: &[(String, String)],
        lifetime: Option<&RequestLifetime>,
    ) -> Result<(Response, SessionIdentity), GuestError> {
        let probe = matches!(
            message,
            JsonRpcMessage::Request(request) if request.method == "server/discover"
        );
        let after_probe = if probe {
            self.after_probe.store(true, Ordering::Release);
            false
        } else {
            initialize_request && self.after_probe.swap(false, Ordering::AcqRel)
        };
        self.authorized(after_probe, |authorization| {
            let post =
                self.build_post_request(message, initialize_request, mirrored, authorization)?;
            if let Some(lifetime) = lifetime {
                lifetime.check()?;
            }
            Ok(post)
        })
        .await
    }

    async fn get(
        &self,
        resume: Option<(&str, u64)>,
    ) -> Result<(Response, SessionIdentity), GuestError> {
        self.authorized(false, |authorization| {
            self.build_get_request(resume, authorization)
        })
        .await
    }

    async fn authorized(
        &self,
        after_probe: bool,
        build: impl Fn(Option<&str>) -> Result<(Request, SessionIdentity), GuestError>,
    ) -> Result<(Response, SessionIdentity), GuestError> {
        let mut reauthorized = false;
        loop {
            let authorization = self.authorization().await?;
            self.ensure_open()?;
            let (request, session) = build(authorization.as_deref())?;
            let response = self.client.serve(request).await.map_err(http_error)?;
            if let Some(response) = self
                .check_authorized(
                    response,
                    authorization.as_deref(),
                    &mut reauthorized,
                    after_probe,
                )
                .await?
            {
                return Ok((response, session));
            }
        }
    }

    async fn authorization(&self) -> Result<Option<String>, GuestError> {
        match &self.authorizer {
            Some(authorizer) => authorizer.authorization().await,
            None => Ok(None),
        }
    }

    fn reauthorizing(&self) -> std::sync::MutexGuard<'_, Reauthorizing> {
        lock(&self.reauthorizing)
    }

    fn refresh(&self, refusal: &Refusal, after_probe: bool) -> Option<Refreshed> {
        let authorizer = Arc::clone(self.authorizer.as_ref()?);
        let mut reauthorizing = self.reauthorizing();
        if self.closed.load(Ordering::Acquire) {
            return None;
        }
        if let Some((last, refreshed)) = &reauthorizing.last
            && last == refusal
        {
            let shared = matches!(*refreshed.borrow(), None | Some(Ok(true)));
            if shared || after_probe {
                return Some(refreshed.clone());
            }
        }
        while reauthorizing.tasks.try_join_next().is_some() {}
        let (outcome, refreshed) = tokio::sync::watch::channel(None);
        let (rejected, challenge) = refusal.clone();
        reauthorizing.tasks.spawn(async move {
            let fresh = authorizer
                .unauthorized(rejected.as_deref(), &challenge)
                .await;
            let _ = outcome.send(Some(fresh));
        });
        reauthorizing.last = Some((refusal.clone(), refreshed.clone()));
        Some(refreshed)
    }

    fn refused(&self, refusal: Refusal) -> GuestError {
        let (_, settled) = tokio::sync::watch::channel(Some(Ok(false)));
        self.reauthorizing().last = Some((refusal.clone(), settled));
        GuestError::Unauthorized(refusal.1)
    }

    /// Pass a response through unless it is a 401. A 401 gets one chance at
    /// fresh credentials (`None`: replay the request); after that, or with
    /// nothing to refresh, it is [`GuestError::Unauthorized`].
    async fn check_authorized(
        &self,
        response: Response,
        sent: Option<&str>,
        reauthorized: &mut bool,
        after_probe: bool,
    ) -> Result<Option<Response>, GuestError> {
        if response.status() != StatusCode::UNAUTHORIZED {
            return Ok(Some(response));
        }
        let challenge = header_value(response.headers(), WWW_AUTHENTICATE)
            .map(Challenge::parse)
            .unwrap_or_default();
        let refusal = (sent.map(str::to_owned), challenge);
        if *reauthorized {
            return Err(self.refused(refusal));
        }
        let Some(mut refreshed) = self.refresh(&refusal, after_probe) else {
            return Err(GuestError::Unauthorized(refusal.1));
        };
        let fresh = refreshed
            .wait_for(Option::is_some)
            .await
            .map_err(|_| GuestError::Disconnected)?;
        match &*fresh {
            Some(Ok(true)) => {
                *reauthorized = true;
                Ok(None)
            }
            Some(Err(error)) => Err(error.clone_for_fanout()),
            _ => Err(GuestError::Unauthorized(refusal.1)),
        }
    }

    fn build_post_request(
        &self,
        message: &JsonRpcMessage,
        initialize_request: bool,
        mirrored: &[(String, String)],
        authorization: Option<&str>,
    ) -> Result<(Request, SessionIdentity), GuestError> {
        let body = serde_json::to_vec(message)?;
        let mirrored_headers = mirrored
            .iter()
            .map(|(name, value)| (name.as_str(), Some(value.as_str())));
        let mut builder = self.endpoint_request(
            "POST",
            std::iter::once((CONTENT_TYPE.as_str(), Some(MIME_APPLICATION_JSON)))
                .chain(mirrored_headers),
        );
        let session = if mirrored.is_empty() {
            let lifecycle = self.lifecycle();
            let data = lifecycle.data().ok_or(GuestError::Disconnected)?;
            if !initialize_request {
                if data.lost && !is_initialized_notification(message) {
                    return Err(GuestError::SessionExpired);
                }
                builder = with_headers(
                    builder,
                    [
                        (HEADER_SESSION_ID, data.session.id.as_deref()),
                        (HEADER_PROTOCOL_VERSION, data.negotiated_version.as_deref()),
                    ],
                );
            }
            data.session.clone()
        } else {
            SessionIdentity::default()
        };

        let mut protected = vec![CONTENT_TYPE.as_str()];
        protected.extend(SESSION_HEADERS);
        protected.extend(mirrored.iter().map(|(name, _)| name.as_str()));
        builder = self.apply_default_headers(
            builder,
            Some("application/json, text/event-stream"),
            authorization,
            &protected,
        );

        Ok((builder.body(Body::from(body)).map_err(http_error)?, session))
    }

    async fn handle_post_response(
        self: &Arc<Self>,
        response: Response,
        initialize_request: bool,
        deliver_inbound: bool,
        session: SessionIdentity,
    ) -> Result<(), GuestError> {
        let generation = session.generation;
        let status = response.status();
        if status.is_success() {
            match self.capture_session_id(response.headers(), generation) {
                Err(GuestError::SessionExpired) if !initialize_request => {}
                result => result?,
            }
        }
        match status {
            StatusCode::OK => {}
            StatusCode::ACCEPTED | StatusCode::NO_CONTENT => return Ok(()),
            status => {
                let body = match status {
                    StatusCode::NOT_FOUND => None,
                    _ => collect_body_string(response).await,
                };
                if self.lost_session(status, body.as_deref(), &session)? {
                    return Err(GuestError::SessionExpired);
                }
                return Err(GuestError::Http(format!(
                    "http POST {} returned {}{}",
                    self.endpoint,
                    status,
                    format_body_suffix(body.as_deref()),
                )));
            }
        }

        let content_type = header_value(response.headers(), CONTENT_TYPE).unwrap_or_default();
        if content_type.starts_with(MIME_APPLICATION_JSON) {
            let bytes = collect_body_bytes(response).await?;
            if bytes.is_empty() {
                return Ok(());
            }

            let message: JsonRpcMessage = serde_json::from_slice(&bytes)?;
            self.inspect_inbound_message(&message, initialize_request, generation)
                .await?;
            if deliver_inbound {
                self.enqueue_message(message).await?;
            }
            Ok(())
        } else if content_type.starts_with(MIME_TEXT_EVENT_STREAM) {
            let this = Arc::clone(self);
            let mut lifecycle = self.lifecycle();
            let data = lifecycle.data_mut().ok_or(GuestError::Disconnected)?;
            while data.streams.try_join_next().is_some() {}
            data.streams.spawn(async move {
                this.follow_post_stream(response, initialize_request, deliver_inbound, generation)
                    .await;
            });
            Ok(())
        } else {
            Err(GuestError::Http(format!(
                "http POST {} returned unsupported content-type {}",
                self.endpoint, content_type
            )))
        }
    }

    async fn inspect_inbound_message(
        self: &Arc<Self>,
        message: &JsonRpcMessage,
        initialize_request: bool,
        generation: u64,
    ) -> Result<(), GuestError> {
        if !initialize_request {
            return Ok(());
        }

        let JsonRpcMessage::Response(JsonRpcResponse {
            id,
            result: Some(result),
            error: None,
            ..
        }) = message
        else {
            return Ok(());
        };

        if *id != Some(serde_json::json!(crate::protocol::INITIALIZE_REQUEST_ID)) {
            return Ok(());
        }

        let initialize = InitializeResult::deserialize(result)?;
        let mut lifecycle = self.current_lifecycle(generation)?;
        lifecycle.advance(HttpSessionEvent::Negotiated)?;
        lifecycle
            .data_mut()
            .ok_or(GuestError::Disconnected)?
            .negotiated_version = Some(initialize.protocol_version);
        self.initialize_ready.notify_waiters();
        Ok(())
    }

    async fn ensure_sse_task(self: &Arc<Self>) {
        let mut lifecycle = self.lifecycle();
        if !self.open_sse_stream || !lifecycle.sse_enabled() || self.closed.load(Ordering::Relaxed)
        {
            return;
        }

        if lifecycle
            .data()
            .is_none_or(|data| data.session.id.is_none())
        {
            return;
        }

        if let Some(handle) = lifecycle.stream().and_then(|stream| stream.task.as_ref())
            && !handle.is_finished()
        {
            return;
        }
        if !lifecycle.sse(HttpSseEvent::Connect) {
            return;
        }

        let this = Arc::clone(self);
        let Some(stream) = lifecycle.stream() else {
            return;
        };
        stream.task = Some(tokio::spawn(async move {
            this.run_sse_loop().await;
        }));
    }

    async fn run_sse_loop(self: Arc<Self>) {
        loop {
            if self.closed.load(Ordering::Relaxed) || !self.lifecycle().sse_enabled() {
                break;
            }
            if !self.lifecycle().sse(HttpSseEvent::Connect) {
                break;
            }

            let (response, session) = match self.get(None).await {
                Ok(response) => response,
                Err(
                    error @ (GuestError::Unauthorized(_)
                    | GuestError::Disconnected
                    | GuestError::Protocol(_)),
                ) => {
                    tracing::debug!(error = %error, "sse stream unavailable");
                    break;
                }
                Err(error) => {
                    tracing::warn!(error = %error, "sse connection failed");
                    if !self.wait_for_retry().await {
                        break;
                    }
                    continue;
                }
            };

            match response.status() {
                StatusCode::OK => {
                    let generation = session.generation;
                    if self
                        .capture_session_id(response.headers(), generation)
                        .is_err()
                    {
                        break;
                    }
                    if !self.lifecycle().sse(HttpSseEvent::Connected) {
                        break;
                    }
                    if let Some(content_type) = header_value(response.headers(), CONTENT_TYPE)
                        && !content_type.starts_with(MIME_TEXT_EVENT_STREAM)
                    {
                        tracing::warn!(content_type, "unexpected sse content type");
                        break;
                    }

                    if let Some(reconnect) = self
                        .lifecycle()
                        .stream()
                        .and_then(|stream| stream.reconnect.as_mut())
                    {
                        reconnect.succeeded();
                    }
                    let mut cursor = StreamCursor::default();
                    if let Err(error) = self
                        .consume_sse_response(response, &mut cursor, true, false, true, generation)
                        .await
                    {
                        tracing::warn!(error = %error, "sse stream ended with error");
                    }
                }
                StatusCode::METHOD_NOT_ALLOWED => {
                    self.lifecycle().sse(HttpSseEvent::Disable);
                    break;
                }
                StatusCode::NOT_FOUND => {
                    let _ = self.lost_session(StatusCode::NOT_FOUND, None, &session);
                    break;
                }
                status => {
                    let body = collect_body_string(response).await;
                    if !matches!(
                        self.lost_session(status, body.as_deref(), &session),
                        Ok(false)
                    ) {
                        break;
                    }
                    tracing::warn!(
                        status = %status,
                        body = %body.unwrap_or_default(),
                        "sse connection rejected"
                    );
                }
            }

            if !self.wait_for_retry().await {
                break;
            }
        }
    }

    fn build_get_request(
        &self,
        resume: Option<(&str, u64)>,
        authorization: Option<&str>,
    ) -> Result<(Request, SessionIdentity), GuestError> {
        let lifecycle = match resume {
            Some((_, generation)) => self.current_lifecycle(generation)?,
            None => self.lifecycle(),
        };
        let data = lifecycle.data().ok_or(GuestError::Disconnected)?;
        let session_id = data
            .session
            .id
            .as_deref()
            .ok_or_else(|| GuestError::Protocol("http session not initialized".to_string()))?;

        let builder = self.endpoint_request(
            "GET",
            [
                (HEADER_SESSION_ID, Some(session_id)),
                (HEADER_PROTOCOL_VERSION, data.negotiated_version.as_deref()),
                (
                    HEADER_LAST_EVENT_ID,
                    resume.map(|(id, _)| id).or(data.last_event_id.as_deref()),
                ),
            ],
        );
        let builder = self.apply_default_headers(
            builder,
            Some(MIME_TEXT_EVENT_STREAM),
            authorization,
            &SESSION_HEADERS,
        );

        Ok((
            builder.body(Body::empty()).map_err(http_error)?,
            data.session.clone(),
        ))
    }

    /// Read a POST's SSE stream to its response. A connection that drops
    /// before the response arrived is resumed with a GET naming the stream's
    /// last event, as often as it drops (2025-11-25 transports, resumability).
    async fn follow_post_stream(
        self: Arc<Self>,
        mut response: Response,
        initialize_request: bool,
        deliver_inbound: bool,
        generation: u64,
    ) {
        let mut cursor = StreamCursor::default();
        let Some(mut backoff) = lifecycle::resume_retry(self.reconnect_delay) else {
            return;
        };
        loop {
            if let Err(error) = self
                .consume_sse_response(
                    response,
                    &mut cursor,
                    false,
                    initialize_request,
                    deliver_inbound,
                    generation,
                )
                .await
            {
                tracing::warn!(error = %error, "post sse stream failed");
            }
            if cursor.answered {
                return;
            }
            let Some(last_event_id) = cursor.last_event_id.clone() else {
                return;
            };
            let Some(resumed) = self
                .resume_stream(&last_event_id, &mut cursor, &mut backoff, generation)
                .await
            else {
                return;
            };
            response = resumed;
        }
    }

    /// Reconnect the stream `last_event_id` belongs to, after a backoff no
    /// shorter than the `retry` it asked for. `None` once the session moved
    /// on, the transport closed, the server refused, or the backoff ran out.
    async fn resume_stream(
        &self,
        last_event_id: &str,
        cursor: &mut StreamCursor,
        backoff: &mut chrono_machines::Retry,
        generation: u64,
    ) -> Option<Response> {
        loop {
            let delay = at_least_retry(backoff.failed(rand::random()).ok()?, cursor.retry);
            let shutdown = self.shutdown_notify.notified();
            tokio::pin!(shutdown);
            shutdown.as_mut().enable();
            tokio::select! {
                () = tokio::time::sleep(delay) => {}
                () = shutdown => return None,
            }
            let (response, session) = match self.get(Some((last_event_id, generation))).await {
                Ok(response) => response,
                Err(
                    GuestError::Unauthorized(_)
                    | GuestError::SessionExpired
                    | GuestError::Disconnected
                    | GuestError::Protocol(_),
                ) => {
                    return None;
                }
                Err(error) => {
                    tracing::warn!(error = %error, "post sse resume failed");
                    continue;
                }
            };
            let status = response.status();
            if status == StatusCode::OK {
                backoff.succeeded();
                return Some(response);
            }
            let body = match status {
                StatusCode::NOT_FOUND => None,
                _ => collect_body_string(response).await,
            };
            if !matches!(
                self.lost_session(status, body.as_deref(), &session),
                Ok(false)
            ) {
                return None;
            }
            tracing::warn!(status = %status, "post sse resume rejected");
            if status != StatusCode::TOO_MANY_REQUESTS && !status.is_server_error() {
                return None;
            }
        }
    }

    async fn consume_sse_response(
        self: &Arc<Self>,
        response: Response,
        cursor: &mut StreamCursor,
        track_last_event_id: bool,
        initialize_request_context: bool,
        deliver_inbound: bool,
        generation: u64,
    ) -> Result<(), GuestError> {
        let mut stream = response.into_body().into_string_data_event_stream();

        while let Some(event) = stream.next().await {
            let event = event.map_err(|error| GuestError::Http(describe_error(&*error)))?;
            // An event without an id, a keep-alive or a bare `retry`, leaves
            // the last event id as it was (WHATWG SSE, dispatch).
            if let Some(id) = event.id() {
                cursor.last_event_id = Some(id.to_owned());
            }
            if let Some(retry) = event.retry() {
                cursor.retry = Some(retry);
            }
            {
                match self.current_lifecycle(generation) {
                    Ok(mut lifecycle) => {
                        if let Some(retry) = event.retry()
                            && let Some(stream) = lifecycle.stream()
                        {
                            stream.retry = Some(retry);
                        }
                        if track_last_event_id
                            && let Some(id) = event.id()
                            && let Some(data) = lifecycle.data_mut()
                        {
                            data.last_event_id = Some(id.to_owned());
                        }
                    }
                    Err(GuestError::SessionExpired)
                        if !track_last_event_id && !initialize_request_context => {}
                    Err(error) => return Err(error),
                }
            }
            let Some(data) = event.into_data() else {
                continue;
            };
            if data.trim().is_empty() {
                continue;
            }
            let message: JsonRpcMessage = serde_json::from_str(&data)?;
            cursor.answered |= matches!(message, JsonRpcMessage::Response(_));
            self.inspect_inbound_message(&message, initialize_request_context, generation)
                .await?;
            if deliver_inbound {
                self.enqueue_message(message).await?;
            }
        }

        Ok(())
    }

    async fn enqueue_message(&self, message: JsonRpcMessage) -> Result<(), GuestError> {
        self.inbound_tx
            .send(message)
            .await
            .map_err(|_| GuestError::Disconnected)
    }

    async fn wait_for_retry(&self) -> bool {
        let shutdown = self.shutdown_notify.notified();
        tokio::pin!(shutdown);
        shutdown.as_mut().enable();
        let delay = {
            let mut lifecycle = self.lifecycle();
            if !lifecycle.sse(HttpSseEvent::Retry) {
                return false;
            }
            let Some(stream) = lifecycle.stream() else {
                return false;
            };
            let Some(Ok(delay)) = stream
                .reconnect
                .as_mut()
                .map(|reconnect| reconnect.failed(rand::random()))
            else {
                return false;
            };
            at_least_retry(delay, stream.retry)
        };
        tokio::select! {
            _ = tokio::time::sleep(delay) => true,
            _ = shutdown => false,
        }
    }

    fn capture_session_id(
        &self,
        headers: &rama::http::HeaderMap,
        generation: u64,
    ) -> Result<(), GuestError> {
        let mut lifecycle = self.current_lifecycle(generation)?;
        if let Some(session_id) = header_value(headers, HEADER_SESSION_ID)
            && let Some(data) = lifecycle.data_mut()
            && data.session.id.as_deref() != Some(session_id)
        {
            data.session.id = Some(Arc::from(session_id));
        }
        Ok(())
    }

    fn lost_session(
        &self,
        status: StatusCode,
        body: Option<&str>,
        session: &SessionIdentity,
    ) -> Result<bool, GuestError> {
        let lost = status == StatusCode::NOT_FOUND || is_stale_session_rejection(status, body);
        if lost {
            self.clear_session_state(session)?;
        }
        Ok(lost)
    }

    fn clear_session_state(&self, session: &SessionIdentity) -> Result<(), GuestError> {
        let mut lifecycle = self.lifecycle();
        let data = lifecycle.data_mut().ok_or(GuestError::Disconnected)?;
        if data.session != *session {
            return Err(GuestError::SessionExpired);
        }
        data.clear();
        self.link.session_lost();
        Ok(())
    }

    async fn recover_session(self: &Arc<Self>) -> Result<(), GuestError> {
        let _recovery_guard = self.recovery_lock.lock().await;

        self.ensure_open()?;

        if !self
            .lifecycle()
            .data()
            .ok_or(GuestError::Disconnected)?
            .lost
        {
            return Ok(());
        }

        let initialize_message = self
            .lifecycle()
            .data()
            .and_then(|data| data.cached_initialize.clone())
            .map(|initialize| self.reinitialize(initialize))
            .ok_or(GuestError::SessionExpired)?;
        let initialized_sent = {
            let mut lifecycle = self.lifecycle();
            self.ensure_open()?;
            lifecycle.advance(HttpSessionEvent::Recover)?;
            let data = lifecycle.data_mut().ok_or(GuestError::Disconnected)?;
            data.session.generation += 1;
            data.clear();
            self.link.session_lost();
            lifecycle.initialized()
        };

        self.stop_sse_task().await;

        tokio::time::timeout(RECOVERY_DEADLINE, async {
            self.send_message_once(&initialize_message, false, None)
                .await?;
            self.wait_for_session_ready().await?;
            if initialized_sent {
                let initialized = JsonRpcMessage::Notification(JsonRpcRequest::notification(
                    "notifications/initialized",
                    None,
                ));
                self.send_message_once(&initialized, true, None).await?;
                self.lifecycle().advance(HttpSessionEvent::Initialized)?;
            }
            Ok::<(), GuestError>(())
        })
        .await
        .map_err(|_| GuestError::Timeout(RECOVERY_DEADLINE))??;

        {
            let mut lifecycle = self.lifecycle();
            lifecycle.advance(HttpSessionEvent::Restored)?;
            let data = lifecycle.data_mut().ok_or(GuestError::Disconnected)?;
            data.session.generation += 1;
            data.lost = false;
        }
        if initialized_sent {
            self.ensure_sse_task().await;
        }
        Ok(())
    }

    fn reinitialize(&self, mut initialize: JsonRpcMessage) -> JsonRpcMessage {
        if let JsonRpcMessage::Request(request) = &mut initialize
            && let Some(Value::Object(params)) = &mut request.params
            && let Some(hook) = self.link.request_meta()
        {
            match hook("initialize") {
                Some(fresh) if !fresh.is_empty() => {
                    params.insert("_meta".to_owned(), Value::Object(fresh));
                }
                _ => {
                    params.remove("_meta");
                }
            }
        }
        initialize
    }

    async fn wait_for_session_ready(&self) -> Result<(), GuestError> {
        loop {
            let ready = self.initialize_ready.notified();
            tokio::pin!(ready);
            ready.as_mut().enable();
            if self.has_active_session().await {
                return Ok(());
            }
            self.ensure_open()?;
            ready.await;
        }
    }

    async fn has_active_session(&self) -> bool {
        self.lifecycle()
            .data()
            .is_some_and(|data| data.session.id.is_some() && data.negotiated_version.is_some())
    }

    async fn stop_sse_task(&self) {
        let handle = {
            let mut lifecycle = self.lifecycle();
            let handle = lifecycle.take_stream_task();
            lifecycle.sse(HttpSseEvent::Stop);
            handle
        };
        abort_and_join(handle).await;
    }

    async fn close_tasks(&self) {
        let (task, mut streams) = {
            let mut lifecycle = self.lifecycle();
            let task = lifecycle.take_stream_task();
            let streams = lifecycle
                .data_mut()
                .map(|data| std::mem::take(&mut data.streams));
            lifecycle.close();
            (task, streams)
        };
        self.shutdown_notify.notify_waiters();
        self.initialize_ready.notify_waiters();
        let mut refreshing = std::mem::take(&mut self.reauthorizing().tasks);
        refreshing.shutdown().await;
        abort_and_join(task).await;
        if let Some(streams) = streams.as_mut() {
            streams.shutdown().await;
        }
    }

    async fn shutdown_inner(self: Arc<Self>) -> Result<(), GuestError> {
        if self.closed.swap(true, Ordering::SeqCst) {
            return Ok(());
        }
        let (session_id, protocol_version) = {
            let lifecycle = self.lifecycle();
            lifecycle
                .data()
                .map(|data| (data.session.id.clone(), data.negotiated_version.clone()))
                .unwrap_or_default()
        };

        self.close_tasks().await;

        if let Some(session_id) = session_id {
            let builder = self.endpoint_request(
                "DELETE",
                [
                    (HEADER_SESSION_ID, Some(session_id.as_ref())),
                    (HEADER_PROTOCOL_VERSION, protocol_version.as_deref()),
                ],
            );
            let authorization = self.authorization().await.ok().flatten();
            let builder = self.apply_default_headers(
                builder,
                None,
                authorization.as_deref(),
                &SESSION_HEADERS,
            );

            if let Ok(request) = builder.body(Body::empty()) {
                let _ = self.client.serve(request).await;
            }
        }

        Ok(())
    }

    async fn force_shutdown_inner(&self) -> Result<(), GuestError> {
        self.closed.store(true, Ordering::SeqCst);
        self.close_tasks().await;
        Ok(())
    }

    fn apply_default_headers(
        &self,
        mut builder: rama::http::request::Builder,
        required_accept: Option<&str>,
        authorization: Option<&str>,
        protected_headers: &[&str],
    ) -> rama::http::request::Builder {
        let mut custom_accept: Option<String> = None;

        if let Some(authorization) = authorization {
            builder = builder.header(AUTHORIZATION, authorization);
        }

        for (name, value) in &self.default_headers {
            if protected_headers
                .iter()
                .any(|header| name.eq_ignore_ascii_case(header))
                || (authorization.is_some() && name.eq_ignore_ascii_case(AUTHORIZATION.as_str()))
            {
                continue;
            }

            if name.eq_ignore_ascii_case(ACCEPT.as_str()) {
                match &mut custom_accept {
                    Some(existing) if !value.trim().is_empty() => {
                        existing.push_str(", ");
                        existing.push_str(value);
                    }
                    Some(_) => {}
                    None if !value.trim().is_empty() => custom_accept = Some(value.clone()),
                    None => {}
                }
                continue;
            }

            builder = builder.header(name.as_str(), value.as_str());
        }

        match (required_accept, custom_accept) {
            (Some(required), Some(custom)) if !custom.trim().is_empty() => {
                builder.header(ACCEPT, format!("{required}, {custom}"))
            }
            (Some(required), _) => builder.header(ACCEPT, required),
            (None, Some(custom)) if !custom.trim().is_empty() => builder.header(ACCEPT, custom),
            _ => builder,
        }
    }
}

impl HttpTransport {
    fn send_with<'a>(
        &'a self,
        message: JsonRpcMessage,
        lifetime: Option<&'a RequestLifetime>,
    ) -> TransportFuture<'a, ()> {
        let inner = Arc::clone(&self.inner);
        let exchange = inner.register(&message);
        Box::pin(inner.send_message(message, exchange, lifetime))
    }
}

impl MessageTransport for HttpTransport {
    fn send<'a>(&'a self, message: JsonRpcMessage) -> TransportFuture<'a, ()> {
        self.send_with(message, None)
    }

    fn send_request<'a>(
        &'a self,
        request: JsonRpcRequest,
        lifetime: &'a RequestLifetime,
    ) -> TransportFuture<'a, ()> {
        self.send_with(JsonRpcMessage::Request(request), Some(lifetime))
    }

    fn recv<'a>(&'a self) -> TransportFuture<'a, JsonRpcMessage> {
        let inner = Arc::clone(&self.inner);
        Box::pin(async move {
            let shutdown = inner.shutdown_notify.notified();
            tokio::pin!(shutdown);
            shutdown.as_mut().enable();
            if inner.closed.load(Ordering::Relaxed) {
                return Err(GuestError::Disconnected);
            }

            let mut receiver = inner.inbound_rx.lock().await;
            tokio::select! {
                message = receiver.recv() => {
                    message.ok_or(GuestError::Disconnected)
                }
                _ = shutdown => Err(GuestError::Disconnected),
            }
        })
    }

    fn shutdown<'a>(&'a self) -> TransportFuture<'a, ()> {
        let inner = Arc::clone(&self.inner);
        Box::pin(async move { inner.shutdown_inner().await })
    }

    fn force_shutdown<'a>(&'a self) -> TransportFuture<'a, ()> {
        let inner = Arc::clone(&self.inner);
        Box::pin(async move { inner.force_shutdown_inner().await })
    }
}

/// A jittered backoff never undercuts the stream's `retry`, which the client
/// MUST wait (2025-11-25 transports).
fn at_least_retry(backoff: Duration, retry: Option<Duration>) -> Duration {
    retry.map_or(backoff, |retry| backoff.max(retry))
}

fn is_initialize_request(message: &JsonRpcMessage) -> bool {
    matches!(
        message,
        JsonRpcMessage::Request(request) if request.method == "initialize"
    )
}

fn is_initialized_notification(message: &JsonRpcMessage) -> bool {
    matches!(
        message,
        JsonRpcMessage::Notification(notification)
            if notification.method == "notifications/initialized"
    )
}

fn http_error(error: impl std::error::Error + 'static) -> GuestError {
    GuestError::Http(describe_error(&error))
}

/// A transport failure is reported by its root cause, not by every layer
/// that forwarded it: `connection refused`, not a connector's call stack.
pub(crate) fn describe_error(error: &(dyn std::error::Error + 'static)) -> String {
    let mut current = Some(error);
    while let Some(err) = current {
        if let Some(io) = err.downcast_ref::<std::io::Error>() {
            return describe_io_error(io);
        }
        current = err.source();
    }
    let text = error.to_string();
    text.split(" | ")
        .next()
        .unwrap_or(&text)
        .lines()
        .next()
        .unwrap_or_default()
        .trim()
        .to_string()
}

fn describe_io_error(error: &std::io::Error) -> String {
    use std::io::ErrorKind;
    match error.kind() {
        ErrorKind::ConnectionRefused => "connection refused".to_string(),
        ErrorKind::ConnectionReset => "connection reset by the server".to_string(),
        ErrorKind::ConnectionAborted => "connection aborted".to_string(),
        ErrorKind::TimedOut => "connection timed out".to_string(),
        ErrorKind::HostUnreachable | ErrorKind::NetworkUnreachable => {
            "host unreachable".to_string()
        }
        _ => error.to_string(),
    }
}

fn header_value(headers: &rama::http::HeaderMap, name: impl AsRef<str>) -> Option<&str> {
    headers
        .get(name.as_ref())
        .and_then(|value| value.to_str().ok())
}

async fn collect_body_bytes(response: Response) -> Result<Bytes, GuestError> {
    let collected = response.into_body().collect().await.map_err(http_error)?;
    Ok(collected.to_bytes())
}

async fn collect_body_string(response: Response) -> Option<String> {
    collect_body_bytes(response)
        .await
        .ok()
        .and_then(|bytes| std::str::from_utf8(&bytes).ok().map(str::to_owned))
        .filter(|body| !body.trim().is_empty())
}

fn format_body_suffix(body: Option<&str>) -> String {
    body.map(|body| format!(": {body}")).unwrap_or_default()
}

/// Returns true only for the protocol-level rejection emitted when a request
/// reaches a stateful MCP endpoint without a session header.
///
/// The server rejects this before dispatching the JSON-RPC message, so it is
/// safe for `send_message_locked` to establish a fresh session and retry once,
/// including for non-idempotent methods such as `tools/call`. Generic 400
/// responses remain ordinary errors and are never replayed.
fn is_stale_session_rejection(status: StatusCode, body: Option<&str>) -> bool {
    if status != StatusCode::BAD_REQUEST {
        return false;
    }

    let Some(body) = body.map(str::trim) else {
        return false;
    };
    if body.eq_ignore_ascii_case("Missing Mcp-Session-Id header") {
        return true;
    }

    serde_json::from_str::<serde_json::Value>(body)
        .ok()
        .is_some_and(|value| {
            value
                .get("error")
                .and_then(|error| error.as_str())
                .is_some_and(|error| error.eq_ignore_ascii_case("Missing Mcp-Session-Id header"))
        })
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod auth_tests;
