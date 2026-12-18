//! A real mcp-host server and a recording client handler, shared by the
//! in-process and HTTP tests.

use std::future::Future;
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Duration;

use mcp_host::prelude::ExecutionContext;
use mcp_host::prelude::Server;
use mcp_host::prelude::ToolError;
use mcp_host::prelude::ToolOutput;
use mcp_host::protocol::elicitation::ElicitationSchema;
use mcp_host::protocol::types::CachePolicy;
use mcp_host::protocol::types::CacheScope;
use mcp_host::registry::resources::Resource;
use mcp_host::registry::resources::ResourceReadFuture;
use mcp_host::registry::steps::Answers;
use mcp_host::registry::steps::Asks;
use mcp_host::registry::steps::Step;
use mcp_host::registry::steps::asking;
use mcp_host::registry::steps::drive;
use mcp_host::registry::steps::extension;
use mcp_host::registry::steps::form;
use mcp_host::registry::tools::Tool;
use mcp_host::registry::tools::ToolFuture;
use mcp_host::server::multiplexer::JsonRpcClientRequest;
use mcp_host::transport::InProcessTransport;
use mcp_host::transport::IncomingMessage;
use mcp_host::transport::JsonRpcNotification;
use mcp_host::transport::Transport;
use mcp_wire::protocol::meta::SUBSCRIPTION_ID_KEY;
use mcp_wire::protocol::types::InputRequest;
use serde::Deserialize;
use serde::Serialize;
use serde_json::Value;
use serde_json::json;
use tokio::sync::Mutex;
use tokio::sync::Notify;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::error::GuestError;
use crate::handler::ClientHandler;
use crate::handler::ClientHandlerFuture;
use crate::handler::ClientHandlerResultFuture;
use crate::protocol::ClientCapabilities;
use crate::protocol::CreateElicitationRequest;
use crate::protocol::CreateElicitationResponse;
use crate::protocol::CreateElicitationResult;
use crate::protocol::CreateMessageRequest;
use crate::protocol::CreateMessageResponse;
use crate::protocol::ElicitationAction;
use crate::protocol::ElicitationCapability;
use crate::protocol::FormElicitationCapability;
use crate::protocol::Implementation;
use crate::protocol::JsonRpcError;
use crate::protocol::JsonRpcMessage;
use crate::protocol::JsonRpcRequest;
use crate::protocol::JsonRpcResponse;
use crate::protocol::ListRootsResult;
use crate::protocol::LogMessageNotificationParams;
use crate::protocol::ProgressNotificationParams;
use crate::protocol::ResourceUpdatedNotificationParams;
use crate::protocol::Root;
use crate::protocol::RootsCapability;
use crate::runtime::ConnectionOptions;
use crate::runtime::ProtocolOptions;
use crate::transport::MessageTransport;
use crate::transport::TransportFuture;
use crate::transport::test_support::Inbox;
use crate::transport::test_support::closed;
use crate::transport::test_support::reencode;
use crate::transport::test_support::responses;

pub(crate) fn text(response: crate::protocol::CallToolResponse) -> String {
    serde_json::to_value(response).unwrap()["content"][0]["text"]
        .as_str()
        .unwrap_or_default()
        .to_owned()
}

pub(crate) async fn next(events: &mut mpsc::UnboundedReceiver<Seen>) -> Seen {
    tokio::time::timeout(Duration::from_secs(5), events.recv())
        .await
        .expect("the handler was told nothing")
        .expect("the handler is gone")
}

pub(crate) async fn until(what: &str, mut done: impl FnMut() -> bool) {
    until_async(what, || std::future::ready(done())).await;
}

