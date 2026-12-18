use rama::telemetry::tracing;
use rama::telemetry::tracing::Instrument;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use serde::Deserialize;
use serde_json::Value;
use tokio::sync::mpsc;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

use crate::error::GuestError;
use crate::handler::ClientHandler;
use crate::protocol::CancelledNotificationParams;
use crate::protocol::ClientCapabilities;
use crate::protocol::ContextInclusion;
use crate::protocol::CreateElicitationRequest;
use crate::protocol::CreateMessageRequest;
use crate::protocol::ElicitationCompleteNotificationParams;
use crate::protocol::ElicitationMode;
use crate::protocol::Implementation;
use crate::protocol::InitializeResult;
use crate::protocol::JsonRpcError;
use crate::protocol::JsonRpcMessage;
use crate::protocol::JsonRpcRequest;
use crate::protocol::JsonRpcResponse;
use crate::protocol::LogMessageNotificationParams;
use crate::protocol::McpMethod;
use crate::protocol::ProgressNotificationParams;
use crate::protocol::ProtocolVersion;
use crate::protocol::RequestId;
use crate::protocol::ResourceUpdatedNotificationParams;
use crate::protocol::ServerInfo;
use crate::protocol::Task;
use crate::protocol::latest_supported_protocol_version;
use crate::session::McpSession;
use crate::session::RuntimeCommand;
use crate::session::SharedState;
use crate::stateless::HttpLink;
use crate::stateless::RequestMetaHook;
use crate::stateless::Stateless;
use crate::stateless::listen;
use crate::stateless::stamp;
use crate::transport::MessageTransport;
use mcp_wire::protocol::capabilities::ClientCapabilities as Declared;
use mcp_wire::protocol::meta::SERVER_INFO_KEY;
use mcp_wire::protocol::meta::SUBSCRIPTION_ID_KEY;
use mcp_wire::protocol::types::DiscoverResult;

const DISCOVER_REQUEST_ID: i64 = 0;
const DISCOVER_RETRY_ID: i64 = -1;
const DISCOVER_TIMEOUT: Duration = Duration::from_secs(3);

fn discover_budget(connect_timeout: Duration) -> Duration {
    DISCOVER_TIMEOUT.min(connect_timeout / 4)
}

#[derive(Clone)]
pub(crate) struct ConnectionOptions {
    pub client_info: Implementation,
    pub capabilities: ClientCapabilities,
    pub handler: Arc<dyn ClientHandler>,
    pub default_timeout: Duration,
    pub protocol: ProtocolOptions,
}

#[derive(Clone)]
pub(crate) struct ProtocolOptions {
    pub sessions_only: bool,
    pub listen: bool,
    pub reconnect_delay: Duration,
    pub request_meta: Option<RequestMetaHook>,
    pub link: Option<Arc<HttpLink>>,
}

impl Default for ProtocolOptions {
    fn default() -> Self {
        Self {
            sessions_only: false,
            listen: true,
            reconnect_delay: Duration::from_millis(500),
            request_meta: None,
            link: None,
        }
    }
}

#[cfg(any(feature = "http", test))]
pub(crate) async fn connect_with_transport(
    transport: Arc<dyn MessageTransport>,
    options: ConnectionOptions,
) -> Result<McpSession, GuestError> {
    let deadline = tokio::time::Instant::now() + options.default_timeout;
    connect_within(transport, options, deadline)
        .await
        .map_err(|refused| refused.error)
}

pub(crate) struct Refused {
    pub error: GuestError,
    #[cfg_attr(not(feature = "stdio"), allow(dead_code))]
    pub probe_lost: bool,
}

