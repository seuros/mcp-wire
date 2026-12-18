use std::time::Duration;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;

use serde::Deserialize;
use serde::Serialize;
use serde_json::json;
use url::Url;

use super::AuthorizationServerMetadata;
use super::Callback;
use super::Discovery;
use super::OAuthError;
use super::Pkce;
use super::fetch::Fetcher;
use super::fetch::Reply;
use super::fetch::invalid;

/// A client the authorization server knows.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClientCredentials {
    pub client_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_secret: Option<String>,
}

impl ClientCredentials {
    /// A public client, identified by id alone.
    pub fn public(client_id: impl Into<String>) -> Self {
        Self {
            client_id: client_id.into(),
            client_secret: None,
        }
    }
}

/// The OpenID Connect `application_type` a registration declares.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ApplicationType {
    Native,
    Web,
}

impl ApplicationType {
    /// `native` for a loopback or private-use redirect, `web` otherwise.
    pub fn of_redirect(redirect_uri: &str) -> Self {
        let Ok(redirect) = Url::parse(redirect_uri) else {
            return Self::Web;
        };
        let loopback = match redirect.host() {
            Some(url::Host::Domain(host)) => host == "localhost",
            Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
            Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
            None => false,
        };
        if loopback || !matches!(redirect.scheme(), "http" | "https") {
            Self::Native
        } else {
            Self::Web
        }
    }
}

/// What to register (RFC 7591 §2).
#[derive(Debug, Clone)]
pub struct ClientRegistration {
    pub client_name: String,
    pub redirect_uri: String,
    pub client_uri: Option<String>,
    pub scope: Option<String>,
}

impl ClientRegistration {
    pub fn new(client_name: impl Into<String>, redirect_uri: impl Into<String>) -> Self {
        Self {
            client_name: client_name.into(),
            redirect_uri: redirect_uri.into(),
            client_uri: None,
            scope: None,
        }
    }
}

/// Access and refresh tokens for one resource.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OAuthTokens {
    pub access_token: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refresh_token: Option<String>,
    /// Seconds since the Unix epoch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
}

impl OAuthTokens {
    /// The `Authorization` header value.
    pub fn authorization(&self) -> String {
        format!("Bearer {}", self.access_token)
    }

    /// Whether the access token lapses within `margin`. Tokens without an
    /// expiry never do.
    pub fn expires_within(&self, margin: Duration) -> bool {
        self.expires_at
            .is_some_and(|expires_at| expires_at <= now().saturating_add(margin.as_secs()))
    }
}

impl std::fmt::Debug for OAuthTokens {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OAuthTokens")
            .field("refresh_token", &self.refresh_token.is_some())
            .field("expires_at", &self.expires_at)
            .field("scope", &self.scope)
            .finish_non_exhaustive()
    }
}

/// A registered client of one authorization server, acting for one resource.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OAuthClient {
    pub server: AuthorizationServerMetadata,
    pub credentials: ClientCredentials,
    pub resource: String,
    #[serde(skip)]
    http: Fetcher,
}

impl Discovery {
    /// Register as `application_type`, not the type the redirect URI implies.
    #[must_use]
    pub const fn with_application_type(mut self, application_type: ApplicationType) -> Self {
        self.application_type = Some(application_type);
        self
    }

    /// Register a public client (RFC 7591) for the authorization code flow.
    pub async fn register(
        &self,
        registration: &ClientRegistration,
    ) -> Result<OAuthClient, OAuthError> {
        let endpoint = self
            .server
            .registration_endpoint
            .as_deref()
            .ok_or_else(|| {
                OAuthError::Discovery(format!(
                    "{} does not register clients; configure a client id",
                    self.server.issuer
                ))
            })?;
        let endpoint = parse(endpoint)?;
        let mut body = json!({
            "client_name": registration.client_name,
            "redirect_uris": [registration.redirect_uri],
            "grant_types": ["authorization_code", "refresh_token"],
            "response_types": ["code"],
            "token_endpoint_auth_method": "none",
            "application_type": self.application_type.unwrap_or_else(|| {
                ApplicationType::of_redirect(&registration.redirect_uri)
            }),
        });
        if let Some(client_uri) = &registration.client_uri {
            body["client_uri"] = json!(client_uri);
        }
        if let Some(scope) = &registration.scope {
            body["scope"] = json!(scope);
        }
        let reply = self.http.post_json(&endpoint, &body).await?;
        let credentials: ClientCredentials = read_success(&endpoint, &reply)?;
        Ok(self.client(credentials))
    }

    /// Use a client registered beforehand.
    pub fn client(&self, credentials: ClientCredentials) -> OAuthClient {
        OAuthClient {
            server: self.server.clone(),
            credentials,
            resource: self.resource.clone(),
            http: self.http.clone(),
        }
    }
}

#[derive(Deserialize)]
struct TokenResponse {
    access_token: String,
    #[serde(default)]
    token_type: Option<String>,
    #[serde(default)]
    expires_in: Option<u64>,
    #[serde(default)]
    refresh_token: Option<String>,
    #[serde(default)]
    scope: Option<String>,
}

#[derive(Deserialize)]
struct ErrorResponse {
    error: String,
    #[serde(default)]
    error_description: Option<String>,
}