pub(crate) async fn until_async<F: Future<Output = bool>>(what: &str, mut done: impl FnMut() -> F) {
    for _ in 0..500 {
        if done().await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("timed out waiting for {what}");
}

pub(crate) const TRACE_KEY: &str = "com.example/trace";

struct Notes;

impl Resource for Notes {
    fn uri(&self) -> &str {
        "file:///notes"
    }
    fn name(&self) -> &str {
        "notes"
    }
    fn is_subscribable(&self) -> bool {
        true
    }
    fn read<'a>(&'a self, _ctx: ExecutionContext<'a>) -> ResourceReadFuture<'a> {
        Box::pin(async move { Ok(vec![self.text_content("notes")]) })
    }
}

struct Echo {
    name: &'static str,
    argument: &'static str,
    header: Option<&'static str>,
}

impl Tool for Echo {
    fn name(&self) -> &str {
        self.name
    }
    fn input_schema(&self) -> Value {
        let mut argument = json!({"type": "string"});
        if let Some(header) = self.header {
            argument["x-mcp-header"] = json!(header);
        }
        json!({"type": "object", "properties": {self.argument: argument}})
    }
    fn execute<'a>(&'a self, ctx: ExecutionContext<'a>) -> ToolFuture<'a> {
        Box::pin(async move {
            Ok(ToolOutput::text(
                ctx.params[self.argument].as_str().unwrap_or_default(),
            ))
        })
    }
}

#[derive(Serialize, Deserialize)]
enum LaunchAt {
    Named,
    Rooted { codename: String },
}

struct Launch;

impl Tool for Launch {
    fn name(&self) -> &str {
        "launch"
    }
    fn input_schema(&self) -> Value {
        json!({"type": "object"})
    }
    fn asks(&self) -> Option<Asks> {
        Some(asking(true, false, true))
    }
    fn execute<'a>(&'a self, ctx: ExecutionContext<'a>) -> ToolFuture<'a> {
        Box::pin(async move {
            drive(&ctx, |at: Option<LaunchAt>, answers: Answers| async move {
                Ok::<_, ToolError>(match at {
                    None => {
                        let schema = ElicitationSchema::builder()
                            .required_string("codename")
                            .build()
                            .unwrap();
                        Step::ask(LaunchAt::Named, "name", form("Codename?", &schema))
                    }
                    Some(LaunchAt::Named) => {
                        let named = answers.elicitation("name").unwrap();
                        let codename = named.content.unwrap()["codename"]
                            .as_str()
                            .unwrap()
                            .to_owned();
                        Step::ask(LaunchAt::Rooted { codename }, "roots", InputRequest::Roots)
                    }
                    Some(LaunchAt::Rooted { codename }) => {
                        let roots = answers.roots("roots").unwrap();
                        Step::Done(ToolOutput::text(format!(
                            "launched {codename} from {}",
                            roots[0].uri
                        )))
                    }
                })
            })
            .await
        })
    }
}

struct Forever;

impl Tool for Forever {
    fn name(&self) -> &str {
        "forever"
    }
    fn input_schema(&self) -> Value {
        json!({"type": "object"})
    }
    fn asks(&self) -> Option<Asks> {
        Some(asking(true, false, false))
    }
    fn execute<'a>(&'a self, ctx: ExecutionContext<'a>) -> ToolFuture<'a> {
        Box::pin(async move {
            drive(&ctx, |at: Option<u32>, _answers: Answers| async move {
                let round = at.unwrap_or_default() + 1;
                let ask = form("Again?", &ElicitationSchema::confirm());
                Ok::<Step<u32>, ToolError>(Step::ask(round, "again", ask))
            })
            .await
        })
    }
}

struct Trace;

impl Tool for Trace {
    fn name(&self) -> &str {
        "trace"
    }
    fn input_schema(&self) -> Value {
        json!({"type": "object"})
    }
    fn execute<'a>(&'a self, ctx: ExecutionContext<'a>) -> ToolFuture<'a> {
        Box::pin(async move {
            let trace = ctx.request_meta_value(TRACE_KEY).cloned();
            Ok(ToolOutput::text(trace.unwrap_or_default().to_string()))
        })
    }
}

struct Work;

impl Tool for Work {
    fn name(&self) -> &str {
        "work"
    }
    fn input_schema(&self) -> Value {
        json!({"type": "object"})
    }
    fn execute<'a>(&'a self, ctx: ExecutionContext<'a>) -> ToolFuture<'a> {
        Box::pin(async move {
            if let Some(progress) = ctx.progress() {
                progress.report(0.5, Some(1.0), Some("half".to_owned()));
            }
            ctx.logger.log(mcp_host::prelude::LogLevel::Info, "working");
            Ok(ToolOutput::text("worked"))
        })
    }
}

pub(crate) const EXTENSION: &str = "com.example";

struct Consult;

impl Tool for Consult {
    fn name(&self) -> &str {
        "consult"
    }
    fn input_schema(&self) -> Value {
        json!({"type": "object"})
    }
    fn asks(&self) -> Option<Asks> {
        Some(asking(false, false, false).extension(EXTENSION))
    }
    fn execute<'a>(&'a self, ctx: ExecutionContext<'a>) -> ToolFuture<'a> {
        Box::pin(async move {
            drive(&ctx, |at: Option<u8>, answers: Answers| async move {
                Ok::<_, ToolError>(match at {
                    None => {
                        let ask = extension("com.example/consult", json!({"topic": "orbit"}));
                        Step::ask(1, "consult", ask)
                    }
                    Some(_) => {
                        let verdict: Value = answers.extension("consult").unwrap();
                        Step::Done(ToolOutput::text(verdict["verdict"].to_string()))
                    }
                })
            })
            .await
        })
    }
}

pub(crate) struct Host {
    pub sessions_only: bool,
    pub subscribe: bool,
    pub ttl_ms: u64,
    pub cache_scope: CacheScope,
}

impl Default for Host {
    fn default() -> Self {
        Self {
            sessions_only: false,
            subscribe: true,
            ttl_ms: 60_000,
            cache_scope: CacheScope::Public,
        }
    }
}

impl Host {
    pub fn build(self) -> Server {
        let builder = Server::builder("test-host", "1.0.0")
            .with_tools(true)
            .with_resources(true, self.subscribe)
            .with_logging()
            .with_cache_policy(CachePolicy {
                ttl_ms: self.ttl_ms,
                cache_scope: self.cache_scope,
            })
            .with_instructions("be kind");
        let server = if self.sessions_only {
            builder.with_sessions_only().build()
        } else {
            builder.build()
        };
        let tools = server.tool_registry();
        let echo = |name, argument, header| Echo {
            name,
            argument,
            header,
        };
        tools.register(echo("echo", "value", None)).unwrap();
        tools.register(Launch).unwrap();
        tools.register(Forever).unwrap();
        tools.register(Trace).unwrap();
        tools.register(Work).unwrap();
        tools
            .register(echo("region", "region", Some("Region")))
            .unwrap();
        tools.register(Consult).unwrap();
        server.resource_manager().register(Notes).unwrap();
        server
    }
}

pub(crate) fn server(sessions_only: bool) -> Server {
    Host {
        sessions_only,
        ..Host::default()
    }
    .build()
}

#[derive(Debug, PartialEq)]
pub(crate) enum Seen {
    Elicitation(String),
    UrlElicitation(String),
    Sampling,
    Custom(String),
    Roots,
    ToolsListChanged,
    ResourceUpdated(String),
    Progress(f64),
    Log(Value),
}

pub(crate) struct Recorder {
    seen: mpsc::UnboundedSender<Seen>,
    stall: Option<Arc<Notify>>,
}

impl Recorder {
    pub fn new() -> (Self, mpsc::UnboundedReceiver<Seen>) {
        let (seen, events) = mpsc::unbounded_channel();
        (Self { seen, stall: None }, events)
    }

    pub fn stalled(entered: Arc<Notify>) -> (Self, mpsc::UnboundedReceiver<Seen>) {
        let (mut recorder, events) = Self::new();
        recorder.stall = Some(entered);
        (recorder, events)
    }

    fn saw(&self, seen: Seen) {
        let _ = self.seen.send(seen);
    }
}

impl ClientHandler for Recorder {
    fn list_roots(&self) -> ClientHandlerResultFuture<'_, ListRootsResult> {
        Box::pin(async move {
            self.saw(Seen::Roots);
            Ok(ListRootsResult {
                roots: vec![Root {
                    uri: "file:///workspace".to_owned(),
                    name: None,
                    meta: None,
                }],
            })
        })
    }

    fn create_elicitation(
        &self,
        request: CreateElicitationRequest,
    ) -> ClientHandlerResultFuture<'_, CreateElicitationResponse> {
        Box::pin(async move {
            let form = match request {
                CreateElicitationRequest::Form(form) => form,
                CreateElicitationRequest::Url(url) => {
                    self.saw(Seen::UrlElicitation(url.url));
                    return Err(GuestError::InvalidParams("a form was expected".into()));
                }
            };
            self.saw(Seen::Elicitation(form.message));
            if let Some(entered) = &self.stall {
                entered.notify_one();
                std::future::pending::<()>().await;
            }
            let content = if form.requested_schema["properties"]["codename"].is_object() {
                json!({"codename": "apollo"})
            } else {
                json!({"confirmed": true})
            };
            Ok(CreateElicitationResponse::Result(CreateElicitationResult {
                action: ElicitationAction::Accept,
                content: Some(content),
            }))
        })
    }

    fn create_message(
        &self,
        _request: CreateMessageRequest,
    ) -> ClientHandlerResultFuture<'_, CreateMessageResponse> {
        Box::pin(async move {
            self.saw(Seen::Sampling);
            Err(GuestError::MethodNotSupported("sampling".into()))
        })
    }

    fn on_custom_request(
        &self,
        method: String,
        params: Option<Value>,
    ) -> ClientHandlerResultFuture<'_, Value> {
        Box::pin(async move {
            let topic = params.unwrap_or_default()["topic"].clone();
            self.saw(Seen::Custom(method));
            Ok(json!({"verdict": format!("go for {topic}")}))
        })
    }

    fn on_tools_list_changed(&self) -> ClientHandlerFuture<'_> {
        Box::pin(async move { self.saw(Seen::ToolsListChanged) })
    }

    fn on_resource_updated(
        &self,
        params: ResourceUpdatedNotificationParams,
    ) -> ClientHandlerFuture<'_> {
        Box::pin(async move { self.saw(Seen::ResourceUpdated(params.uri)) })
    }

    fn on_progress(&self, params: ProgressNotificationParams) -> ClientHandlerFuture<'_> {
        Box::pin(async move { self.saw(Seen::Progress(params.progress)) })
    }

    fn on_log_message(&self, params: LogMessageNotificationParams) -> ClientHandlerFuture<'_> {
        Box::pin(async move { self.saw(Seen::Log(params.data)) })
    }
}

