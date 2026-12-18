use serde::Deserialize;
use serde::Serialize;
use url::Url;

use super::OAuthError;
use super::fetch::Fetcher;
use crate::auth::Challenge;

const PROTECTED_RESOURCE: &str = "/.well-known/oauth-protected-resource";
const AUTHORIZATION_SERVER: &str = "/.well-known/oauth-authorization-server";
const OPENID_CONFIGURATION: &str = "/.well-known/openid-configuration";

/// Where a resource sends clients for tokens (RFC 9728 §2).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProtectedResourceMetadata {
    pub resource: String,
    #[serde(default)]
    pub authorization_servers: Vec<String>,
    #[serde(default)]
    pub scopes_supported: Vec<String>,
}

/// An authorization server's endpoints and abilities (RFC 8414 §2).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthorizationServerMetadata {
    pub issuer: String,
    pub authorization_endpoint: String,
    pub token_endpoint: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub registration_endpoint: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub scopes_supported: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub code_challenge_methods_supported: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub token_endpoint_auth_methods_supported: Vec<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub authorization_response_iss_parameter_supported: bool,
    /// Accepts an HTTPS URL to a client metadata document as `client_id`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub client_id_metadata_document_supported: bool,
}

/// What a client needs to know before asking for authorization.
#[derive(Debug, Clone)]
pub struct Discovery {
    /// The resource indicator for authorization and token requests (RFC 8707).
    pub resource: String,
    /// The resource's metadata; `None` for servers that predate RFC 9728.
    pub resource_metadata: Option<ProtectedResourceMetadata>,
    pub server: AuthorizationServerMetadata,
    advertised: bool,
    challenge_scope: Option<String>,
    pub(crate) application_type: Option<super::ApplicationType>,
    pub(crate) http: Fetcher,
}

impl Discovery {
    /// Scopes to request: the challenge's, else what the resource supports
    /// (MCP authorization, scope selection strategy). Empty means "omit".
    pub fn scopes(&self) -> Vec<String> {
        if let Some(scope) = &self.challenge_scope {
            return scope.split_whitespace().map(str::to_owned).collect();
        }
        self.resource_metadata
            .as_ref()
            .map(|metadata| metadata.scopes_supported.clone())
            .unwrap_or_default()
    }

    /// Whether the server published authorization metadata. `false` means
    /// discovery fell back to the 2025-03-26 default endpoints, which only
    /// exist if the server actually asks for authorization.
    pub const fn advertised(&self) -> bool {
        self.advertised
    }

    /// Whether the server takes a client metadata document URL as the
    /// `client_id`, which needs no registration (MCP 2025-11-25).
    pub fn supports_client_metadata_documents(&self) -> bool {
        self.server.client_id_metadata_document_supported
    }

    /// Whether the server registers clients on request (RFC 7591).
    pub fn supports_registration(&self) -> bool {
        self.server.registration_endpoint.is_some()
    }
}

/// Find the authorization server for the MCP endpoint at `endpoint`.
///
/// `challenge` is the 401 the endpoint answered with, when there was one;
/// its `resource_metadata` is tried before the well-known locations.
pub async fn discover(
    endpoint: &str,
    challenge: Option<&Challenge>,
) -> Result<Discovery, OAuthError> {
    discover_with(Fetcher::default(), endpoint, challenge).await
}

pub(crate) async fn discover_with(
    http: Fetcher,
    endpoint: &str,
    challenge: Option<&Challenge>,
) -> Result<Discovery, OAuthError> {
    let endpoint =
        Url::parse(endpoint).map_err(|error| OAuthError::Discovery(error.to_string()))?;
    let resource_metadata = fetch_resource_metadata(&http, &endpoint, challenge).await?;

    let (issuer, resource, legacy) = match &resource_metadata {
        Some(metadata) => {
            let issuer = metadata.authorization_servers.first().ok_or_else(|| {
                OAuthError::Discovery(format!(
                    "{} names no authorization server",
                    metadata.resource
                ))
            })?;
            let issuer = Url::parse(issuer).map_err(|e| OAuthError::Discovery(e.to_string()))?;
            (issuer, metadata.resource.clone(), false)
        }
        None => (origin(&endpoint), canonical_resource(&endpoint), true),
    };

    let fetched = fetch_server_metadata(&http, &issuer).await?;
    let advertised = resource_metadata.is_some() || fetched.is_some();
    let server = match fetched {
        Some(server) => {
            if !same_issuer(&server.issuer, &issuer) {
                return Err(OAuthError::Discovery(format!(
                    "authorization server metadata at {issuer} claims issuer {}",
                    server.issuer
                )));
            }
            if !server
                .code_challenge_methods_supported
                .iter()
                .any(|method| method == "S256")
            {
                return Err(OAuthError::Discovery(format!(
                    "{} does not support PKCE (S256)",
                    server.issuer
                )));
            }
            server
        }
        None if legacy => default_endpoints(&issuer),
        None => {
            return Err(OAuthError::Discovery(format!(
                "no authorization server metadata at {issuer}"
            )));
        }
    };

    Ok(Discovery {
        resource,
        resource_metadata,
        server,
        advertised,
        challenge_scope: challenge.and_then(|challenge| challenge.scope.clone()),
        application_type: None,
        http,
    })
}