impl OAuthClient {
    /// The page the user approves access on.
    pub fn authorization_url(
        &self,
        redirect_uri: &str,
        pkce: &Pkce,
        state: &str,
        scopes: &[String],
    ) -> Result<Url, OAuthError> {
        let mut url = parse(&self.server.authorization_endpoint)?;
        {
            let mut query = url.query_pairs_mut();
            query
                .append_pair("response_type", "code")
                .append_pair("client_id", &self.credentials.client_id)
                .append_pair("redirect_uri", redirect_uri)
                .append_pair("code_challenge", &pkce.challenge())
                .append_pair("code_challenge_method", "S256")
                .append_pair("state", state)
                .append_pair("resource", &self.resource);
            if !scopes.is_empty() {
                query.append_pair("scope", &scopes.join(" "));
            }
        }
        Ok(url)
    }

    /// Trade the code the browser brought back for tokens.
    pub async fn exchange(
        &self,
        callback: &Callback,
        redirect_uri: &str,
        pkce: &Pkce,
    ) -> Result<OAuthTokens, OAuthError> {
        self.check_issuer(callback)?;
        let tokens = self
            .token_request(&[
                ("grant_type", "authorization_code"),
                ("code", &callback.code),
                ("redirect_uri", redirect_uri),
                ("code_verifier", pkce.verifier()),
                ("resource", &self.resource),
            ])
            .await?;
        Ok(tokens.into_tokens(None))
    }

    /// New tokens from the refresh token. A server that does not rotate it
    /// leaves the old one in place.
    pub async fn refresh(&self, tokens: &OAuthTokens) -> Result<OAuthTokens, OAuthError> {
        let refresh_token =
            tokens
                .refresh_token
                .as_deref()
                .ok_or_else(|| OAuthError::Provider {
                    error: "invalid_grant".to_owned(),
                    description: Some("no refresh token".to_owned()),
                })?;
        let response = self
            .token_request(&[
                ("grant_type", "refresh_token"),
                ("refresh_token", refresh_token),
                ("resource", &self.resource),
            ])
            .await?;
        Ok(response.into_tokens(Some(tokens)))
    }

    /// RFC 9207: a server that names itself in the redirect must name itself.
    fn check_issuer(&self, callback: &Callback) -> Result<(), OAuthError> {
        match &callback.iss {
            Some(iss) if iss.trim_end_matches('/') != self.server.issuer.trim_end_matches('/') => {
                Err(OAuthError::Callback(format!(
                    "issuer {iss} does not match {}",
                    self.server.issuer
                )))
            }
            None if self.server.authorization_response_iss_parameter_supported => Err(
                OAuthError::Callback("authorization response is missing `iss`".to_owned()),
            ),
            _ => Ok(()),
        }
    }

    async fn token_request(&self, form: &[(&str, &str)]) -> Result<TokenResponse, OAuthError> {
        let endpoint = parse(&self.server.token_endpoint)?;
        let mut form = form.to_vec();
        let basic = match &self.credentials.client_secret {
            Some(secret) if self.prefers_post() => {
                form.push(("client_id", &self.credentials.client_id));
                form.push(("client_secret", secret));
                None
            }
            Some(secret) => Some((self.credentials.client_id.as_str(), secret.as_str())),
            None => {
                form.push(("client_id", &self.credentials.client_id));
                None
            }
        };
        let reply = self.http.post_form(&endpoint, &form, basic).await?;
        let response: TokenResponse = read_success(&endpoint, &reply)?;
        if let Some(token_type) = &response.token_type
            && !token_type.eq_ignore_ascii_case("bearer")
        {
            return Err(invalid(
                &endpoint,
                &format!("unsupported token type {token_type}"),
            ));
        }
        Ok(response)
    }

    fn prefers_post(&self) -> bool {
        let methods = &self.server.token_endpoint_auth_methods_supported;
        methods.iter().any(|method| method == "client_secret_post")
            && !methods.iter().any(|method| method == "client_secret_basic")
    }
}

impl TokenResponse {
    fn into_tokens(self, previous: Option<&OAuthTokens>) -> OAuthTokens {
        OAuthTokens {
            access_token: self.access_token,
            refresh_token: self
                .refresh_token
                .or_else(|| previous.and_then(|tokens| tokens.refresh_token.clone())),
            expires_at: self.expires_in.map(|seconds| now().saturating_add(seconds)),
            scope: self
                .scope
                .or_else(|| previous.and_then(|tokens| tokens.scope.clone())),
        }
    }
}

fn read_success<T: serde::de::DeserializeOwned>(url: &Url, reply: &Reply) -> Result<T, OAuthError> {
    if reply.status.is_success() {
        return serde_json::from_slice(&reply.body).map_err(|error| invalid(url, &error));
    }
    if let Ok(error) = serde_json::from_slice::<ErrorResponse>(&reply.body) {
        return Err(OAuthError::Provider {
            error: error.error,
            description: error.error_description,
        });
    }
    Err(invalid(url, &format!("status {}", reply.status)))
}

fn parse(url: &str) -> Result<Url, OAuthError> {
    Url::parse(url).map_err(|error| OAuthError::Discovery(format!("{url}: {error}")))
}

pub(crate) fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}