pub(crate) async fn connect_within(
    transport: Arc<dyn MessageTransport>,
    options: ConnectionOptions,
    deadline: tokio::time::Instant,
) -> Result<McpSession, Refused> {
    if let (Some(link), Some(meta)) = (&options.protocol.link, &options.protocol.request_meta) {
        link.set_request_meta(Arc::clone(meta));
    }
    let mut probe_lost = false;
    let mut probe_refused = None;
    let handshake = tokio::time::timeout_at(deadline, async {
        let mut answering = Answering {
            transport: Arc::clone(&transport),
            handler: Arc::clone(&options.handler),
            declared: Arc::new(declared(&options.capabilities)?),
            inbound: HashMap::new(),
            probed: false,
            heard: false,
        };
        let negotiated = negotiate(&mut answering, &options, deadline, &mut probe_refused).await;
        probe_lost = answering.probed
            && !answering.heard
            && matches!(
                negotiated,
                Err(GuestError::Disconnected | GuestError::Transport(_))
            );
        let negotiated = negotiated?;
        let inbound = std::mem::take(&mut answering.inbound);
        Ok((negotiated, Arc::clone(&answering.declared), inbound))
    })
    .await;
    let handshake = handshake.unwrap_or_else(|_| {
        Err(probe_refused
            .take()
            .unwrap_or(GuestError::Timeout(options.default_timeout)))
    });
    let ((info, stateless), declared, inbound) = match handshake {
        Ok(negotiated) => negotiated,
        Err(error) => {
            let cleanup = tokio::spawn(async move {
                if let Err(shutdown_error) = transport.shutdown().await {
                    tracing::warn!(
                        error = %shutdown_error,
                        "failed to shut down MCP transport after handshake failure"
                    );
                }
            });
            if !probe_lost {
                let _ = tokio::time::timeout_at(deadline, cleanup).await;
            }
            return Err(Refused { error, probe_lost });
        }
    };
    if let Some(link) = &options.protocol.link {
        link.decide(stateless.is_some());
    }
    let listening = stateless.is_some() && options.protocol.listen;
    let mut shared = SharedState::new(info, options.default_timeout);
    if let Some(stateless) = &stateless
        && !listening
    {
        stateless.listening.send_modify(|state| state.closed = true);
    }
    shared.stateless = stateless;
    shared.declared = declared;
    shared.request_meta = options.protocol.request_meta;
    shared.link = options.protocol.link;
    let shared = Arc::new(shared);
    let (command_tx, command_rx) = mpsc::channel(64);
    if listening {
        listen::spawn(
            Arc::downgrade(&shared),
            command_tx.downgrade(),
            options.protocol.reconnect_delay,
        );
    }

    let runtime_task = tokio::spawn(run_runtime(
        Arc::clone(&transport),
        Arc::clone(&shared),
        Arc::clone(&options.handler),
        command_rx,
        inbound,
    ));

    Ok(McpSession::new(command_tx, shared, transport, runtime_task))
}

type Negotiated = (ServerInfo, Option<Stateless>);

type Inbound = HashMap<RequestId, JoinHandle<()>>;

struct Answering {
    transport: Arc<dyn MessageTransport>,
    handler: Arc<dyn ClientHandler>,
    declared: Arc<Declared>,
    inbound: Inbound,
    probed: bool,
    heard: bool,
}

impl Answering {
    fn answer(&mut self, request: JsonRpcRequest) {
        let key = request.id.as_ref().and_then(RequestId::from_value);
        let transport = Arc::clone(&self.transport);
        let handler = Arc::clone(&self.handler);
        let declared = Arc::clone(&self.declared);
        let task = tokio::spawn(async move {
            let response = handle_server_request_message(request, handler, &declared).await;
            if let Err(error) = transport.send(JsonRpcMessage::Response(response)).await {
                tracing::warn!(%error, "failed to answer a server request");
            }
        });
        if let Some(key) = key {
            self.inbound.insert(key, task);
        }
    }
}

impl Drop for Answering {
    fn drop(&mut self) {
        abort_inbound(&mut self.inbound);
    }
}

fn declared(capabilities: &ClientCapabilities) -> Result<Declared, GuestError> {
    Ok(serde_json::from_value(serde_json::to_value(capabilities)?)?)
}

async fn negotiate(
    answering: &mut Answering,
    options: &ConnectionOptions,
    deadline: tokio::time::Instant,
    refused: &mut Option<GuestError>,
) -> Result<Negotiated, GuestError> {
    let mut held = Vec::new();
    let mut unanswered = false;
    if !options.protocol.sessions_only {
        let probe = discover(answering, options, DISCOVER_REQUEST_ID, &mut held, None);
        match tokio::time::timeout(discover_budget(options.default_timeout), probe).await {
            Ok(Ok(Some((info, stateless)))) => {
                refuse(&answering.transport, held).await;
                return Ok((info, Some(stateless)));
            }
            Ok(Err(GuestError::Disconnected)) => return Err(GuestError::Disconnected),
            Ok(Ok(None)) => {}
            Ok(Err(error @ GuestError::Unauthorized(_))) => *refused = Some(error),
            Ok(Err(error)) => tracing::debug!(%error, "server/discover refused; initializing"),
            Err(_) => unanswered = true,
        }
    }
    let failed = match handshake(answering, options, &mut held, unanswered).await {
        Ok((info, None)) => {
            for request in held {
                answering.answer(request);
            }
            return Ok((info, None));
        }
        Ok(negotiated) => {
            refuse(&answering.transport, held).await;
            return Ok(negotiated);
        }
        Err(GuestError::Unauthorized(challenge)) => GuestError::Unauthorized(challenge),
        Err(error) => match refused.take() {
            Some(refused) => return Err(refused),
            None => error,
        },
    };
    if !unanswered
        || matches!(
            failed,
            GuestError::Disconnected | GuestError::Unauthorized(_)
        )
    {
        return Err(failed);
    }
    let probe = serde_json::json!(DISCOVER_REQUEST_ID);
    let retry = discover(
        answering,
        options,
        DISCOVER_RETRY_ID,
        &mut held,
        Some(&probe),
    );
    let retried = tokio::time::timeout_at(deadline, retry).await;
    match retried {
        Ok(Ok(Some((info, stateless)))) => {
            refuse(&answering.transport, held).await;
            Ok((info, Some(stateless)))
        }
        Ok(Err(error @ GuestError::Unauthorized(_))) => Err(error),
        _ => Err(failed),
    }
}