async fn fetch_resource_metadata(
    http: &Fetcher,
    endpoint: &Url,
    challenge: Option<&Challenge>,
) -> Result<Option<ProtectedResourceMetadata>, OAuthError> {
    let mut candidates = Vec::new();
    if let Some(hint) = challenge.and_then(|challenge| challenge.resource_metadata.as_deref())
        && let Ok(hint) = Url::parse(hint)
    {
        candidates.push(hint);
    }
    candidates.extend(well_known(endpoint, &[PROTECTED_RESOURCE], true));
    first_found(http, candidates).await
}

async fn fetch_server_metadata(
    http: &Fetcher,
    issuer: &Url,
) -> Result<Option<AuthorizationServerMetadata>, OAuthError> {
    let mut candidates = well_known(issuer, &[AUTHORIZATION_SERVER, OPENID_CONFIGURATION], false);
    if has_path(issuer) {
        let mut appended = issuer.clone();
        appended.set_path(&format!(
            "{}{OPENID_CONFIGURATION}",
            issuer.path().trim_end_matches('/')
        ));
        candidates.push(appended);
    }
    first_found(http, candidates).await
}

async fn first_found<T: serde::de::DeserializeOwned>(
    http: &Fetcher,
    candidates: Vec<Url>,
) -> Result<Option<T>, OAuthError> {
    for candidate in candidates {
        if let Some(metadata) = http.get_json(&candidate).await? {
            return Ok(Some(metadata));
        }
    }
    Ok(None)
}

/// Well-known URLs for `url`: inserted before the path when there is one
/// (RFC 8414 §3.1), and at the root after them when `then_root` is set.
fn well_known(url: &Url, suffixes: &[&str], then_root: bool) -> Vec<Url> {
    let mut out = Vec::new();
    let path = url.path().trim_end_matches('/');
    for suffix in suffixes {
        let mut candidate = origin(url);
        candidate.set_path(&format!("{suffix}{path}"));
        out.push(candidate);
    }
    if then_root && has_path(url) {
        for suffix in suffixes {
            let mut candidate = origin(url);
            candidate.set_path(suffix);
            out.push(candidate);
        }
    }
    out
}

fn has_path(url: &Url) -> bool {
    !url.path().trim_end_matches('/').is_empty()
}

fn origin(url: &Url) -> Url {
    let mut origin = url.clone();
    origin.set_path("/");
    origin.set_query(None);
    origin.set_fragment(None);
    origin
}

/// RFC 8707 §2: no fragment; keep the path the client speaks to.
fn canonical_resource(url: &Url) -> String {
    let mut resource = url.clone();
    resource.set_fragment(None);
    resource.to_string()
}

fn same_issuer(claimed: &str, expected: &Url) -> bool {
    claimed.trim_end_matches('/') == expected.as_str().trim_end_matches('/')
}

/// Servers from before RFC 9728 that publish no metadata: MCP 2025-03-26
/// put the endpoints at fixed paths on the server's origin.
fn default_endpoints(issuer: &Url) -> AuthorizationServerMetadata {
    let at = |path: &str| {
        let mut url = issuer.clone();
        url.set_path(path);
        url.to_string()
    };
    AuthorizationServerMetadata {
        issuer: issuer.as_str().trim_end_matches('/').to_owned(),
        authorization_endpoint: at("/authorize"),
        token_endpoint: at("/token"),
        registration_endpoint: Some(at("/register")),
        scopes_supported: Vec::new(),
        code_challenge_methods_supported: vec!["S256".to_owned()],
        token_endpoint_auth_methods_supported: Vec::new(),
        authorization_response_iss_parameter_supported: false,
        client_id_metadata_document_supported: false,
    }
}
