use rama::telemetry::tracing;
use rama::telemetry::tracing::Instrument;
use std::future::Future;
use std::sync::Arc;
use std::sync::Weak;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::Duration;

use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Map;
use serde_json::Value;
use tokio::sync::RwLock;
use tokio::sync::mpsc;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

use crate::error::GuestError;
use crate::lock::lock;
use crate::protocol::CallToolRequestParams;
use crate::protocol::CallToolResponse;
use crate::protocol::CompleteRequest;
use crate::protocol::CompleteResult;
use crate::protocol::ErrorCode;
use crate::protocol::GetPromptRequestParams;
use crate::protocol::GetPromptResult;
use crate::protocol::GetTaskParams;
use crate::protocol::ListPromptsResult;
use crate::protocol::ListResourceTemplatesResult;
use crate::protocol::ListResourcesResult;
use crate::protocol::ListTasksResult;
use crate::protocol::ListToolsResult;
use crate::protocol::PaginatedRequestParams;
use crate::protocol::PromptInfo;
use crate::protocol::ReadResourceRequestParams;
use crate::protocol::ReadResourceResult;
use crate::protocol::RequestId;
use crate::protocol::ResourceInfo;
use crate::protocol::ResourceTemplateInfo;
use crate::protocol::ServerInfo;
use crate::protocol::SetLevelRequest;
use crate::protocol::StringMap;
use crate::protocol::SubscribeRequestParams;
use crate::protocol::Task;
use crate::protocol::ToolInfo;
use crate::stateless::HttpLink;
use crate::stateless::INPUT_METHODS;
use crate::stateless::MAX_INPUT_ANSWERS;
use crate::stateless::RequestMetaHook;
use crate::stateless::Stateless;
use crate::stateless::input_required;
use crate::stateless::mirror_arguments;
use crate::stateless::stamp;
use crate::transport::MessageTransport;
use crate::transport::RequestLifetime;
use mcp_wire::protocol::types::SubscriptionFilter;

const COMMAND_QUEUE_TIMEOUT: Duration = Duration::from_secs(1);
const GRACEFUL_DISCONNECT_TIMEOUT: Duration = Duration::from_secs(8);
const FORCE_DISCONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const RUNTIME_JOIN_TIMEOUT: Duration = Duration::from_secs(2);

const MAX_LIST_PAGES: usize = 1024;

async fn within<F: Future>(
    deadline: tokio::time::Instant,
    timeout: Duration,
    future: F,
) -> Result<F::Output, GuestError> {
    tokio::time::timeout_at(deadline, future)
        .await
        .map_err(|_| GuestError::Timeout(timeout))
}

fn own_meta(params: Option<&Value>) -> Option<&Map<String, Value>> {
    let own = params.and_then(|params| params.get("_meta"));
    own.and_then(Value::as_object).filter(|own| !own.is_empty())
}

fn overlay(base: ExtraMeta, over: Option<&Map<String, Value>>) -> ExtraMeta {
    let Some(over) = over.filter(|over| !over.is_empty()) else {
        return base;
    };
    let mut meta = base.unwrap_or_default();
    meta.extend(over.iter().map(|(key, value)| (key.clone(), value.clone())));
    Some(meta)
}

fn effective_meta(extra: &ExtraMeta, params: Option<&Value>) -> ExtraMeta {
    overlay(extra.clone(), own_meta(params))
}

fn in_scope(stored: &ExtraMeta, extra: &ExtraMeta, params: Option<&Value>) -> bool {
    let Some(own) = own_meta(params) else {
        return stored == extra;
    };
    let Some(stored) = stored else {
        return false;
    };
    let extra = extra.as_ref();
    let inherited = extra.map_or(0, |extra| {
        extra.keys().filter(|key| !own.contains_key(*key)).count()
    });
    stored.len() == own.len() + inherited
        && stored.iter().all(|(key, value)| {
            own.get(key)
                .or_else(|| extra.and_then(|extra| extra.get(key)))
                == Some(value)
        })
}

fn tool_headers(tools: &[ToolInfo], params: Option<&Value>) -> Vec<(String, String)> {
    let Some(params) = params else {
        return Vec::new();
    };
    let called = tools
        .iter()
        .find(|tool| params["name"].as_str() == Some(tool.name.as_str()));
    called.map_or_else(Vec::new, |tool| {
        mirror_arguments(&tool.input_schema, &params["arguments"])
    })
}

trait Paged: DeserializeOwned {
    type Item: Clone;
    const METHOD: &'static str;
    fn page(self) -> (Vec<Self::Item>, Option<String>);
}

trait Listed: Paged {
    fn cache(shared: &SharedState) -> &CachedList<Self::Item>;
    fn changes(granted: &SubscriptionFilter) -> bool;
}

macro_rules! paged {
    ($result:ty, $item:ty, $field:ident, $method:literal) => {
        impl Paged for $result {
            type Item = $item;
            const METHOD: &'static str = $method;
            fn page(self) -> (Vec<$item>, Option<String>) {
                (self.$field, self.next_cursor)
            }
        }
    };
    ($result:ty, $item:ty, $field:ident, $method:literal, $cache:ident, $changes:ident) => {
        paged!($result, $item, $field, $method);
        impl Listed for $result {
            fn cache(shared: &SharedState) -> &CachedList<$item> {
                &shared.$cache
            }
            fn changes(granted: &SubscriptionFilter) -> bool {
                granted.$changes
            }
        }
    };
}