type Hold<'h> = Option<(&'h mut Vec<JsonRpcRequest>, fn(&JsonRpcRequest) -> bool)>;

fn awaits_discovery(request: &JsonRpcRequest) -> bool {
    request.method != "ping"
}

fn awaits_decision(request: &JsonRpcRequest) -> bool {
    matches!(
        McpMethod::from(request.method.as_str()),
        McpMethod::Custom(_)
    )
}

async fn await_response(
    answering: &mut Answering,
    id: &Value,
    mut hold: Hold<'_>,
    late_probe: Option<&Value>,
) -> Result<JsonRpcResponse, GuestError> {
    loop {
        let message = answering.transport.recv().await?;
        match message {
            JsonRpcMessage::Response(response) => {
                answering.heard = true;
                let late = late_probe.is_some_and(|probe| response.id.as_ref() == Some(probe));
                if late || response.id.as_ref() == Some(id) {
                    return Ok(response);
                }
            }
            JsonRpcMessage::Notification(notification) => {
                if notification.method == "notifications/cancelled" {
                    let cancelled = notification
                        .params
                        .as_ref()
                        .map(|params| &params["requestId"]);
                    if let Some((held, _)) = hold.as_mut() {
                        held.retain(|request| request.id.as_ref() != cancelled);
                    }
                    if let Some(task) = cancelled
                        .and_then(RequestId::from_value)
                        .and_then(|cancelled| answering.inbound.remove(&cancelled))
                    {
                        task.abort();
                    }
                }
                dispatch_preinit_notification(notification, Arc::clone(&answering.handler)).await;
            }
            JsonRpcMessage::Request(request) => {
                answering.heard = true;
                match hold.as_mut() {
                    Some((held, holds)) if holds(&request) => held.push(request),
                    _ => answering.answer(request),
                }
            }
        }
    }
}

fn stateless_discovery(response: &JsonRpcResponse) -> Option<(DiscoverResult, ProtocolVersion)> {
    let discovered = DiscoverResult::deserialize(response.result.as_ref()?).ok()?;
    let version = ProtocolVersion::ALL.into_iter().find(|version| {
        version.is_stateless()
            && discovered
                .supported_versions
                .iter()
                .any(|supported| supported == version.as_str())
    })?;
    Some((discovered, version))
}

async fn refuse(transport: &Arc<dyn MessageTransport>, requests: Vec<JsonRpcRequest>) {
    for request in requests {
        let _ = transport
            .send(JsonRpcMessage::Response(no_such_method(request)))
            .await;
    }
}

fn no_such_method(request: JsonRpcRequest) -> JsonRpcResponse {
    JsonRpcResponse::error(
        request.id,
        JsonRpcError::method_not_found(format!("method not supported: {}", request.method)),
    )
}

fn extra_meta(options: &ConnectionOptions, method: &str) -> Option<serde_json::Map<String, Value>> {
    options.protocol.request_meta.as_ref()?(method)
}

fn stateless_for(
    version: ProtocolVersion,
    options: &ConnectionOptions,
) -> Result<Stateless, GuestError> {
    Stateless::new(
        version,
        &options.capabilities,
        &options.client_info,
        Arc::clone(&options.handler),
    )
}

async fn discover(
    answering: &mut Answering,
    options: &ConnectionOptions,
    id: i64,
    deferred: &mut Vec<JsonRpcRequest>,
    late_probe: Option<&Value>,
) -> Result<Option<(ServerInfo, Stateless)>, GuestError> {
    let id = serde_json::json!(id);
    let probe = stateless_for(ProtocolVersion::LATEST, options)?;
    answering.probed = true;
    answering
        .transport
        .send(JsonRpcMessage::Request(JsonRpcRequest::new(
            id.clone(),
            "server/discover",
            stamp(None, extra_meta(options, "server/discover"), probe.meta()),
        )))
        .await?;
    loop {
        let hold = Some((
            &mut *deferred,
            awaits_discovery as fn(&JsonRpcRequest) -> bool,
        ));
        let response = await_response(answering, &id, hold, late_probe).await?;
        if response.id.as_ref() == Some(&id) {
            return discovered(response, options);
        }
        if let Some(found) = discovered(response, options)? {
            return Ok(Some(found));
        }
    }
}

fn discovered(
    response: JsonRpcResponse,
    options: &ConnectionOptions,
) -> Result<Option<(ServerInfo, Stateless)>, GuestError> {
    let Some((discovered, version)) = stateless_discovery(&response) else {
        return Ok(None);
    };
    let Some(mut result) = response.result else {
        return Ok(None);
    };
    let server_info = result
        .get("_meta")
        .and_then(|meta| meta.get(SERVER_INFO_KEY))
        .and_then(|info| serde_json::from_value(info.clone()).ok())
        .unwrap_or_else(|| Implementation::new("", ""));
    let capabilities = result
        .get_mut("capabilities")
        .map(Value::take)
        .unwrap_or_default();
    let info = ServerInfo {
        server_info,
        protocol_version: version.as_str().to_owned(),
        capabilities: serde_json::from_value(capabilities)?,
        instructions: discovered.instructions,
    };
    Ok(Some((info, stateless_for(version, options)?)))
}

