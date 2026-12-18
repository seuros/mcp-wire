use std::sync::Arc;
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use rama::Service;
use rama::bytes::Bytes;
use rama::http::Body;
use rama::http::Request;
use rama::http::StatusCode;
use rama::http::body::util::BodyExt;
use rama::http::client::EasyHttpWebClient;
use rama::http::header::ACCEPT;
use rama::http::header::AUTHORIZATION;
use rama::http::header::CONTENT_TYPE;
use serde::de::DeserializeOwned;
use url::Url;
use url::form_urlencoded;

use super::OAuthError;
use crate::transport::http::HttpClient;
use crate::transport::http::describe_error;

const MIME_JSON: &str = "application/json";
const MIME_FORM: &str = "application/x-www-form-urlencoded";

const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// The HTTP client behind every OAuth request.
#[derive(Clone)]
pub(crate) struct Fetcher {
    client: Arc<HttpClient>,
    timeout: Duration,
}

impl Default for Fetcher {
    fn default() -> Self {
        Self {
            client: Arc::new(EasyHttpWebClient::default().boxed()),
            timeout: REQUEST_TIMEOUT,
        }
    }
}

impl std::fmt::Debug for Fetcher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Fetcher")
    }
}

pub(crate) struct Reply {
    pub status: StatusCode,
    pub body: Bytes,
}

impl Fetcher {
    #[cfg(test)]
    pub(crate) fn with_client(client: HttpClient) -> Self {
        Self {
            client: Arc::new(client),
            timeout: REQUEST_TIMEOUT,
        }
    }

    #[cfg(test)]
    pub(crate) const fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// GET a JSON document. Anything but a 2xx is `None`: metadata is
    /// probed at several well-known locations and most of them miss.
    pub(crate) async fn get_json<T: DeserializeOwned>(
        &self,
        url: &Url,
    ) -> Result<Option<T>, OAuthError> {
        let request = json_request("GET", url)
            .body(Body::empty())
            .map_err(http_error)?;
        let reply = self.send(request).await?;
        if !reply.status.is_success() {
            return Ok(None);
        }
        serde_json::from_slice(&reply.body)
            .map(Some)
            .map_err(|error| invalid(url, &error))
    }

    pub(crate) async fn post_json(
        &self,
        url: &Url,
        body: &serde_json::Value,
    ) -> Result<Reply, OAuthError> {
        let body = serde_json::to_vec(body).map_err(|e| invalid(url, &e))?;
        self.post(url, MIME_JSON, None, body).await
    }

    pub(crate) async fn post_form(
        &self,
        url: &Url,
        form: &[(&str, &str)],
        basic: Option<(&str, &str)>,
    ) -> Result<Reply, OAuthError> {
        let body = form_urlencoded::Serializer::new(String::new())
            .extend_pairs(form)
            .finish();
        let basic = basic.map(|(id, secret)| basic_authorization(id, secret));
        self.post(url, MIME_FORM, basic, body).await
    }

    async fn post(
        &self,
        url: &Url,
        content_type: &str,
        authorization: Option<String>,
        body: impl Into<Body>,
    ) -> Result<Reply, OAuthError> {
        let mut builder = json_request("POST", url).header(CONTENT_TYPE, content_type);
        if let Some(authorization) = authorization {
            builder = builder.header(AUTHORIZATION, authorization);
        }
        let request = builder.body(body.into()).map_err(http_error)?;
        self.send(request).await
    }

    async fn send(&self, request: Request) -> Result<Reply, OAuthError> {
        let exchange = async {
            let response = self.client.serve(request).await.map_err(http_error)?;
            let status = response.status();
            let body = response
                .into_body()
                .collect()
                .await
                .map_err(http_error)?
                .to_bytes();
            Ok(Reply { status, body })
        };
        tokio::time::timeout(self.timeout, exchange)
            .await
            .map_err(|_| OAuthError::Http(format!("no answer within {:?}", self.timeout)))?
    }
}

fn json_request(method: &str, url: &Url) -> rama::http::request::Builder {
    Request::builder()
        .method(method)
        .uri(url.as_str())
        .header(ACCEPT, MIME_JSON)
}

/// RFC 6749 §2.3.1: both halves are form-encoded before joining.
fn basic_authorization(id: &str, secret: &str) -> String {
    let encode =
        |value: &str| form_urlencoded::byte_serialize(value.as_bytes()).collect::<String>();
    let credentials = format!("{}:{}", encode(id), encode(secret));
    format!("Basic {}", STANDARD.encode(credentials))
}

pub(crate) fn invalid(url: &Url, error: &dyn std::fmt::Display) -> OAuthError {
    OAuthError::InvalidResponse {
        url: url.to_string(),
        message: error.to_string(),
    }
}

fn http_error(error: impl std::error::Error + 'static) -> OAuthError {
    OAuthError::Http(describe_error(&error))
}
