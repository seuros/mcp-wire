use std::net::Ipv4Addr;
use std::net::SocketAddr;

use tokio::io::AsyncReadExt;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpListener;
use tokio::net::TcpStream;
use url::form_urlencoded;

use super::OAuthError;

const CALLBACK_PATH: &str = "/callback";
const MAX_REQUEST_HEAD: usize = 16 * 1024;

/// What the authorization server sent back through the browser.
#[derive(Clone, PartialEq, Eq)]
pub struct Callback {
    pub code: String,
    /// The issuer, when the server identifies itself (RFC 9207).
    pub iss: Option<String>,
}

impl Callback {
    /// Read the redirect the browser landed on, for when nothing listens at
    /// the redirect URI and the user brings the address back by hand. Only
    /// the query matters; `state` must be the one sent.
    pub fn from_redirect(redirect: &str, state: &str) -> Result<Self, OAuthError> {
        let url = url::Url::parse(redirect.trim())
            .map_err(|error| OAuthError::Callback(format!("not a redirect URL: {error}")))?;
        read_callback(url.query().unwrap_or_default(), state)
    }
}

impl std::fmt::Debug for Callback {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Callback")
            .field("iss", &self.iss)
            .finish_non_exhaustive()
    }
}

/// A one-shot redirect target on the loopback interface (RFC 8252 §7.3).
#[derive(Debug)]
pub struct LoopbackListener {
    listener: TcpListener,
    redirect_uri: String,
    path: String,
}

impl LoopbackListener {
    /// Listen on `127.0.0.1:port`; port 0 picks a free one.
    pub async fn bind(port: u16) -> Result<Self, OAuthError> {
        let listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, port))).await?;
        let port = listener.local_addr()?.port();
        Ok(Self {
            listener,
            redirect_uri: format!("http://127.0.0.1:{port}{CALLBACK_PATH}"),
            path: CALLBACK_PATH.to_owned(),
        })
    }

    /// Advertise `redirect_uri` instead, for a proxy or tunnel that forwards
    /// to this listener. Callbacks are expected on its path.
    #[must_use]
    pub fn redirect_to(mut self, redirect_uri: &url::Url) -> Self {
        self.path = redirect_uri.path().to_owned();
        self.redirect_uri = redirect_uri.to_string();
        self
    }

    /// The `redirect_uri` to register and authorize with.
    pub fn redirect_uri(&self) -> &str {
        &self.redirect_uri
    }

    /// Wait for the redirect carrying `state`. Requests for other paths are
    /// answered 404 and ignored; a wrong `state` or an error ends the wait.
    pub async fn accept(&self, state: &str) -> Result<Callback, OAuthError> {
        loop {
            let (mut stream, _) = self.listener.accept().await?;
            let Some(target) = read_target(&mut stream).await? else {
                respond(&mut stream, "400 Bad Request", "Malformed request.").await;
                continue;
            };
            let (path, query) = target.split_once('?').unwrap_or((target.as_str(), ""));
            if path != self.path {
                respond(&mut stream, "404 Not Found", "Not found.").await;
                continue;
            }
            let outcome = read_callback(query, state);
            let page = match &outcome {
                Ok(_) => "Authorization complete. You can close this tab.",
                Err(_) => "Authorization failed. Return to the terminal for details.",
            };
            respond(&mut stream, "200 OK", page).await;
            return outcome;
        }
    }
}

fn read_callback(query: &str, state: &str) -> Result<Callback, OAuthError> {
    let mut code = None;
    let mut returned_state = None;
    let mut iss = None;
    let mut error = None;
    let mut error_description = None;
    for (name, value) in form_urlencoded::parse(query.as_bytes()) {
        let slot = match name.as_ref() {
            "code" => &mut code,
            "state" => &mut returned_state,
            "iss" => &mut iss,
            "error" => &mut error,
            "error_description" => &mut error_description,
            _ => continue,
        };
        slot.get_or_insert_with(|| value.into_owned());
    }
    if returned_state.as_deref() != Some(state) {
        return Err(OAuthError::Callback("state does not match".to_owned()));
    }
    if let Some(error) = error {
        return Err(OAuthError::Provider {
            error,
            description: error_description,
        });
    }
    let code = code.ok_or_else(|| OAuthError::Callback("no authorization code".to_owned()))?;
    Ok(Callback { code, iss })
}

/// The request target of a `GET`, or `None` when it is not one.
async fn read_target(stream: &mut TcpStream) -> Result<Option<String>, OAuthError> {
    let mut head = Vec::with_capacity(1024);
    let mut buffer = [0_u8; 1024];
    while !head.windows(4).any(|window| window == b"\r\n\r\n") {
        let read = stream.read(&mut buffer).await?;
        if read == 0 || head.len() + read > MAX_REQUEST_HEAD {
            return Ok(None);
        }
        head.extend_from_slice(&buffer[..read]);
    }
    let head = String::from_utf8_lossy(&head);
    let mut request_line = head.lines().next().unwrap_or_default().split_whitespace();
    Ok(match (request_line.next(), request_line.next()) {
        (Some("GET"), Some(target)) => Some(target.to_owned()),
        _ => None,
    })
}

async fn respond(stream: &mut TcpStream, status: &str, message: &str) {
    let body = format!(
        "<!doctype html><meta charset=utf-8><title>MCP authorization</title><p>{message}</p>"
    );
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(response.as_bytes()).await;
    let _ = stream.shutdown().await;
}