#[cfg(test)]
async fn perform_handshake(
    transport: Arc<dyn MessageTransport>,
    options: &ConnectionOptions,
) -> Result<ServerInfo, GuestError> {
    let mut answering = Answering {
        transport,
        handler: Arc::clone(&options.handler),
        declared: Arc::new(declared(&options.capabilities)?),
        inbound: HashMap::new(),
        probed: false,
        heard: false,
    };
    let info = handshake(&mut answering, options, &mut Vec::new(), false)
        .await
        .map(|(info, _)| info);
    for (_, task) in std::mem::take(&mut answering.inbound) {
        let _ = task.await;
    }
    info
}

async fn handshake(
    answering: &mut Answering,
    options: &ConnectionOptions,
    held: &mut Vec<JsonRpcRequest>,
    undecided: bool,
) -> Result<Negotiated, GuestError> {
    let requested_version = latest_supported_protocol_version();
    let initialize = serde_json::json!({
        "protocolVersion": requested_version,
        "capabilities": options.capabilities,
        "clientInfo": options.client_info,
    });

    answering
        .transport
        .send(JsonRpcMessage::Request(JsonRpcRequest::new(
            serde_json::json!(crate::protocol::INITIALIZE_REQUEST_ID),
            "initialize",
            stamp(
                Some(initialize),
                extra_meta(options, "initialize"),
                serde_json::Map::new(),
            ),
        )))
        .await?;
    let (waiting, released): (Vec<_>, Vec<_>) = held
        .drain(..)
        .partition(|request| undecided && awaits_decision(request));
    for request in released {
        answering.answer(request);
    }
    *held = waiting;

    let id = serde_json::json!(crate::protocol::INITIALIZE_REQUEST_ID);
    let probe = serde_json::json!(DISCOVER_REQUEST_ID);
    let mut late_probe = undecided.then_some(&probe);
    let mut hold = undecided.then_some((held, awaits_decision as fn(&JsonRpcRequest) -> bool));
    let response = loop {
        let holding = hold.as_mut().map(|(held, rule)| (&mut **held, *rule));
        let response = await_response(answering, &id, holding, late_probe).await?;
        if response.id.as_ref() == Some(&id) {
            break response;
        }
        if let Some((info, stateless)) = discovered(response, options)? {
            return Ok((info, Some(stateless)));
        }
        if let Some((held, _)) = hold.take() {
            for request in held.drain(..) {
                answering.answer(request);
            }
        }
        late_probe = None;
    };
    if let Some(error) = response.error {
        return Err(GuestError::server_from_error(error));
    }
    let result = response
        .result
        .ok_or_else(|| GuestError::Protocol("initialize returned no result".to_string()))?;
    let init_result: InitializeResult = serde_json::from_value(result)?;

    if ProtocolVersion::parse(&init_result.protocol_version)
        .is_none_or(ProtocolVersion::is_stateless)
    {
        return Err(GuestError::VersionMismatch {
            sent: requested_version.to_owned(),
            server: init_result.protocol_version,
        });
    }

    answering
        .transport
        .send(JsonRpcMessage::Notification(JsonRpcRequest::notification(
            "notifications/initialized",
            None,
        )))
        .await?;

    let info = ServerInfo {
        server_info: init_result.server_info,
        protocol_version: init_result.protocol_version,
        capabilities: init_result.capabilities,
        instructions: init_result.instructions,
    };
    Ok((info, None))
}