paged!(ListTasksResult, Task, tasks, "tasks/list");
paged!(
    ListToolsResult,
    ToolInfo,
    tools,
    "tools/list",
    tools,
    tools_list_changed
);
paged!(
    ListResourcesResult,
    ResourceInfo,
    resources,
    "resources/list",
    resources,
    resources_list_changed
);
paged!(
    ListResourceTemplatesResult,
    ResourceTemplateInfo,
    resource_templates,
    "resources/templates/list",
    resource_templates,
    resources_list_changed
);
paged!(
    ListPromptsResult,
    PromptInfo,
    prompts,
    "prompts/list",
    prompts,
    prompts_list_changed
);

pub(crate) enum RuntimeCommand {
    Request {
        request_id: RequestId,
        method: String,
        params: Option<Value>,
        response_tx: oneshot::Sender<Result<Value, GuestError>>,
        span: tracing::Span,
        lifetime: Arc<RequestLifetime>,
    },
    Notification {
        method: String,
        params: Option<Value>,
        response_tx: oneshot::Sender<Result<(), GuestError>>,
    },
    Shutdown {
        response_tx: oneshot::Sender<Result<(), GuestError>>,
    },
}

pub(crate) type ExtraMeta = Option<Map<String, Value>>;

#[derive(Clone, PartialEq)]
pub(crate) struct Validity {
    stream: Option<RequestId>,
    session: u64,
    stateless: bool,
}

struct Entry<T> {
    scope: ExtraMeta,
    validity: Validity,
    expires: Option<tokio::time::Instant>,
    items: Vec<T>,
}

fn shared_for(result: &Value) -> Duration {
    if result["cacheScope"] != "public" {
        return Duration::ZERO;
    }
    Duration::from_millis(result["ttlMs"].as_u64().unwrap_or(0))
}

struct Slot<T> {
    written: u64,
    entry: Option<Entry<T>>,
}

pub(crate) struct CachedList<T> {
    tickets: AtomicU64,
    slot: RwLock<Slot<T>>,
}

impl<T: Clone> CachedList<T> {
    fn new() -> Self {
        Self {
            tickets: AtomicU64::new(0),
            slot: RwLock::new(Slot {
                written: 0,
                entry: None,
            }),
        }
    }

    fn ticket(&self) -> u64 {
        self.tickets.fetch_add(1, Ordering::AcqRel) + 1
    }

    pub async fn invalidate(&self) {
        let mut slot = self.slot.write().await;
        slot.written = self.ticket();
        slot.entry = None;
    }

    #[cfg(test)]
    pub async fn hold(&self) -> impl Drop + '_ {
        self.slot.write().await
    }

    async fn cached<R>(
        &self,
        in_scope: impl FnOnce(&ExtraMeta) -> bool,
        validity: &Validity,
        read: impl FnOnce(&[T]) -> R,
    ) -> Option<R> {
        let slot = self.slot.read().await;
        let entry = slot.entry.as_ref()?;
        let live = entry.validity == *validity
            && in_scope(&entry.scope)
            && entry
                .expires
                .is_none_or(|expires| tokio::time::Instant::now() < expires);
        live.then(|| read(&entry.items))
    }

    async fn replace(&self, ticket: u64, entry: Option<Entry<T>>) {
        let mut slot = self.slot.write().await;
        if ticket > slot.written {
            slot.written = ticket;
            slot.entry = entry;
        }
    }
}

pub(crate) struct SharedState {
    pub info: ServerInfo,
    pub default_timeout: Duration,
    pub tools: CachedList<ToolInfo>,
    pub resources: CachedList<crate::protocol::ResourceInfo>,
    pub resource_templates: CachedList<crate::protocol::ResourceTemplateInfo>,
    pub prompts: CachedList<crate::protocol::PromptInfo>,
    pub stateless: Option<Stateless>,
    pub declared: Arc<mcp_wire::protocol::capabilities::ClientCapabilities>,
    pub request_meta: Option<RequestMetaHook>,
    pub link: Option<Arc<HttpLink>>,
    next_id: AtomicU64,
    cancel_tx: mpsc::UnboundedSender<Cancellation>,
    cancel_rx: std::sync::Mutex<Option<mpsc::UnboundedReceiver<Cancellation>>>,
}

pub(crate) type Cancellation = (RequestId, Option<String>);

impl SharedState {
    pub fn new(info: ServerInfo, default_timeout: Duration) -> Self {
        let (cancel_tx, cancel_rx) = mpsc::unbounded_channel();
        Self {
            cancel_tx,
            cancel_rx: std::sync::Mutex::new(Some(cancel_rx)),
            info,
            default_timeout,
            tools: CachedList::new(),
            resources: CachedList::new(),
            resource_templates: CachedList::new(),
            prompts: CachedList::new(),
            stateless: None,
            declared: Default::default(),
            request_meta: None,
            link: None,
            next_id: AtomicU64::new(2),
        }
    }

    pub fn next_request_id(&self) -> RequestId {
        RequestId::number(self.next_id.fetch_add(1, Ordering::Relaxed) as i64)
    }

    pub fn cancel(&self, request_id: RequestId, reason: Option<String>) {
        let _ = self.cancel_tx.send((request_id, reason));
    }

