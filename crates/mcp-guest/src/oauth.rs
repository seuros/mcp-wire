//! OAuth 2.1 for remote MCP servers (MCP authorization, 2025-11-25).
//!
//! The pieces, in the order a login uses them:
//!
//! 1. [`discover`] finds the authorization server through the resource's
//!    metadata (RFC 9728) and reads the server's own metadata (RFC 8414).
//! 2. [`Discovery::register`] registers a public client (RFC 7591), or
//!    [`Discovery::client`] uses one registered beforehand.
//! 3. [`LoopbackListener`] waits for the browser redirect while the user
//!    approves [`OAuthClient::authorization_url`] (PKCE, RFC 7636).
//! 4. [`OAuthClient::exchange`] trades the code for [`OAuthTokens`].
//! 5. [`OAuthAuthorizer`] hands them to the HTTP transport and refreshes
//!    them when they expire or the server refuses them.
//!
//! Opening the browser and storing tokens are the application's business.

mod authorizer;
mod client;
mod discovery;
mod error;
mod fetch;
mod loopback;
mod pkce;

pub use authorizer::LockFuture;
pub use authorizer::OAuthAuthorizer;
pub use authorizer::StoreLock;
pub use authorizer::TokenStore;
pub use client::ApplicationType;
pub use client::ClientCredentials;
pub use client::ClientRegistration;
pub use client::OAuthClient;
pub use client::OAuthTokens;
pub use discovery::AuthorizationServerMetadata;
pub use discovery::Discovery;
pub use discovery::ProtectedResourceMetadata;
pub use discovery::discover;
pub use error::OAuthError;
pub use loopback::Callback;
pub use loopback::LoopbackListener;
pub use pkce::Pkce;
pub use pkce::random_state;

#[cfg(test)]
mod tests;