pub(crate) async fn run_runtime(
    transport: Arc<dyn MessageTransport>,
    shared: Arc<SharedState>,
    handler: Arc<dyn ClientHandler>,
    mut command_rx: mpsc::Receiver<RuntimeCommand>,
    mut inbound_requests: Inbound,
) {
    let (server_response_tx, mut server_response_rx) =
        mpsc::unbounded_channel::<(RequestId, JsonRpcResponse)>();
    let (send_failure_tx, mut send_failure_rx) =
        mpsc::unbounded_channel::<(RequestId, GuestError)>();
    let mut pending_outgoing: HashMap<RequestId, oneshot::Sender<Result<Value, GuestError>>> =
        HashMap::new();
    let mut cancellations = shared.take_cancellations();

    loop {
        tokio::select! {
            Some((request_id, reason)) = async {
                match cancellations.as_mut() {
                    Some(cancellations) => cancellations.recv().await,
                    None => std::future::pending().await,
                }
            } => {
                if pending_outgoing.remove(&request_id).is_some() {
                    cancel_request(&transport, &shared, request_id, reason).await;
                }
            }
            command = command_rx.recv() => {
                match command {
                    Some(command) => {
                        if handle_runtime_command(
                            Arc::clone(&transport),
                            &shared,
                            command,
                            &mut pending_outgoing,
                            &mut inbound_requests,
                            &send_failure_tx,
                        ).await {
                            break;
                        }
                    }
                    None => {
                        fail_pending(&mut pending_outgoing, GuestError::Disconnected);
                        abort_inbound(&mut inbound_requests);
                        if let Err(error) = transport.force_shutdown().await {
                            tracing::error!(
                                %error,
                                "failed to force MCP transport shutdown \
                                 after session handles were dropped"
                            );
                        }
                        break;
                    }
                }
            }
            Some((request_id, response)) = server_response_rx.recv() => {
                inbound_requests.remove(&request_id);
                if let Err(error) = transport.send(JsonRpcMessage::Response(response)).await {
                    tracing::warn!(error = %error, "failed to send response to server");
                }
            }
            Some((request_id, error)) = send_failure_rx.recv() => {
                if let Some(response_tx) = pending_outgoing.remove(&request_id) {
                    let _ = response_tx.send(Err(error));
                }
            }
            message = transport.recv() => {
                match message {
                    Ok(JsonRpcMessage::Response(response)) => {
                        route_response(response, &mut pending_outgoing);
                    }
                    Ok(JsonRpcMessage::Notification(notification)) => {
                        dispatch_notification(
                            notification,
                            Arc::clone(&shared),
                            Arc::clone(&handler),
                            &mut pending_outgoing,
                            &mut inbound_requests,
                        ).await;
                    }
                    Ok(JsonRpcMessage::Request(request)) if shared.stateless.is_some() => {
                        let response = no_such_method(request);
                        if let Err(error) =
                            transport.send(JsonRpcMessage::Response(response)).await
                        {
                            tracing::warn!(error = %error, "failed to refuse a server request");
                        }
                    }
                    Ok(JsonRpcMessage::Request(request)) => {
                        let Some(id_value) = request.id.clone() else {
                            continue;
                        };
                        let Some(request_id) = RequestId::from_value(&id_value) else {
                            let response = JsonRpcResponse::error(
                                Some(id_value),
                                JsonRpcError::invalid_request(
                                    "request id must be string or number",
                                ),
                            );
                            if let Err(error) =
                                transport.send(JsonRpcMessage::Response(response)).await
                            {
                                tracing::warn!(
                                    error = %error,
                                    "failed to send invalid-request response"
                                );
                            }
                            continue;
                        };

                        let request_id_for_task = request_id.clone();
                        let handler = Arc::clone(&handler);
                        let shared = Arc::clone(&shared);
                        let server_response_tx = server_response_tx.clone();
                        let handle = tokio::spawn(async move {
                            let response =
                                handle_server_request_message(request, handler, &shared.declared)
                                    .await;
                            let _ = server_response_tx.send((request_id_for_task, response));
                        });
                        inbound_requests.insert(request_id, handle);
                    }
                    Err(error) => {
                        tracing::debug!(error = %error, "transport closed");
                        fail_pending(&mut pending_outgoing, GuestError::Disconnected);
                        abort_inbound(&mut inbound_requests);
                        if let Err(shutdown_error) = transport.shutdown().await {
                            tracing::warn!(
                                error = %shutdown_error,
                                "failed to finish MCP transport shutdown after receive failure"
                            );
                        }
                        break;
                    }
                }
            }
        }
    }
}

async fn handle_runtime_command(
    transport: Arc<dyn MessageTransport>,
    shared: &SharedState,
    command: RuntimeCommand,
    pending_outgoing: &mut HashMap<RequestId, oneshot::Sender<Result<Value, GuestError>>>,
    inbound_requests: &mut HashMap<RequestId, JoinHandle<()>>,
    send_failure_tx: &mpsc::UnboundedSender<(RequestId, GuestError)>,
) -> bool {
    match command {
        RuntimeCommand::Request {
            request_id,
            method,
            params,
            response_tx,
            span,
            lifetime,
        } => {
            if let Err(error) = lifetime.check() {
                let _ = response_tx.send(Err(error));
                return false;
            }
            pending_outgoing.insert(request_id.clone(), response_tx);
            let request = JsonRpcRequest::new(request_id.to_value(), method, params);
            let send_failure_tx = send_failure_tx.clone();
            let (entered_tx, entered_rx) = oneshot::channel();
            tokio::spawn(
                async move {
                    let sending = transport.send_request(request, &lifetime);
                    let _ = entered_tx.send(());
                    if let Err(error) = sending.await {
                        let _ = send_failure_tx.send((request_id, error));
                    }
                }
                .instrument(span),
            );
            let _ = entered_rx.await;
            false
        }
        RuntimeCommand::Notification {
            method,
            params,
            response_tx,
        } => {
            let notification = JsonRpcRequest::notification(method, params);
            let result = transport
                .send(JsonRpcMessage::Notification(notification))
                .await;
            let _ = response_tx.send(result);
            false
        }
        RuntimeCommand::Shutdown { response_tx } => {
            let listen = shared.stateless.as_ref().and_then(|stateless| {
                let listening = stateless.listening.borrow();
                pending_outgoing.remove_entry(listening.request.as_ref()?)
            });
            if let Some((request_id, _)) = listen {
                cancel_request(&transport, shared, request_id, None).await;
            }
            fail_pending(pending_outgoing, GuestError::Disconnected);
            abort_inbound(inbound_requests);
            let result = transport.shutdown().await;
            let _ = response_tx.send(result);
            true
        }
    }
}

