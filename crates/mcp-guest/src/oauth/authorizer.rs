use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use rama::telemetry::tracing;
use tokio::sync::Mutex;
use tokio::sync::OwnedMutexGuard;

use super::OAuthClient;
use super::OAuthTokens;
use crate::auth::AuthFuture;
use crate::auth::Authorizer;
use crate::auth::Challenge;
use crate::error::GuestError;

/// Refresh this long before the access token lapses.
const EXPIRY_MARGIN: Duration = Duration::from_secs(60);

/// Held while one holder renews; dropping it lets the next one in.
pub type StoreLock = Box<dyn Send>;

/// Resolves once the store is held.
pub type LockFuture<'a> = Pin<Box<dyn Future<Output = StoreLock> + Send + 'a>>;

/// Where tokens outlive one authorizer, shared with whoever else holds them.
///
/// Servers rotate refresh tokens: once anyone refreshes, every other copy of
/// the old refresh token is dead. Before refreshing, the authorizer reads the
/// store and adopts newer tokens instead of spending a stale one.
pub trait TokenStore: Send + Sync + 'static {
    /// The tokens stored now, or `None` when there are none.
    fn load(&self) -> Option<OAuthTokens>;

    /// Keep freshly refreshed tokens.
    fn save(&self, tokens: &OAuthTokens);

    /// Keep other holders from renewing until this one has saved. Holders
    /// in other processes need a lock that spans them, such as a file lock;
    /// without one, two can refresh at once and the rotation leaves one of
    /// them with a dead token.
    fn lock(&self) -> LockFuture<'_> {
        Box::pin(async { Box::new(()) as StoreLock })
    }
}

/// Bearer tokens for the HTTP transport, refreshed as they expire.
pub struct OAuthAuthorizer {
    client: Arc<OAuthClient>,
    tokens: Arc<Mutex<OAuthTokens>>,
    store: Option<Arc<dyn TokenStore>>,
}

impl OAuthAuthorizer {
    pub fn new(client: OAuthClient, tokens: OAuthTokens) -> Self {
        Self {
            client: Arc::new(client),
            tokens: Arc::new(Mutex::new(tokens)),
            store: None,
        }
    }

    /// Share tokens through `store`.
    #[must_use]
    pub fn store(mut self, store: impl TokenStore) -> Self {
        self.store = Some(Arc::new(store));
        self
    }

    /// The tokens in use now.
    pub async fn tokens(&self) -> OAuthTokens {
        self.tokens.lock().await.clone()
    }

    async fn tokens_held(&self) -> OwnedMutexGuard<OAuthTokens> {
        Arc::clone(&self.tokens).lock_owned().await
    }

    async fn renewed(
        &self,
        mut tokens: OwnedMutexGuard<OAuthTokens>,
    ) -> Result<(OwnedMutexGuard<OAuthTokens>, bool), GuestError> {
        let client = Arc::clone(&self.client);
        let store = self.store.clone();
        tokio::spawn(async move {
            let renewed = renew(&client, store.as_deref(), &mut tokens).await;
            (tokens, renewed)
        })
        .await
        .map_err(|error| GuestError::Protocol(format!("oauth token refresh stopped: {error}")))
    }
}

/// Fresh credentials in `tokens`, adopted from the store when someone else
/// already refreshed, otherwise from the authorization server.
async fn renew(
    client: &OAuthClient,
    store: Option<&dyn TokenStore>,
    tokens: &mut OAuthTokens,
) -> bool {
    let _held = match store {
        Some(store) => Some(store.lock().await),
        None => None,
    };
    if let Some(stored) = store.and_then(TokenStore::load)
        && stored.access_token != tokens.access_token
    {
        *tokens = stored;
        if !tokens.expires_within(EXPIRY_MARGIN) {
            return true;
        }
    }
    if tokens.refresh_token.is_none() {
        return false;
    }
    match client.refresh(tokens).await {
        Ok(fresh) => {
            *tokens = fresh;
            if let Some(store) = store {
                store.save(tokens);
            }
            true
        }
        Err(error) => {
            tracing::warn!(error = %error, "oauth token refresh failed");
            false
        }
    }
}

impl std::fmt::Debug for OAuthAuthorizer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OAuthAuthorizer")
            .field("client", &self.client)
            .field("store", &self.store.is_some())
            .finish_non_exhaustive()
    }
}

impl Authorizer for OAuthAuthorizer {
    fn authorization(&self) -> AuthFuture<'_, Option<String>> {
        Box::pin(async move {
            let mut tokens = self.tokens_held().await;
            if tokens.expires_within(EXPIRY_MARGIN) {
                (tokens, _) = self.renewed(tokens).await?;
            }
            Ok(Some(tokens.authorization()))
        })
    }

    fn unauthorized<'a>(
        &'a self,
        rejected: Option<&'a str>,
        challenge: &'a Challenge,
    ) -> AuthFuture<'a, bool> {
        Box::pin(async move {
            if challenge.is_insufficient_scope() {
                return Ok(false);
            }
            let tokens = self.tokens_held().await;
            if rejected != Some(tokens.authorization().as_str()) {
                return Ok(true);
            }
            Ok(self.renewed(tokens).await?.1)
        })
    }
}
