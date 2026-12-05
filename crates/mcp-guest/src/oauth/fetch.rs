use std::sync::Arc;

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

/// The HTTP client behind every OAuth request.
#[derive(Clone)]
pub(crate) struct Fetcher(Arc<HttpClient>);

impl Default for Fetcher {
    fn default() -> Self {
        Self(Arc::new(EasyHttpWebClient::default().boxed()))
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
        Self(Arc::new(client))
    }

    /// GET a JSON document. Anything but a 2xx is `None`: metadata is
    /// probed at several well-known locations and most of them miss.
    pub(crate) async fn get_json<T: DeserializeOwned>(
        &self,
        url: &Url,
    ) -> Result<Option<T>, OAuthError> {
        let request = Request::builder()
            .method("GET")
            .uri(url.as_str())
            .header(ACCEPT, MIME_JSON)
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
        let request = Request::builder()
            .method("POST")
            .uri(url.as_str())
            .header(ACCEPT, MIME_JSON)
            .header(CONTENT_TYPE, MIME_JSON)
            .body(Body::from(
                serde_json::to_vec(body).map_err(|e| invalid(url, &e))?,
            ))
            .map_err(http_error)?;
        self.send(request).await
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
        let mut builder = Request::builder()
            .method("POST")
            .uri(url.as_str())
            .header(ACCEPT, MIME_JSON)
            .header(CONTENT_TYPE, MIME_FORM);
        if let Some((id, secret)) = basic {
            builder = builder.header(AUTHORIZATION, basic_authorization(id, secret));
        }
        let request = builder.body(Body::from(body)).map_err(http_error)?;
        self.send(request).await
    }

    async fn send(&self, request: Request) -> Result<Reply, OAuthError> {
        let response = self.0.serve(request).await.map_err(http_error)?;
        let status = response.status();
        let body = response
            .into_body()
            .collect()
            .await
            .map_err(http_error)?
            .to_bytes();
        Ok(Reply { status, body })
    }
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
