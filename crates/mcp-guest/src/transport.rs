use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use tokio::time::Instant;

use crate::error::GuestError;
use crate::protocol::JsonRpcMessage;
use crate::protocol::JsonRpcRequest;

pub type TransportFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T, GuestError>> + Send + 'a>>;

#[derive(Default)]
pub struct RequestLifetime {
    abandoned: AtomicBool,
    limit: Option<(Instant, Duration)>,
}

impl RequestLifetime {
    pub(crate) fn until(deadline: Instant, timeout: Duration) -> Self {
        Self {
            limit: Some((deadline, timeout)),
            ..Self::default()
        }
    }

    pub(crate) fn abandon(&self) {
        self.abandoned.store(true, Ordering::Release);
    }

    pub fn check(&self) -> Result<(), GuestError> {
        if self.abandoned.load(Ordering::Acquire) {
            return Err(GuestError::Cancelled);
        }
        if let Some((deadline, timeout)) = self.limit
            && Instant::now() >= deadline
        {
            return Err(GuestError::Timeout(timeout));
        }
        Ok(())
    }
}

pub trait MessageTransport: Send + Sync + 'static {
    fn send<'a>(&'a self, message: JsonRpcMessage) -> TransportFuture<'a, ()>;
    fn send_request<'a>(
        &'a self,
        request: JsonRpcRequest,
        _lifetime: &'a RequestLifetime,
    ) -> TransportFuture<'a, ()> {
        self.send(JsonRpcMessage::Request(request))
    }
    fn recv<'a>(&'a self) -> TransportFuture<'a, JsonRpcMessage>;
    fn shutdown<'a>(&'a self) -> TransportFuture<'a, ()>;

    /// Stop the transport without depending on the normal request path.
    ///
    /// Implementations with external processes should override this to kill
    /// and reap them even when a normal write or graceful shutdown is wedged.
    fn force_shutdown<'a>(&'a self) -> TransportFuture<'a, ()> {
        self.shutdown()
    }
}

#[cfg(test)]
pub(crate) mod test_support;

#[cfg(feature = "stdio")]
pub mod stdio;

#[cfg(feature = "stdio")]
pub use stdio::StdioTransport;

#[cfg(feature = "http")]
pub mod http;

#[cfg(feature = "http")]
pub use http::HttpTransport;
