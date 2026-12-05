use std::time::Duration;

use rama::telemetry::tracing;
use tokio::sync::Mutex;

use super::OAuthClient;
use super::OAuthTokens;
use crate::auth::AuthFuture;
use crate::auth::Authorizer;
use crate::auth::Challenge;

/// Refresh this long before the access token lapses.
const EXPIRY_MARGIN: Duration = Duration::from_secs(60);

type RefreshHook = Box<dyn Fn(&OAuthTokens) + Send + Sync>;

/// Bearer tokens for the HTTP transport, refreshed as they expire.
pub struct OAuthAuthorizer {
    client: OAuthClient,
    tokens: Mutex<OAuthTokens>,
    on_refresh: Option<RefreshHook>,
}

impl OAuthAuthorizer {
    pub fn new(client: OAuthClient, tokens: OAuthTokens) -> Self {
        Self {
            client,
            tokens: Mutex::new(tokens),
            on_refresh: None,
        }
    }

    /// Called with every refreshed set of tokens, to persist them.
    #[must_use]
    pub fn on_refresh(mut self, hook: impl Fn(&OAuthTokens) + Send + Sync + 'static) -> Self {
        self.on_refresh = Some(Box::new(hook));
        self
    }

    /// The tokens in use now.
    pub async fn tokens(&self) -> OAuthTokens {
        self.tokens.lock().await.clone()
    }

    async fn refresh(&self, tokens: &mut OAuthTokens) -> bool {
        if tokens.refresh_token.is_none() {
            return false;
        }
        match self.client.refresh(tokens).await {
            Ok(fresh) => {
                *tokens = fresh;
                if let Some(hook) = &self.on_refresh {
                    hook(tokens);
                }
                true
            }
            Err(error) => {
                tracing::warn!(error = %error, "oauth token refresh failed");
                false
            }
        }
    }
}

impl std::fmt::Debug for OAuthAuthorizer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OAuthAuthorizer")
            .field("client", &self.client)
            .finish_non_exhaustive()
    }
}

impl Authorizer for OAuthAuthorizer {
    fn authorization(&self) -> AuthFuture<'_, Option<String>> {
        Box::pin(async move {
            let mut tokens = self.tokens.lock().await;
            if tokens.expires_within(EXPIRY_MARGIN) {
                self.refresh(&mut tokens).await;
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
            let mut tokens = self.tokens.lock().await;
            if rejected != Some(tokens.authorization().as_str()) {
                return Ok(true);
            }
            Ok(self.refresh(&mut tokens).await)
        })
    }
}
