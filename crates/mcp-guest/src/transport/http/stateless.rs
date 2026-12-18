use std::collections::HashMap;
use std::sync::Arc;

use mcp_wire::protocol::headers;
use mcp_wire::protocol::meta::PROTOCOL_VERSION_KEY;
use rama::http::Response;
use rama::http::StatusCode;
use rama::http::header::CONTENT_TYPE;
use rama::http::header::RETRY_AFTER;
use rama::telemetry::tracing;
use serde_json::Value;
use tokio::sync::Notify;
use tokio_stream::StreamExt;

use super::HEADER_PROTOCOL_VERSION;
use super::HttpTransportInner;
use super::MIME_APPLICATION_JSON;
use super::MIME_TEXT_EVENT_STREAM;
use super::collect_body_bytes;
use super::describe_error;
use super::format_body_suffix;
use super::header_value;
use crate::error::GuestError;
use crate::lock::lock;
use crate::protocol::JsonRpcMessage;
use crate::protocol::JsonRpcRequest;
use crate::protocol::JsonRpcResponse;
use crate::stateless::HttpLink;
use crate::stateless::annotated;
use crate::transport::RequestLifetime;

const HEADER_MISMATCH: i32 = crate::protocol::ErrorCode::HEADER_MISMATCH;

fn without_invalid_tools(result: &mut Value) {
    if let Some(tools) = result.get_mut("tools").and_then(Value::as_array_mut) {
        tools.retain(|tool| annotated(&tool["inputSchema"]).is_some());
    }
}

pub(super) fn stateless_request<'m>(
    message: &'m JsonRpcMessage,
    link: &HttpLink,
) -> Option<&'m JsonRpcRequest> {
    let (JsonRpcMessage::Request(request) | JsonRpcMessage::Notification(request)) = message else {
        return None;
    };
    let stateless = link
        .stateless()
        .unwrap_or(request.method == "server/discover");
    stateless.then_some(request)
}

fn mirrored(request: &JsonRpcRequest, arguments: Vec<(String, String)>) -> Vec<(String, String)> {
    let mut mirrored = vec![(headers::METHOD.to_owned(), request.method.clone())];
    let body = request.params.as_ref();
    if let Some(version) = body.and_then(|body| body["_meta"][PROTOCOL_VERSION_KEY].as_str()) {
        mirrored.push((HEADER_PROTOCOL_VERSION.to_owned(), version.to_owned()));
    }
    if let Some(name) = headers::name_source(&request.method, body) {
        mirrored.push((
            headers::NAME.to_owned(),
            headers::encode_value(name).into_owned(),
        ));
    }
    mirrored.extend(arguments);
    mirrored
}

pub(super) struct Exchange {
    transport: Arc<HttpTransportInner>,
    key: String,
    cancelled: Arc<Notify>,
}

impl Drop for Exchange {
    fn drop(&mut self) {
        self.transport.exchanges().remove(&self.key);
    }
}