    pub fn take_cancellations(&self) -> Option<mpsc::UnboundedReceiver<Cancellation>> {
        lock(&self.cancel_rx).take()
    }

    pub fn extra_meta(&self, method: &str) -> ExtraMeta {
        self.request_meta.as_ref()?(method)
    }

    pub fn stamp_notification(&self, params: Option<Value>) -> Option<Value> {
        match &self.stateless {
            Some(stateless) => stamp(params, None, stateless.meta()),
            None => params,
        }
    }

    pub async fn invalidate_lists(&self) {
        self.tools.invalidate().await;
        self.resources.invalidate().await;
        self.resource_templates.invalidate().await;
        self.prompts.invalidate().await;
    }

    fn validity(&self, changes: fn(&SubscriptionFilter) -> bool) -> Option<Validity> {
        let Some(stateless) = &self.stateless else {
            return Some(Validity {
                stream: None,
                session: self.link.as_ref().map_or(0, |link| link.session()),
                stateless: false,
            });
        };
        let scope = self.extra_meta("subscriptions/listen");
        let listening = stateless.listening.borrow();
        if listening.meta != scope {
            stateless.reopen.notify_one();
            return None;
        }
        let granted = listening.granted.as_ref().is_some_and(changes);
        granted.then(|| Validity {
            stream: listening.request.clone(),
            session: 0,
            stateless: true,
        })
    }
}

struct CancelOnDrop<'a> {
    shared: &'a SharedState,
    lifetime: &'a RequestLifetime,
    request_id: Option<RequestId>,
}

impl Drop for CancelOnDrop<'_> {
    fn drop(&mut self) {
        self.lifetime.abandon();
        if let Some(request_id) = self.request_id.take() {
            self.shared.cancel(request_id, None);
        }
    }
}

struct Mirrored<'a> {
    link: Option<&'a HttpLink>,
    request_id: &'a RequestId,
}

impl Drop for Mirrored<'_> {
    fn drop(&mut self) {
        if let Some(link) = self.link {
            link.take_mirrored(&self.request_id.to_value().to_string());
        }
    }
}

fn listening_closed(stateless: &Stateless) -> bool {
    stateless.listening.borrow().closed
}

fn grants(state: &crate::stateless::Listening, uri: &str) -> bool {
    let granted = state.granted.as_ref();
    granted.is_some_and(|granted| {
        granted
            .resource_subscriptions
            .iter()
            .any(|held| held == uri)
    })
}

struct Subscribing<'a> {
    stateless: &'a Stateless,
    uri: Option<&'a str>,
    holder: u64,
}

impl Drop for Subscribing<'_> {
    fn drop(&mut self) {
        if let Some(uri) = self.uri {
            self.stateless.subscriptions.send_if_modified(|subscribed| {
                let Some(interest) = subscribed.get_mut(uri) else {
                    return false;
                };
                interest.pending.remove(&self.holder);
                let abandoned = !interest.held && interest.pending.is_empty();
                if abandoned {
                    subscribed.remove(uri);
                }
                abandoned
            });
        }
    }
}

#[derive(Clone)]
pub struct McpSession {
    inner: Arc<McpSessionInner>,
}

struct McpSessionInner {
    command_tx: mpsc::Sender<RuntimeCommand>,
    shared: Arc<SharedState>,
    lifecycle: RuntimeLifecycle,
}

mod lifecycle;
use lifecycle::RuntimeLifecycle;

#[derive(Clone)]
pub struct WeakMcpSession {
    inner: Weak<McpSessionInner>,
}

impl WeakMcpSession {
    pub fn upgrade(&self) -> Option<McpSession> {
        self.inner.upgrade().map(|inner| McpSession { inner })
    }
}

impl McpSession {
    pub(crate) fn new(
        command_tx: mpsc::Sender<RuntimeCommand>,
        shared: Arc<SharedState>,
        transport: Arc<dyn MessageTransport>,
        runtime_task: JoinHandle<()>,
    ) -> Self {
        Self {
            inner: Arc::new(McpSessionInner {
                command_tx,
                shared,
                lifecycle: RuntimeLifecycle::new(transport, runtime_task),
            }),
        }
    }

    #[cfg(test)]
    pub(crate) fn shared(&self) -> &SharedState {
        &self.inner.shared
    }

    pub fn downgrade(&self) -> WeakMcpSession {
        WeakMcpSession {
            inner: Arc::downgrade(&self.inner),
        }
    }

    pub fn server_info(&self) -> ServerInfo {
        self.inner.shared.info.clone()
    }

    pub fn protocol_version(&self) -> &str {
        &self.inner.shared.info.protocol_version
    }

    /// Whether the connection runs a stateless protocol version, without `initialize`.
    pub fn is_stateless(&self) -> bool {
        self.inner.shared.stateless.is_some()
    }

    pub fn default_timeout(&self) -> Duration {
        self.inner.shared.default_timeout
    }

    pub async fn request_value(
        &self,
        method: impl Into<String>,
        params: Option<Value>,
    ) -> Result<Value, GuestError> {
        self.request_value_with_timeout(method, params, None).await
    }

    pub async fn request_value_with_timeout(
        &self,
        method: impl Into<String>,
        params: Option<Value>,
        timeout_override: Option<Duration>,
    ) -> Result<Value, GuestError> {
        let method = method.into();
        let extra = self.inner.shared.extra_meta(&method);
        self.traced(method, params, timeout_override, extra).await
    }

