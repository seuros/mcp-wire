#![doc = include_str!("../README.md")]

pub mod auth;
mod backoff;
pub mod connect;
pub mod error;
pub mod handler;
mod lock;
#[cfg(feature = "oauth")]
pub mod oauth;
pub mod protocol;
pub mod runtime;
pub mod session;
mod stateless;
pub mod transport;

#[cfg(feature = "http")]
pub use auth::Authorizer;
pub use auth::Challenge;
#[cfg(feature = "http")]
pub use connect::HttpBuilder;
#[cfg(feature = "stdio")]
pub use connect::StdioBuilder;
#[cfg(feature = "http")]
pub use connect::http;
#[cfg(feature = "stdio")]
pub use connect::stdio;
pub use error::GuestError;
pub use handler::ClientHandler;
pub use handler::ClientHandlerFuture;
pub use handler::ClientHandlerResultFuture;
pub use handler::NoopClientHandler;
pub use protocol::*;
pub use session::McpSession;
pub use session::WeakMcpSession;