impl HttpTransportInner {
    fn exchanges(&self) -> std::sync::MutexGuard<'_, HashMap<String, (Arc<Notify>, bool)>> {
        lock(&self.exchanges)
    }

    fn close_exchange(&self, cancellation: &JsonRpcRequest, listens_only: bool) {
        if let Some(cancelled) = cancellation
            .params
            .as_ref()
            .map(|params| &params["requestId"])
            && let Some((exchange, listen)) = self.exchanges().get(&cancelled.to_string())
            && (*listen || !listens_only)
        {
            exchange.notify_one();
        }
    }

    pub(super) fn register(self: &Arc<Self>, message: &JsonRpcMessage) -> Option<Exchange> {
        let request = stateless_request(message, &self.link)?;
        let key = request.id.as_ref()?.to_string();
        let listen = request.method == "subscriptions/listen";
        let cancelled = Arc::new(Notify::new());
        self.exchanges()
            .insert(key.clone(), (Arc::clone(&cancelled), listen));
        Some(Exchange {
            transport: Arc::clone(self),
            key,
            cancelled,
        })
    }

    pub(super) async fn send_stateless(
        &self,
        message: &JsonRpcMessage,
        request: &JsonRpcRequest,
        exchange: Option<Exchange>,
        lifetime: Option<&RequestLifetime>,
    ) -> Result<(), GuestError> {
        let (Some(id), Some(exchange)) = (&request.id, exchange) else {
            if request.method != "notifications/cancelled" {
                return Err(GuestError::MethodNotSupported(format!(
                    "{}: a stateless HTTP connection carries no client notifications",
                    request.method
                )));
            }
            self.close_exchange(request, false);
            return Ok(());
        };
        let shutdown = self.shutdown_notify.notified();
        tokio::pin!(shutdown);
        shutdown.as_mut().enable();
        self.ensure_open()?;
        tokio::select! {
            result = self.exchange(message, request, id, lifetime) => result,
            () = exchange.cancelled.notified() => Err(GuestError::Cancelled),
            () = shutdown => Err(GuestError::Disconnected),
        }
    }

    async fn exchange(
        &self,
        message: &JsonRpcMessage,
        request: &JsonRpcRequest,
        id: &Value,
        lifetime: Option<&RequestLifetime>,
    ) -> Result<(), GuestError> {
        let mirrored = mirrored(request, self.link.take_mirrored(&id.to_string()));
        let (response, _) = self.post(message, false, &mirrored, lifetime).await?;
        let status = response.status();
        let retry_after = header_value(response.headers(), RETRY_AFTER)
            .and_then(|seconds| seconds.trim().parse::<u64>().ok());
        let content_type = header_value(response.headers(), CONTENT_TYPE)
            .unwrap_or_default()
            .to_owned();
        if status == StatusCode::OK && content_type.starts_with(MIME_TEXT_EVENT_STREAM) {
            return self.follow_exchange(response, request, id, status).await;
        }
        let body = collect_body_bytes(response).await?;
        if content_type.starts_with(MIME_APPLICATION_JSON)
            && let Ok(JsonRpcMessage::Response(mut answer)) = serde_json::from_slice(&body)
        {
            if let (Some(seconds), Some(error)) = (retry_after, &mut answer.error)
                && let Some(Value::Object(data)) = &mut error.data
            {
                data.entry("retryAfter").or_insert(seconds.into());
            }
            return self.deliver_answer(request, id, answer, status).await;
        }
        Err(GuestError::Http(format!(
            "http POST {} returned {}{}",
            self.endpoint,
            status,
            format_body_suffix(
                std::str::from_utf8(&body)
                    .ok()
                    .filter(|body| !body.is_empty())
            ),
        )))
    }

    async fn follow_exchange(
        &self,
        response: Response,
        request: &JsonRpcRequest,
        id: &Value,
        status: StatusCode,
    ) -> Result<(), GuestError> {
        let mut stream = response.into_body().into_string_data_event_stream();
        while let Some(event) = stream.next().await {
            let event = event.map_err(|error| GuestError::Http(describe_error(&*error)))?;
            let Some(data) = event.into_data() else {
                continue;
            };
            if data.trim().is_empty() {
                continue;
            }
            match serde_json::from_str(&data)? {
                JsonRpcMessage::Response(answer) => {
                    return self.deliver_answer(request, id, answer, status).await;
                }
                JsonRpcMessage::Request(asked) => {
                    tracing::warn!(method = %asked.method, "dropped a stateless server's request");
                }
                JsonRpcMessage::Notification(notification)
                    if notification.method == "notifications/cancelled" =>
                {
                    self.close_exchange(&notification, true);
                    self.enqueue_message(JsonRpcMessage::Notification(notification))
                        .await?;
                }
                message => self.enqueue_message(message).await?,
            }
        }
        Err(GuestError::Http(format!(
            "http POST {} closed its stream before answering {}",
            self.endpoint, request.method
        )))
    }

    async fn deliver_answer(
        &self,
        request: &JsonRpcRequest,
        id: &Value,
        mut answer: JsonRpcResponse,
        status: StatusCode,
    ) -> Result<(), GuestError> {
        let stray = || {
            Err(GuestError::Protocol(format!(
                "the response to {} {id} is not addressed to it",
                request.method
            )))
        };
        let code = answer.error.as_ref().map(|error| error.code);
        let unaddressed = answer.id.as_ref().is_none_or(Value::is_null);
        if unaddressed {
            let refused = !status.is_success() && code.is_some_and(|code| code != HEADER_MISMATCH);
            if !refused {
                return stray();
            }
            answer.id = Some(id.clone());
        }
        if answer.id.as_ref() != Some(id) {
            return stray();
        }
        if let Some(error) = &answer.error
            && error.code == HEADER_MISMATCH
            && status != StatusCode::BAD_REQUEST
        {
            return Err(GuestError::Protocol(format!(
                "{} {id} was refused for its headers with status {status}",
                request.method
            )));
        }
        if request.method == "tools/list"
            && let Some(result) = &mut answer.result
        {
            without_invalid_tools(result);
        }
        self.enqueue_message(JsonRpcMessage::Response(answer)).await
    }
}

#[cfg(test)]
mod tests;