async fn cancel_request(
    transport: &Arc<dyn MessageTransport>,
    shared: &SharedState,
    request_id: RequestId,
    reason: Option<String>,
) {
    let params = serde_json::to_value(CancelledNotificationParams {
        request_id: Some(request_id),
        reason,
    })
    .ok();
    let params = shared.stamp_notification(params);
    let notification = JsonRpcRequest::notification("notifications/cancelled", params);
    let _ = transport
        .send(JsonRpcMessage::Notification(notification))
        .await;
}

fn route_response(
    response: JsonRpcResponse,
    pending_outgoing: &mut HashMap<RequestId, oneshot::Sender<Result<Value, GuestError>>>,
) {
    let Some(request_id) = response.id.as_ref().and_then(RequestId::from_value) else {
        return;
    };

    let Some(response_tx) = pending_outgoing.remove(&request_id) else {
        return;
    };

    let result = if let Some(error) = response.error {
        Err(GuestError::server_from_error(error))
    } else {
        Ok(response.result.unwrap_or_else(|| serde_json::json!({})))
    };

    let _ = response_tx.send(result);
}

async fn dispatch_preinit_notification(
    notification: JsonRpcRequest,
    handler: Arc<dyn ClientHandler>,
) {
    match McpMethod::from(notification.method.as_str()) {
        McpMethod::NotificationsMessage => {
            if let Some(params) = notification.params
                && let Ok(params) = serde_json::from_value::<LogMessageNotificationParams>(params)
            {
                handler.on_log_message(params).await;
            }
        }
        _ => {
            handler
                .on_custom_notification(notification.method, notification.params)
                .await;
        }
    }
}

async fn dispatch_notification(
    notification: JsonRpcRequest,
    shared: Arc<SharedState>,
    handler: Arc<dyn ClientHandler>,
    pending_outgoing: &mut HashMap<RequestId, oneshot::Sender<Result<Value, GuestError>>>,
    inbound_requests: &mut HashMap<RequestId, JoinHandle<()>>,
) {
    if let Some(stateless) = &shared.stateless
        && let Some(stream) = notification
            .params
            .as_ref()
            .and_then(|params| params.get("_meta")?.get(SUBSCRIPTION_ID_KEY))
        && RequestId::from_value(stream) != stateless.listening.borrow().request
    {
        return;
    }
    match McpMethod::from(notification.method.as_str()) {
        McpMethod::NotificationsCancelled => {
            if let Some(params) = notification.params
                && let Ok(params) = serde_json::from_value::<CancelledNotificationParams>(params)
                && let Some(request_id) = params.request_id
            {
                if let Some(handle) = inbound_requests.remove(&request_id) {
                    handle.abort();
                }
                let listening = shared.stateless.as_ref().is_some_and(|stateless| {
                    stateless.listening.borrow().request.as_ref() == Some(&request_id)
                });
                if listening && let Some(response_tx) = pending_outgoing.remove(&request_id) {
                    let _ = response_tx.send(Err(GuestError::Cancelled));
                }
            }
        }
        McpMethod::NotificationsMessage => {
            if let Some(params) = notification.params
                && let Ok(params) = serde_json::from_value::<LogMessageNotificationParams>(params)
            {
                tokio::spawn(async move {
                    handler.on_log_message(params).await;
                });
            }
        }
        McpMethod::NotificationsProgress => {
            if let Some(params) = notification.params
                && let Ok(params) = serde_json::from_value::<ProgressNotificationParams>(params)
            {
                tokio::spawn(async move {
                    handler.on_progress(params).await;
                });
            }
        }
        McpMethod::NotificationsToolsListChanged => {
            shared.tools.invalidate().await;
            tokio::spawn(async move {
                handler.on_tools_list_changed().await;
            });
        }
        McpMethod::NotificationsResourcesListChanged => {
            shared.resources.invalidate().await;
            shared.resource_templates.invalidate().await;
            tokio::spawn(async move {
                handler.on_resources_list_changed().await;
            });
        }
        McpMethod::NotificationsPromptsListChanged => {
            shared.prompts.invalidate().await;
            tokio::spawn(async move {
                handler.on_prompts_list_changed().await;
            });
        }
        McpMethod::NotificationsRootsListChanged => {
            tokio::spawn(async move {
                handler.on_roots_list_changed().await;
            });
        }
        McpMethod::NotificationsResourcesUpdated => {
            if let Some(params) = notification.params
                && let Ok(params) =
                    serde_json::from_value::<ResourceUpdatedNotificationParams>(params)
            {
                tokio::spawn(async move {
                    handler.on_resource_updated(params).await;
                });
            }
        }
        McpMethod::NotificationsTasksStatus => {
            if let Some(params) = notification.params
                && let Ok(task) = serde_json::from_value::<Task>(params)
            {
                tokio::spawn(async move {
                    handler.on_task_status(task).await;
                });
            }
        }
        McpMethod::NotificationsElicitationComplete => {
            if let Some(params) = notification.params
                && let Ok(params) =
                    serde_json::from_value::<ElicitationCompleteNotificationParams>(params)
            {
                tokio::spawn(async move {
                    handler.on_elicitation_complete(params).await;
                });
            }
        }
        McpMethod::NotificationsSubscriptionsAcknowledged
            if let Some(stateless) = &shared.stateless =>
        {
            let params = notification.params.unwrap_or_default();
            let subscription = RequestId::from_value(&params["_meta"][SUBSCRIPTION_ID_KEY]);
            let granted = serde_json::from_value(params["notifications"].clone());
            if subscription.is_some() && stateless.listening.borrow().request == subscription {
                shared.invalidate_lists().await;
                stateless.listening.send_if_modified(|state| {
                    let current = state.request == subscription;
                    if current {
                        state.epoch += 1;
                        state.granted = Some(granted.unwrap_or_default());
                    }
                    current
                });
            }
        }
        _ => {
            let method = notification.method;
            let params = notification.params;
            tokio::spawn(async move {
                handler.on_custom_notification(method, params).await;
            });
        }
    }
}

