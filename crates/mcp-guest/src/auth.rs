//! Authorization for remote servers: the challenge a server answers a
//! request with, and the hook a transport asks for credentials.

use std::fmt;

/// A server's `WWW-Authenticate: Bearer` challenge (RFC 6750 §3, RFC 9728 §5.1).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Challenge {
    /// Where the protected resource metadata lives.
    pub resource_metadata: Option<String>,
    /// Scopes the server wants for this resource.
    pub scope: Option<String>,
    /// Error code, such as `invalid_token` or `insufficient_scope`.
    pub error: Option<String>,
    /// Human readable error.
    pub error_description: Option<String>,
}

impl Challenge {
    /// Read the Bearer challenge out of a `WWW-Authenticate` value. Other
    /// schemes are skipped; a value with no Bearer challenge reads as empty.
    pub fn parse(header: &str) -> Self {
        let mut challenge = Self::default();
        let mut in_bearer = false;
        for (scheme, params) in split_challenges(header) {
            in_bearer = scheme.map_or(in_bearer, |scheme| scheme.eq_ignore_ascii_case("bearer"));
            if !in_bearer {
                continue;
            }
            for (name, value) in params {
                let slot = match name.to_ascii_lowercase().as_str() {
                    "resource_metadata" => &mut challenge.resource_metadata,
                    "scope" => &mut challenge.scope,
                    "error" => &mut challenge.error,
                    "error_description" => &mut challenge.error_description,
                    _ => continue,
                };
                slot.get_or_insert(value);
            }
        }
        challenge
    }

    /// The token lacks a scope: refreshing it will not help.
    pub fn is_insufficient_scope(&self) -> bool {
        self.error.as_deref() == Some("insufficient_scope")
    }

    /// The scopes the server asked for, split on spaces.
    pub fn scopes(&self) -> Vec<String> {
        self.scope
            .as_deref()
            .map(|scope| scope.split_whitespace().map(str::to_owned).collect())
            .unwrap_or_default()
    }
}

impl fmt::Display for Challenge {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match (&self.error, &self.error_description) {
            (Some(error), Some(description)) => write!(f, "{error}: {description}"),
            (Some(error), None) => f.write_str(error),
            (None, Some(description)) => f.write_str(description),
            (None, None) => f.write_str("authorization required"),
        }
    }
}

/// An auth scheme, `None` for parameters before any, and its parameters.
type Segment<'a> = (Option<&'a str>, Vec<(&'a str, String)>);

/// Splits `Bearer a="1", b=2, Basic realm="x"` into a scheme followed by
/// its parameters. A segment with no scheme continues the previous one.
fn split_challenges(header: &str) -> Vec<Segment<'_>> {
    let mut out: Vec<Segment<'_>> = Vec::new();
    let mut rest = header.trim();
    while !rest.is_empty() {
        rest = rest.trim_start_matches([',', ' ', '\t']);
        if rest.is_empty() {
            break;
        }
        let token_end = rest
            .find(|c: char| c == '=' || c == ',' || c.is_whitespace())
            .unwrap_or(rest.len());
        let token = &rest[..token_end];
        let after = rest[token_end..].trim_start();
        if let Some(value_part) = after.strip_prefix('=')
            && !value_part.starts_with('=')
        {
            let (value, remaining) = read_value(value_part.trim_start());
            if out.is_empty() {
                out.push((None, Vec::new()));
            }
            if let Some((_, params)) = out.last_mut() {
                params.push((token, value));
            }
            rest = remaining;
        } else {
            out.push((Some(token), Vec::new()));
            rest = after.trim_start_matches('=');
        }
    }
    out
}

fn read_value(input: &str) -> (String, &str) {
    if let Some(quoted) = input.strip_prefix('"') {
        let mut value = String::new();
        let mut chars = quoted.char_indices();
        while let Some((index, c)) = chars.next() {
            match c {
                '\\' => {
                    if let Some((_, escaped)) = chars.next() {
                        value.push(escaped);
                    }
                }
                '"' => return (value, &quoted[index + 1..]),
                _ => value.push(c),
            }
        }
        (value, "")
    } else {
        let end = input.find(',').unwrap_or(input.len());
        (input[..end].trim().to_owned(), &input[end..])
    }
}

#[cfg(feature = "http")]
pub use authorizer::{AuthFuture, Authorizer};

#[cfg(feature = "http")]
mod authorizer {
    use std::future::Future;
    use std::pin::Pin;

    use super::Challenge;
    use crate::error::GuestError;

    /// Future returned by [`Authorizer`] methods.
    pub type AuthFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T, GuestError>> + Send + 'a>>;

    /// Supplies credentials to the HTTP transport.
    ///
    /// The transport asks for an `Authorization` value before every request.
    /// When the server answers 401 it reports the value it sent and the
    /// challenge; returning `true` means fresh credentials are ready and the
    /// request is replayed once.
    pub trait Authorizer: Send + Sync + 'static {
        /// `Authorization` header value for the next request, if any.
        fn authorization(&self) -> AuthFuture<'_, Option<String>>;

        /// The server refused `rejected` with `challenge`.
        fn unauthorized<'a>(
            &'a self,
            rejected: Option<&'a str>,
            challenge: &'a Challenge,
        ) -> AuthFuture<'a, bool>;
    }
}

#[cfg(test)]
mod tests;