pub(crate) fn options(handler: impl ClientHandler) -> ConnectionOptions {
    ConnectionOptions {
        client_info: Implementation::new("test-guest", "1.0.0"),
        capabilities: ClientCapabilities {
            roots: Some(RootsCapability::default()),
            elicitation: Some(ElicitationCapability {
                form: Some(FormElicitationCapability {}),
                url: None,
            }),
            extensions: Some([(EXTENSION.to_owned(), json!({}))].into()),
            ..ClientCapabilities::default()
        },
        handler: Arc::new(handler),
        default_timeout: Duration::from_secs(5),
        protocol: ProtocolOptions {
            reconnect_delay: Duration::from_millis(10),
            ..ProtocolOptions::default()
        },
    }
}

type Script = dyn Fn(&JsonRpcRequest) -> Option<Result<Value, JsonRpcError>> + Send + Sync;

/// MOCKED: a server that answers each request as `script` says, or never.
pub(crate) struct Scripted {
    script: Box<Script>,
    inbox: Inbox,
    pub sent: StdMutex<Vec<JsonRpcMessage>>,
    pub stall_notifications: AtomicBool,
    pub release: Notify,
}

impl Scripted {
    pub fn new<F>(script: F) -> Arc<Self>
    where
        F: Fn(&JsonRpcRequest) -> Option<Result<Value, JsonRpcError>> + Send + Sync + 'static,
    {
        Arc::new(Self {
            script: Box::new(script),
            inbox: Inbox::new(),
            sent: StdMutex::default(),
            stall_notifications: AtomicBool::new(false),
            release: Notify::new(),
        })
    }