async fn handle_server_request_message(
    request: JsonRpcRequest,
    handler: Arc<dyn ClientHandler>,
    declared: &Declared,
) -> JsonRpcResponse {
    let id = request
        .id
        .unwrap_or_else(|| serde_json::json!("missing-id"));

    let result = match admitted(declared, &request.method, request.params, false) {
        Ok(request) => request.answer(&handler).await,
        Err(error) => Err(error),
    };

    match result {
        Ok(value) => JsonRpcResponse::success(id, value),
        Err(error) => JsonRpcResponse::error(Some(id), guest_error_to_jsonrpc(error)),
    }
}

#[derive(Debug)]
pub(crate) enum ClientRequest {
    Ping,
    Roots,
    Sampling(Box<CreateMessageRequest>),
    Elicitation(CreateElicitationRequest),
    Tasks(McpMethod, String, Option<Value>),
    Custom(String, Option<Value>),
}

impl ClientRequest {
    pub fn parse(method: &str, params: Option<Value>) -> Result<Self, GuestError> {
        Ok(match McpMethod::from(method) {
            McpMethod::Ping => Self::Ping,
            McpMethod::RootsList => Self::Roots,
            McpMethod::SamplingCreateMessage => Self::Sampling(parse_params(params)?),
            McpMethod::ElicitationCreate => Self::Elicitation(parse_params(params)?),
            tasks @ (McpMethod::TasksGet
            | McpMethod::TasksResult
            | McpMethod::TasksList
            | McpMethod::TasksCancel) => Self::Tasks(tasks, method.to_owned(), params),
            McpMethod::Custom(method) => Self::Custom(method, params),
            _ => return Err(GuestError::MethodNotSupported(method.to_owned())),
        })
    }

    pub async fn answer(self, handler: &Arc<dyn ClientHandler>) -> Result<Value, GuestError> {
        match self {
            Self::Ping => handler.handle_ping().await,
            Self::Roots => Ok(handler.list_roots().await?.into_value()),
            Self::Sampling(params) => Ok(handler
                .create_message(*params)
                .await?
                .into_value(crate::protocol::CreateMessageResult::into_value)?),
            Self::Elicitation(params) => Ok(handler
                .create_elicitation(params)
                .await?
                .into_value(crate::protocol::CreateElicitationResult::into_value)?),
            Self::Tasks(_, method, params) | Self::Custom(method, params) => {
                handler.on_custom_request(method, params).await
            }
        }
    }
}

