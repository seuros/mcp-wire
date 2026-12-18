use serde_json::Value;
use tokio::sync::Mutex;
use tokio::sync::mpsc;

use super::TransportFuture;
use crate::error::GuestError;
use crate::protocol::JsonRpcMessage;
use crate::protocol::JsonRpcResponse;

pub(crate) struct Inbox {
    tx: mpsc::UnboundedSender<JsonRpcMessage>,
    rx: Mutex<mpsc::UnboundedReceiver<JsonRpcMessage>>,
}

impl Inbox {
    pub fn new() -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        Self {
            tx,
            rx: Mutex::new(rx),
        }
    }

    pub fn sender(&self) -> mpsc::UnboundedSender<JsonRpcMessage> {
        self.tx.clone()
    }

    pub fn push(&self, message: JsonRpcMessage) {
        let _ = self.tx.send(message);
    }

    pub fn answer(&self, id: Value, result: Value) {
        self.push(JsonRpcMessage::Response(JsonRpcResponse::success(
            id, result,
        )));
    }

    pub fn recv(&self) -> TransportFuture<'_, JsonRpcMessage> {
        Box::pin(async move {
            self.rx
                .lock()
                .await
                .recv()
                .await
                .ok_or(GuestError::Disconnected)
        })
    }
}

pub(crate) fn closed<'a>() -> TransportFuture<'a, ()> {
    Box::pin(std::future::ready(Ok(())))
}

#[cfg(feature = "http")]
pub(crate) fn numbered_token(
    token: &std::sync::atomic::AtomicUsize,
) -> crate::auth::AuthFuture<'static, Option<String>> {
    let token = token.load(std::sync::atomic::Ordering::SeqCst);
    Box::pin(async move { Ok(Some(format!("Bearer token-{token}"))) })
}

pub(crate) fn reencode<T: serde::Serialize, U: serde::de::DeserializeOwned>(
    value: &T,
) -> Result<U, GuestError> {
    Ok(serde_json::from_slice(&serde_json::to_vec(value)?)?)
}

pub(crate) fn responses(sent: &[JsonRpcMessage]) -> Vec<JsonRpcResponse> {
    sent.iter()
        .filter_map(|message| match message {
            JsonRpcMessage::Response(response) => Some(response.clone()),
            _ => None,
        })
        .collect()
}