    async fn traced(
        &self,
        method: String,
        params: Option<Value>,
        timeout_override: Option<Duration>,
        extra: ExtraMeta,
    ) -> Result<Value, GuestError> {
        let span = tracing::info_span!(
            "mcp.guest.request",
            rpc.system = "jsonrpc",
            rpc.method = %method,
            otel.kind = "client",
            otel.status_code = tracing::field::Empty,
        );
        let result = self
            .request_inner(method, params, timeout_override, extra)
            .instrument(span.clone())
            .await;
        span.record(
            "otel.status_code",
            if result.is_ok() { "OK" } else { "ERROR" },
        );
        result
    }

    async fn request_inner(
        &self,
        method: String,
        params: Option<Value>,
        timeout_override: Option<Duration>,
        extra: ExtraMeta,
    ) -> Result<Value, GuestError> {
        self.inner.lifecycle.ensure_accepting()?;
        let shared = &self.inner.shared;
        let timeout = timeout_override.unwrap_or(shared.default_timeout);
        let deadline = tokio::time::Instant::now() + timeout;
        let Some(stateless) = &shared.stateless else {
            let params = stamp(params, extra, Map::new());
            return self
                .exchange(method, params, deadline, timeout, Vec::new())
                .await;
        };
        if shared.request_meta.is_some() {
            let scope = shared.extra_meta("subscriptions/listen");
            if stateless.listening.borrow().meta != scope {
                stateless.reopen.notify_one();
            }
        }
        if !INPUT_METHODS.contains(&method.as_str()) {
            let params = stamp(params, extra, stateless.meta());
            let mut result = self
                .exchange(method.clone(), params, deadline, timeout, Vec::new())
                .await?;
            if input_required(&mut result)?.is_some() {
                return Err(GuestError::Protocol(format!(
                    "{method} cannot ask for input"
                )));
            }
            return Ok(result);
        }
        let mirroring = shared.link.is_some() && method == "tools/call";
        let tools_scope =
            mirroring.then(|| overlay(shared.extra_meta(ListToolsResult::METHOD), extra.as_ref()));
        let mut mirrored = match &tools_scope {
            Some(scope) => self.cached_tool_headers(scope, params.as_ref()).await,
            None => Vec::new(),
        };
        let mut answered = None;
        let mut relisted = false;
        let mut asked = 0;
        loop {
            let mut round = stamp(params.clone(), extra.clone(), stateless.meta());
            if let (Some((responses, state)), Some(Value::Object(round))) =
                (answered.clone(), round.as_mut())
            {
                round.insert("inputResponses".to_owned(), Value::Object(responses));
                match state {
                    Some(state) => round.insert("requestState".to_owned(), Value::String(state)),
                    None => round.remove("requestState"),
                };
            }
            let mut result = match self
                .exchange(method.clone(), round, deadline, timeout, mirrored.clone())
                .await
            {
                Err(GuestError::Server { code, .. })
                    if !relisted && tools_scope.is_some() && code == ErrorCode::HEADER_MISMATCH =>
                {
                    relisted = true;
                    let scope = tools_scope
                        .as_ref()
                        .and_then(|scope| effective_meta(scope, params.as_ref()));
                    let refreshed = self.refresh_headers(scope, params.as_ref());
                    mirrored = within(deadline, timeout, refreshed).await??;
                    continue;
                }
                result => result?,
            };
            let Some(required) = input_required(&mut result)? else {
                return Ok(result);
            };
            asked += required.input_requests.len().max(1);
            if asked > MAX_INPUT_ANSWERS {
                return Err(GuestError::Protocol(format!(
                    "{method} asked for more than {MAX_INPUT_ANSWERS} inputs"
                )));
            }
            let responses = within(
                deadline,
                timeout,
                stateless.answer(&method, required.input_requests),
            )
            .await??;
            answered = Some((responses, required.request_state));
            if let Some(scope) = &tools_scope {
                mirrored = self.cached_tool_headers(scope, params.as_ref()).await;
                relisted = false;
            }
        }
    }

    async fn cached_tool_headers(
        &self,
        scope: &ExtraMeta,
        params: Option<&Value>,
    ) -> Vec<(String, String)> {
        let headers = |tools: &[ToolInfo]| tool_headers(tools, params);
        let in_scope = |stored: &ExtraMeta| in_scope(stored, scope, params);
        let headers = self.cached::<ListToolsResult, _>(in_scope, headers).await;
        headers.unwrap_or_default()
    }