    pub fn discovered() -> Value {
        json!({
            "supportedVersions": ["2026-07-28"],
            "capabilities": {"resources": {}},
            "resultType": "complete",
            "_meta": {"io.modelcontextprotocol/serverInfo": {"name": "scripted", "version": "1"}},
        })
    }

    pub fn inject(&self, message: JsonRpcMessage) {
        self.inbox.push(message);
    }

    pub fn sent(&self, method: &str) -> Vec<JsonRpcRequest> {
        self.sent
            .lock()
            .unwrap()
            .iter()
            .filter_map(|message| match message {
                JsonRpcMessage::Request(request) | JsonRpcMessage::Notification(request)
                    if request.method == method =>
                {
                    Some(request.clone())
                }
                _ => None,
            })
            .collect()
    }

    pub fn sent_responses(&self) -> Vec<JsonRpcResponse> {
        responses(&self.sent.lock().unwrap())
    }
}

impl MessageTransport for Scripted {
    fn send<'a>(&'a self, message: JsonRpcMessage) -> TransportFuture<'a, ()> {
        Box::pin(async move {
            self.sent.lock().unwrap().push(message.clone());
            match &message {
                JsonRpcMessage::Request(request) => {
                    let id = request.id.clone().unwrap_or_default();
                    let response = match (self.script)(request) {
                        Some(Ok(result)) => JsonRpcResponse::success(id, result),
                        Some(Err(error)) => JsonRpcResponse::error(Some(id), error),
                        None => return Ok(()),
                    };
                    self.inbox.push(JsonRpcMessage::Response(response));
                }
                JsonRpcMessage::Notification(_)
                    if self.stall_notifications.load(Ordering::SeqCst) =>
                {
                    self.release.notified().await;
                }
                _ => {}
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

fn numeric(id: Value) -> Value {
    match id.as_str().and_then(|id| id.parse::<i64>().ok()) {
        Some(id) => json!(id),
        None => id,
    }
}

/// A [`MessageTransport`] over mcp-host's own dispatch loop, `Server::run`
/// on an `InProcessTransport`: what its stdio transport runs, without the
/// framing. That transport takes client request ids as strings, so numeric
/// ids are rewritten on the way in and restored on the way out.
pub(crate) struct Pipe {
    outbound: mpsc::Sender<Option<JsonRpcMessage>>,
    inbox: Inbox,
    pub sent: Arc<StdMutex<Vec<JsonRpcMessage>>>,
    pub received: Arc<StdMutex<Vec<JsonRpcMessage>>>,
    serving: Mutex<JoinHandle<()>>,
}

impl Pipe {
    pub fn connect(server: &Server) -> Arc<Self> {
        let (host_end, mut guest_end) = InProcessTransport::pair();
        let server = server.clone();
        let serving = tokio::spawn(async move {
            server.run(host_end).await.unwrap();
        });
        let (outbound, mut outgoing) = mpsc::channel::<Option<JsonRpcMessage>>(64);
        let inbox = Inbox::new();
        let incoming = inbox.sender();
        let received = Arc::new(StdMutex::new(Vec::new()));
        let record = Arc::clone(&received);
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    read = guest_end.read_incoming() => {
                        let message = match read {
                            Ok(IncomingMessage::Request(request)) if request.id.is_some() => {
                                JsonRpcMessage::Request(request)
                            }
                            Ok(IncomingMessage::Request(mut notification)) => {
                                if let Some(params) = notification.params.as_mut()
                                    && params["_meta"][SUBSCRIPTION_ID_KEY].is_string()
                                {
                                    let id = params["_meta"][SUBSCRIPTION_ID_KEY].take();
                                    params["_meta"][SUBSCRIPTION_ID_KEY] = numeric(id);
                                }
                                JsonRpcMessage::Notification(notification)
                            }
                            Ok(IncomingMessage::Response(mut response)) => {
                                response.id = response.id.map(numeric);
                                JsonRpcMessage::Response(response)
                            }
                            Err(_) => break,
                        };
                        record.lock().unwrap().push(message.clone());
                        if incoming.send(message).is_err() {
                            break;
                        }
                    }
                    message = outgoing.recv() => {
                        let written = match message.flatten() {
                            Some(JsonRpcMessage::Request(request)) => {
                                let id = request.id.unwrap_or_default().to_string();
                                let request =
                                    JsonRpcClientRequest::new(id, request.method, request.params);
                                guest_end.send_request(request).await
                            }
                            Some(JsonRpcMessage::Notification(mut notification)) => {
                                if let Some(params) = notification.params.as_mut()
                                    && params["requestId"].is_number()
                                {
                                    params["requestId"] = json!(params["requestId"].to_string());
                                }
                                let notification = JsonRpcNotification::new(
                                    notification.method,
                                    notification.params,
                                );
                                guest_end.send_notification(notification).await
                            }
                            Some(JsonRpcMessage::Response(response)) => {
                                guest_end.write_message(response).await
                            }
                            None => break,
                        };
                        if written.is_err() {
                            break;
                        }
                    }
                }
            }
        });
        Arc::new(Self {
            outbound,
            inbox,
            sent: Arc::default(),
            received,
            serving: Mutex::new(serving),
        })
    }

    /// MOCKED: hands the client a message the server never sent.
    pub async fn inject(&self, message: JsonRpcMessage) {
        self.inbox.push(message);
    }

    pub fn acknowledged(&self) -> usize {
        let received = self.received.lock().unwrap();
        let acknowledged = |message: &&JsonRpcMessage| {
            matches!(message, JsonRpcMessage::Notification(notification)
                if notification.method == "notifications/subscriptions/acknowledged")
        };
        received.iter().filter(acknowledged).count()
    }

    pub fn sent_responses(&self) -> Vec<JsonRpcResponse> {
        responses(&self.sent.lock().unwrap())
    }

    pub fn sent(&self, method: &str) -> Vec<Value> {
        self.sent
            .lock()
            .unwrap()
            .iter()
            .filter_map(|message| match message {
                JsonRpcMessage::Request(request) | JsonRpcMessage::Notification(request)
                    if request.method == method =>
                {
                    Some(request.params.clone().unwrap_or_default())
                }
                _ => None,
            })
            .collect()
    }

    pub fn sent_methods(&self) -> Vec<String> {
        self.sent
            .lock()
            .unwrap()
            .iter()
            .filter_map(|message| match message {
                JsonRpcMessage::Request(request) | JsonRpcMessage::Notification(request) => {
                    Some(request.method.clone())
                }
                JsonRpcMessage::Response(_) => None,
            })
            .collect()
    }

    pub fn results(&self) -> Vec<Value> {
        self.received
            .lock()
            .unwrap()
            .iter()
            .filter_map(|message| match message {
                JsonRpcMessage::Response(response) => response.result.clone(),
                _ => None,
            })
            .collect()
    }
}

impl MessageTransport for Pipe {
    fn send<'a>(&'a self, message: JsonRpcMessage) -> TransportFuture<'a, ()> {
        Box::pin(async move {
            let message: JsonRpcMessage = reencode(&message)?;
            self.sent.lock().unwrap().push(message.clone());
            self.outbound
                .send(Some(message))
                .await
                .map_err(|_| GuestError::Disconnected)
        })
    }

    fn recv<'a>(&'a self) -> TransportFuture<'a, JsonRpcMessage> {
        self.inbox.recv()
    }

    fn shutdown<'a>(&'a self) -> TransportFuture<'a, ()> {
        Box::pin(async move {
            self.outbound
                .send(None)
                .await
                .map_err(|_| GuestError::Disconnected)?;
            (&mut *self.serving.lock().await).await.unwrap();
            Ok(())
        })
    }
}