pub(crate) fn admitted(
    declared: &Declared,
    method: &str,
    params: Option<Value>,
    stateless: bool,
) -> Result<ClientRequest, GuestError> {
    let mode = match params.as_ref().map(|params| &params["mode"]) {
        None | Some(Value::Null) => Named::Absent,
        Some(mode) if mode == "url" => Named::Url,
        Some(mode) if mode == "form" => Named::Form,
        Some(_) => Named::Other,
    };
    let mut request = ClientRequest::parse(method, params)?;
    if !stateless
        && let ClientRequest::Elicitation(CreateElicitationRequest::Url(url)) = &request
        && url.elicitation_id.is_none()
    {
        return Err(GuestError::InvalidParams(
            "a URL elicitation needs an elicitationId".into(),
        ));
    }
    admits(declared, &request, mode)?;
    let elicits_tasks = declared
        .tasks
        .as_ref()
        .and_then(|tasks| tasks.requests.as_ref())
        .and_then(|requests| requests.elicitation.as_ref())
        .is_some_and(|elicitation| elicitation.create.is_some());
    let (task, augmentable) = match &mut request {
        ClientRequest::Elicitation(
            CreateElicitationRequest::Url(crate::protocol::UrlElicitationRequest { task, .. })
            | CreateElicitationRequest::Form(crate::protocol::FormElicitationRequest {
                task, ..
            }),
        ) => (task, elicits_tasks),
        ClientRequest::Sampling(sampling) => {
            (&mut sampling.task, declared.supports_task_sampling())
        }
        _ => return Ok(request),
    };
    if !augmentable {
        *task = None;
    }
    Ok(request)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Named {
    Absent,
    Url,
    Form,
    Other,
}

fn admits(declared: &Declared, request: &ClientRequest, mode: Named) -> Result<(), GuestError> {
    let undeclared = || {
        Err(GuestError::MethodNotSupported(
            "capability not declared".into(),
        ))
    };
    let mismatched = || {
        Err(GuestError::InvalidParams(
            "its mode does not match its fields".into(),
        ))
    };
    match request {
        ClientRequest::Ping | ClientRequest::Custom(..) => Ok(()),
        ClientRequest::Tasks(method, ..) => {
            let tasks = declared.tasks.as_ref();
            let served = match method {
                McpMethod::TasksList => tasks.is_some_and(|tasks| tasks.list.is_some()),
                McpMethod::TasksCancel => tasks.is_some_and(|tasks| tasks.cancel.is_some()),
                _ => tasks.is_some(),
            };
            if served { Ok(()) } else { undeclared() }
        }
        ClientRequest::Roots if declared.roots.is_some() => Ok(()),
        ClientRequest::Elicitation(elicitation) => {
            let (mismatch, supported) = match elicitation {
                CreateElicitationRequest::Url(url) => (
                    url.mode != ElicitationMode::Url || mode != Named::Url,
                    declared.supports_url_elicitation(),
                ),
                CreateElicitationRequest::Form(form) => (
                    form.mode == Some(ElicitationMode::Url)
                        || matches!(mode, Named::Url | Named::Other),
                    declared.supports_form_elicitation(),
                ),
            };
            if mismatch {
                return mismatched();
            }
            if supported { Ok(()) } else { undeclared() }
        }
        ClientRequest::Sampling(sampling) => {
            let context = matches!(
                sampling.include_context,
                Some(ContextInclusion::ThisServer | ContextInclusion::AllServers)
            );
            let tools = sampling.tools.is_some() || sampling.tool_choice.is_some();
            if declared.supports_sampling()
                && (!tools || declared.supports_sampling_tools())
                && (!context || declared.supports_sampling_context())
            {
                Ok(())
            } else {
                undeclared()
            }
        }
        ClientRequest::Roots => undeclared(),
    }
}

fn parse_params<T: serde::de::DeserializeOwned>(params: Option<Value>) -> Result<T, GuestError> {
    let params = params.ok_or_else(|| GuestError::InvalidParams("missing params".to_string()))?;
    serde_json::from_value(params).map_err(|error| GuestError::InvalidParams(error.to_string()))
}

fn guest_error_to_jsonrpc(error: GuestError) -> JsonRpcError {
    match error {
        GuestError::Json(error) => JsonRpcError::parse_error(error.to_string()),
        GuestError::Server {
            code,
            message,
            data,
        } => JsonRpcError {
            code,
            message,
            data,
        },
        GuestError::InvalidParams(message) => JsonRpcError::invalid_params(message),
        GuestError::MethodNotSupported(method) => {
            JsonRpcError::method_not_found(format!("method not supported: {method}"))
        }
        GuestError::Cancelled => JsonRpcError::new(-32000, "request cancelled"),
        GuestError::Timeout(duration) => {
            JsonRpcError::new(-32000, format!("request timed out after {duration:?}"))
        }
        GuestError::VersionMismatch { sent, server } => JsonRpcError::new(
            -32000,
            format!("protocol version mismatch: sent {sent}, server {server}"),
        ),
        GuestError::UnsupportedProtocolVersion(version) => {
            JsonRpcError::new(-32000, format!("unsupported protocol version: {version}"))
        }
        GuestError::SessionExpired => JsonRpcError::new(-32000, "session expired"),
        other => JsonRpcError::internal_error(other.to_string()),
    }
}

fn fail_pending(
    pending_outgoing: &mut HashMap<RequestId, oneshot::Sender<Result<Value, GuestError>>>,
    error: GuestError,
) {
    for (_, response_tx) in pending_outgoing.drain() {
        let _ = response_tx.send(Err(error.clone_for_fanout()));
    }
}

fn abort_inbound(inbound_requests: &mut HashMap<RequestId, JoinHandle<()>>) {
    for (_, handle) in inbound_requests.drain() {
        handle.abort();
    }
}

#[cfg(test)]
mod tests;