    fn refresh_headers<'a>(
        &'a self,
        scope: ExtraMeta,
        params: Option<&'a Value>,
    ) -> crate::transport::TransportFuture<'a, Vec<(String, String)>> {
        let kept = move |tools: &[ToolInfo]| tool_headers(tools, params);
        let fetched = move |tools: Vec<ToolInfo>| tool_headers(&tools, params);
        Box::pin(self.fetch_list::<ListToolsResult, _>(scope, kept, fetched))
    }

    async fn exchange(
        &self,
        method: String,
        params: Option<Value>,
        deadline: tokio::time::Instant,
        timeout: Duration,
        mirrored: Vec<(String, String)>,
    ) -> Result<Value, GuestError> {
        let shared = &self.inner.shared;
        let request_id = shared.next_request_id();
        let (response_tx, response_rx) = oneshot::channel();
        let lifetime = Arc::new(RequestLifetime::until(deadline, timeout));
        let link = shared.link.as_deref().filter(|_| !mirrored.is_empty());
        if let Some(link) = link {
            link.mirror(&request_id, mirrored);
        }
        let _mirrored = Mirrored {
            link,
            request_id: &request_id,
        };

        within(
            deadline,
            timeout,
            self.inner.command_tx.send(RuntimeCommand::Request {
                request_id: request_id.clone(),
                method,
                params,
                response_tx,
                span: tracing::Span::current(),
                lifetime: Arc::clone(&lifetime),
            }),
        )
        .await?
        .map_err(|_| GuestError::Disconnected)?;

        let mut dropped = CancelOnDrop {
            shared,
            lifetime: &lifetime,
            request_id: (self.is_stateless() || shared.link.is_some()).then(|| request_id.clone()),
        };
        let response = within(deadline, timeout, response_rx).await;
        dropped.request_id = None;
        match response {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err(GuestError::Disconnected),
            Err(_) => {
                lifetime.abandon();
                let reason = format!("request timed out after {timeout:?}");
                shared.cancel(request_id.clone(), Some(reason));
                Err(GuestError::Timeout(timeout))
            }
        }
    }

    pub async fn request<TParams, TResult>(
        &self,
        method: impl Into<String>,
        params: &TParams,
    ) -> Result<TResult, GuestError>
    where
        TParams: Serialize + ?Sized,
        TResult: DeserializeOwned,
    {
        self.request_with_timeout(method, params, None).await
    }

    pub async fn request_with_timeout<TParams, TResult>(
        &self,
        method: impl Into<String>,
        params: &TParams,
        timeout_override: Option<Duration>,
    ) -> Result<TResult, GuestError>
    where
        TParams: Serialize + ?Sized,
        TResult: DeserializeOwned,
    {
        let value = self
            .request_value_with_timeout(
                method,
                Some(serde_json::to_value(params)?),
                timeout_override,
            )
            .await?;
        serde_json::from_value(value).map_err(GuestError::from)
    }

    pub async fn notify_value(
        &self,
        method: impl Into<String>,
        params: Option<Value>,
    ) -> Result<(), GuestError> {
        self.inner.lifecycle.ensure_accepting()?;
        let timeout = self.inner.shared.default_timeout;
        let deadline = tokio::time::Instant::now() + timeout;
        let params = self.inner.shared.stamp_notification(params);
        let (response_tx, response_rx) = oneshot::channel();
        let notification = RuntimeCommand::Notification {
            method: method.into(),
            params,
            response_tx,
        };
        within(deadline, timeout, self.inner.command_tx.send(notification))
            .await?
            .map_err(|_| GuestError::Disconnected)?;
        within(deadline, timeout, response_rx)
            .await?
            .map_err(|_| GuestError::Disconnected)?
    }

    pub async fn notify<TParams>(
        &self,
        method: impl Into<String>,
        params: Option<&TParams>,
    ) -> Result<(), GuestError>
    where
        TParams: Serialize + ?Sized,
    {
        let params = match params {
            Some(params) => Some(serde_json::to_value(params)?),
            None => None,
        };
        self.notify_value(method, params).await
    }

    pub async fn ping(&self) -> Result<(), GuestError> {
        let method = if self.is_stateless() {
            "server/discover"
        } else {
            "ping"
        };
        self.request_value(method, Some(serde_json::json!({})))
            .await?;
        Ok(())
    }

    /// Drive a cursor-based MCP list endpoint to completion, collecting all
    /// pages into a single `Vec<Item>`.
    async fn paginated_list<P: Paged>(
        &self,
        scope: &ExtraMeta,
    ) -> Result<(Vec<P::Item>, Duration), GuestError> {
        let method = P::METHOD;
        let mut cursor: Option<String> = None;
        let mut items = Vec::new();
        let mut ttl: Option<Duration> = None;
        for _ in 0..MAX_LIST_PAGES {
            let params = PaginatedRequestParams {
                cursor: cursor.take(),
            };
            let page = self
                .traced(
                    method.to_owned(),
                    Some(serde_json::to_value(&params)?),
                    None,
                    scope.clone(),
                )
                .await?;
            let paged = shared_for(&page);
            ttl = Some(ttl.map_or(paged, |ttl| ttl.min(paged)));
            let (page, next) = serde_json::from_value::<P>(page)?.page();
            items.extend(page);
            if next.is_none() {
                return Ok((items, ttl.unwrap_or(paged)));
            }
            if next == params.cursor {
                return Err(GuestError::Protocol(format!(
                    "{method} returned the same cursor twice"
                )));
            }
            cursor = next;
        }
        Err(GuestError::Protocol(format!(
            "{method} did not complete within {MAX_LIST_PAGES} pages"
        )))
    }

    async fn cached<L: Listed, R>(
        &self,
        in_scope: impl FnOnce(&ExtraMeta) -> bool,
        read: impl FnOnce(&[L::Item]) -> R,
    ) -> Option<R> {
        let shared = &self.inner.shared;
        let validity = shared.validity(L::changes)?;
        L::cache(shared).cached(in_scope, &validity, read).await
    }

    async fn cached_list<L: Listed>(&self) -> Result<Vec<L::Item>, GuestError> {
        let scope = self.inner.shared.extra_meta(L::METHOD);
        let in_scope = |stored: &ExtraMeta| *stored == scope;
        if let Some(cached) = self.cached::<L, _>(in_scope, <[_]>::to_vec).await {
            return Ok(cached);
        }
        self.fetch_list::<L, _>(scope, <[_]>::to_vec, |items| items)
            .await
    }

    async fn fetch_list<L: Listed, R>(
        &self,
        scope: ExtraMeta,
        kept: impl FnOnce(&[L::Item]) -> R,
        fetched: impl FnOnce(Vec<L::Item>) -> R,
    ) -> Result<R, GuestError> {
        let shared = &self.inner.shared;
        let cache = L::cache(shared);
        let ticket = cache.ticket();
        let validity = shared.validity(L::changes);
        let started = tokio::time::Instant::now();
        let (items, ttl) = self.paginated_list::<L>(&scope).await?;
        let Some(validity) = validity.filter(|validity| {
            shared.validity(L::changes).as_ref() == Some(validity)
                && (!validity.stateless || !ttl.is_zero())
        }) else {
            cache.replace(ticket, None).await;
            return Ok(fetched(items));
        };
        let read = kept(&items);
        let entry = Entry {
            scope,
            expires: validity.stateless.then(|| started + ttl),
            validity,
            items,
        };
        cache.replace(ticket, Some(entry)).await;
        Ok(read)
    }

    pub async fn list_tools(&self) -> Result<Vec<ToolInfo>, GuestError> {
        self.cached_list::<ListToolsResult>().await
    }

    pub async fn tools(&self) -> Option<Vec<ToolInfo>> {
        let shared = &self.inner.shared;
        let in_scope = |stored: &ExtraMeta| *stored == shared.extra_meta(ListToolsResult::METHOD);
        self.cached::<ListToolsResult, _>(in_scope, <[_]>::to_vec)
            .await
    }

    pub async fn call_tool(
        &self,
        name: impl Into<String>,
        arguments: Option<Map<String, Value>>,
    ) -> Result<CallToolResponse, GuestError> {
        self.call_tool_with(CallToolRequestParams {
            name: name.into(),
            arguments,
            meta: None,
            task: None,
        })
        .await
    }

    pub async fn call_tool_with(
        &self,
        params: CallToolRequestParams,
    ) -> Result<CallToolResponse, GuestError> {
        let result = self
            .request_value("tools/call", Some(params.into_value()?))
            .await?;
        if !self.is_stateless() {
            return Ok(serde_json::from_value(result)?);
        }
        if result.get("content").is_none() {
            return Err(GuestError::Protocol(
                "tools/call returned a result without content".to_owned(),
            ));
        }
        Ok(CallToolResponse::Result(serde_json::from_value(result)?))
    }

    pub async fn list_resources(&self) -> Result<Vec<crate::protocol::ResourceInfo>, GuestError> {
        self.cached_list::<ListResourcesResult>().await
    }

    /// Discover listed MCP Apps views. Tool-linked views need not be listed.
    pub async fn list_ui_resources(
        &self,
    ) -> Result<Vec<crate::protocol::ResourceInfo>, GuestError> {
        Ok(self
            .list_resources()
            .await?
            .into_iter()
            .filter(crate::protocol::ResourceInfo::is_mcp_app)
            .collect())
    }

    pub async fn list_resource_templates(
        &self,
    ) -> Result<Vec<crate::protocol::ResourceTemplateInfo>, GuestError> {
        self.cached_list::<ListResourceTemplatesResult>().await
    }

    pub async fn read_resource(
        &self,
        uri: impl Into<String>,
    ) -> Result<ReadResourceResult, GuestError> {
        self.read_resource_with(ReadResourceRequestParams {
            uri: uri.into(),
            meta: None,
        })
        .await
    }

    pub async fn read_resource_with(
        &self,
        params: ReadResourceRequestParams,
    ) -> Result<ReadResourceResult, GuestError> {
        let read = self
            .request_value("resources/read", Some(params.into_value()))
            .await?;
        Ok(serde_json::from_value(read)?)
    }

    /// Read a view without executing HTML or granting its requested permissions.
    ///
    /// Uses cached listing metadata as a fallback: call `list_resources()` or
    /// `list_ui_resources()` first if you need that fallback. Does not require
    /// the URI to be listed and never fetches a URI via HTTP or the filesystem.
    pub async fn read_ui_resource(
        &self,
        uri: impl Into<String>,
    ) -> Result<crate::protocol::UiResource, GuestError> {
        let uri = uri.into();
        if !crate::protocol::apps::is_ui_uri(&uri) {
            return Err(GuestError::InvalidParams(
                crate::protocol::apps::AppsError::InvalidUri(uri).to_string(),
            ));
        }
        let shared = &self.inner.shared;
        let extra = shared.extra_meta("resources/read");
        let params = ReadResourceRequestParams {
            uri: uri.clone(),
            meta: None,
        }
        .into_value();
        let scope = effective_meta(&extra, Some(&params));
        let method = "resources/read".to_owned();
        let read = self.traced(method, Some(params), None, extra).await?;
        let result: ReadResourceResult = serde_json::from_value(read)?;
        let mut matching = result
            .contents
            .into_iter()
            .filter(|contents| contents.uri() == uri);
        let contents = matching.next().ok_or_else(|| {
            GuestError::Protocol(format!("resources/read returned no contents for {uri}"))
        })?;
        if matching.next().is_some() {
            return Err(GuestError::Protocol(format!(
                "resources/read returned multiple views for {uri}"
            )));
        }
        let listed = |listings: &[crate::protocol::ResourceInfo]| {
            listings.iter().find(|listing| listing.uri == uri).cloned()
        };
        let listing = self
            .cached::<ListResourcesResult, _>(|stored| *stored == scope, listed)
            .await
            .flatten();
        crate::protocol::UiResource::from_contents(contents, listing.as_ref())
    }

    /// Read the view linked from a tool; visibility-only metadata has no view.
    pub async fn read_tool_ui(
        &self,
        tool: &ToolInfo,
    ) -> Result<Option<crate::protocol::UiResource>, GuestError> {
        match tool.ui()?.and_then(|ui| ui.resource_uri) {
            Some(uri) => self.read_ui_resource(uri).await.map(Some),
            None => Ok(None),
        }
    }

    pub async fn subscribe_resource(&self, uri: impl Into<String>) -> Result<(), GuestError> {
        self.subscribe_request("resources/subscribe", uri).await
    }

    pub async fn unsubscribe_resource(&self, uri: impl Into<String>) -> Result<(), GuestError> {
        self.subscribe_request("resources/unsubscribe", uri).await
    }

    async fn subscribe_stateless(
        &self,
        stateless: &Stateless,
        uri: String,
    ) -> Result<(), GuestError> {
        let shared = &self.inner.shared;
        let timeout = shared.default_timeout;
        let deadline = tokio::time::Instant::now() + timeout;
        let meta = shared.extra_meta("subscriptions/listen");
        let mut listening = stateless.listening.subscribe();
        let held = {
            let subscribed = stateless.subscriptions.borrow();
            subscribed.get(&uri).is_some_and(|interest| interest.held)
        };
        let seen = {
            let state = listening.borrow();
            if held && state.meta == meta && grants(&state, &uri) {
                return Ok(());
            }
            state.epoch
        };
        let holder = stateless.next_holder.fetch_add(1, Ordering::Relaxed);
        stateless.subscriptions.send_modify(|subscribed| {
            subscribed
                .entry(uri.clone())
                .or_default()
                .pending
                .insert(holder);
        });
        let mut pending = Subscribing {
            stateless,
            uri: Some(uri.as_str()),
            holder,
        };
        let mut subscribed = stateless.subscriptions.subscribe();
        let withdrawn = subscribed.wait_for(|subscribed| {
            let interest = subscribed.get(&uri);
            !interest.is_some_and(|interest| interest.pending.contains(&holder))
        });
        let settled = listening.wait_for(|state| {
            let asked = state.asked.resource_subscriptions.contains(&uri);
            state.closed || (state.epoch > seen && state.granted.is_some() && asked)
        });
        let decided = async {
            tokio::select! {
                biased;
                _ = withdrawn => Ok::<_, GuestError>(false),
                settled = settled => {
                    let settled = settled.map_err(|_| GuestError::Disconnected)?;
                    Ok(!settled.closed && grants(&settled, &uri))
                }
            }
        };
        let granted = within(deadline, timeout, decided).await??;
        if !granted {
            return Err(GuestError::MethodNotSupported(format!(
                "resources/subscribe: the server did not grant {uri}"
            )));
        }
        pending.uri = None;
        stateless.subscriptions.send_if_modified(|subscribed| {
            if let Some(interest) = subscribed.get_mut(&uri) {
                interest.pending.remove(&holder);
                interest.held = true;
            }
            false
        });
        Ok(())
    }

    async fn unsubscribe_stateless(
        &self,
        stateless: &Stateless,
        uri: &str,
    ) -> Result<(), GuestError> {
        let timeout = self.inner.shared.default_timeout;
        let deadline = tokio::time::Instant::now() + timeout;
        let mut listening = stateless.listening.subscribe();
        stateless
            .subscriptions
            .send_if_modified(|subscribed| subscribed.remove(uri).is_some());
        let released = listening.wait_for(|state| {
            state.closed
                || !state
                    .asked
                    .resource_subscriptions
                    .iter()
                    .any(|asked| asked == uri)
        });
        within(deadline, timeout, released)
            .await?
            .map_err(|_| GuestError::Disconnected)?;
        Ok(())
    }

    async fn subscribe_request(
        &self,
        method: &'static str,
        uri: impl Into<String>,
    ) -> Result<(), GuestError> {
        let shared = &self.inner.shared;
        if let Some(stateless) = &shared.stateless {
            let uri = uri.into();
            if listening_closed(stateless) {
                return Err(GuestError::MethodNotSupported(format!(
                    "{method}: no subscription stream is open to this server"
                )));
            }
            return if method == "resources/subscribe" {
                self.subscribe_stateless(stateless, uri).await
            } else {
                self.unsubscribe_stateless(stateless, &uri).await
            };
        }
        let _: Value = self
            .request(
                method,
                &SubscribeRequestParams {
                    uri: uri.into(),
                    meta: None,
                },
            )
            .await?;
        Ok(())
    }

    pub async fn list_prompts(&self) -> Result<Vec<crate::protocol::PromptInfo>, GuestError> {
        self.cached_list::<ListPromptsResult>().await
    }

    pub async fn get_prompt(
        &self,
        name: impl Into<String>,
        arguments: Option<Map<String, Value>>,
    ) -> Result<GetPromptResult, GuestError> {
        let params = GetPromptRequestParams {
            name: name.into(),
            arguments: coerce_string_arguments(arguments)?,
            meta: None,
        };
        let prompt = self
            .request_value("prompts/get", Some(params.into_value()))
            .await?;
        Ok(serde_json::from_value(prompt)?)
    }

    pub async fn complete(&self, request: &CompleteRequest) -> Result<CompleteResult, GuestError> {
        self.request("completion/complete", request).await
    }

    pub async fn set_logging_level(&self, level: impl Into<String>) -> Result<(), GuestError> {
        let level = level
            .into()
            .parse::<crate::protocol::LogLevel>()
            .map_err(GuestError::InvalidParams)?;
        if let Some(stateless) = &self.inner.shared.stateless {
            stateless.set_log_level(level);
            return Ok(());
        }
        let _: Value = self
            .request("logging/setLevel", &SetLevelRequest { level })
            .await?;
        Ok(())
    }

    pub async fn list_tasks(&self) -> Result<ListTasksResult, GuestError> {
        let scope = self.inner.shared.extra_meta(ListTasksResult::METHOD);
        let (tasks, _) = self.paginated_list::<ListTasksResult>(&scope).await?;
        Ok(ListTasksResult {
            tasks,
            next_cursor: None,
            meta: None,
        })
    }

    pub async fn get_task(&self, task_id: impl Into<String>) -> Result<Task, GuestError> {
        self.request(
            "tasks/get",
            &GetTaskParams {
                task_id: task_id.into(),
            },
        )
        .await
    }

    pub async fn task_result(&self, task_id: impl Into<String>) -> Result<Value, GuestError> {
        self.request_value(
            "tasks/result",
            Some(serde_json::to_value(GetTaskParams {
                task_id: task_id.into(),
            })?),
        )
        .await
    }

    pub async fn cancel_task(&self, task_id: impl Into<String>) -> Result<Task, GuestError> {
        self.request(
            "tasks/cancel",
            &crate::protocol::CancelTaskParams {
                task_id: task_id.into(),
            },
        )
        .await
    }

    pub async fn disconnect(&self) -> Result<(), GuestError> {
        let _shutdown_guard = self.inner.lifecycle.shutdown_lock.lock().await;
        let Some(resources) = self.inner.lifecycle.begin_close() else {
            return Ok(());
        };

        let (response_tx, response_rx) = oneshot::channel();
        let graceful = tokio::time::timeout(GRACEFUL_DISCONNECT_TIMEOUT, async {
            tokio::time::timeout(
                COMMAND_QUEUE_TIMEOUT,
                self.inner
                    .command_tx
                    .send(RuntimeCommand::Shutdown { response_tx }),
            )
            .await
            .map_err(|_| GuestError::Timeout(COMMAND_QUEUE_TIMEOUT))?
            .map_err(|_| GuestError::Disconnected)?;
            response_rx.await.map_err(|_| GuestError::Disconnected)?
        })
        .await;

        let graceful_succeeded = matches!(graceful, Ok(Ok(())));
        let mut shutdown_error = None;
        if !graceful_succeeded {
            match &graceful {
                Ok(Err(error)) => tracing::warn!(
                    %error,
                    "graceful MCP session disconnect failed; forcing transport shutdown"
                ),
                Err(_) => tracing::warn!(
                    timeout = ?GRACEFUL_DISCONNECT_TIMEOUT,
                    "graceful MCP session disconnect timed out; forcing transport shutdown"
                ),
                Ok(Ok(())) => {}
            }
            shutdown_error = match tokio::time::timeout(
                FORCE_DISCONNECT_TIMEOUT,
                resources.transport.force_shutdown(),
            )
            .await
            {
                Ok(Ok(())) => None,
                Ok(Err(error)) => Some(error),
                Err(_) => Some(GuestError::Timeout(FORCE_DISCONNECT_TIMEOUT)),
            };
        }

        {
            let mut runtime_task = resources.task.lock().await;
            match tokio::time::timeout(RUNTIME_JOIN_TIMEOUT, &mut *runtime_task).await {
                Ok(Ok(())) => {}
                Ok(Err(error)) => {
                    shutdown_error = Some(GuestError::Protocol(format!(
                        "MCP runtime task failed during shutdown: {error}"
                    )));
                }
                Err(_) => {
                    tracing::error!(
                        timeout = ?RUNTIME_JOIN_TIMEOUT,
                        "MCP runtime task did not exit after transport shutdown; aborting it"
                    );
                    runtime_task.abort();
                    let _ = (&mut *runtime_task).await;
                }
            }
        }
        self.inner.lifecycle.finish();

        match shutdown_error {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }
}

fn coerce_string_arguments(
    arguments: Option<Map<String, Value>>,
) -> Result<Option<StringMap>, GuestError> {
    arguments
        .map(|arguments| {
            arguments
                .into_iter()
                .map(|(key, value)| match value {
                    Value::String(value) => Ok((key, value)),
                    other => Err(GuestError::InvalidParams(format!(
                        "prompt argument `{key}` must be a string, got {}",
                        value_kind(&other)
                    ))),
                })
                .collect()
        })
        .transpose()
}

fn value_kind(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod apps_tests;

#[cfg(test)]
mod host_tests;
