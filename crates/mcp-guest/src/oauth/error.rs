/// A failed OAuth step.
#[derive(Debug, thiserror::Error)]
pub enum OAuthError {
    #[error("http error: {0}")]
    Http(String),

    #[error("discovery failed: {0}")]
    Discovery(String),

    #[error("{}", provider_message(.error, .description.as_deref()))]
    Provider {
        error: String,
        description: Option<String>,
    },

    #[error("invalid response from {url}: {message}")]
    InvalidResponse { url: String, message: String },

    #[error("authorization callback: {0}")]
    Callback(String),

    #[error("{0}")]
    Io(#[from] std::io::Error),
}

fn provider_message(error: &str, description: Option<&str>) -> String {
    match description {
        Some(description) => format!("authorization server returned `{error}`: {description}"),
        None => format!("authorization server returned `{error}`"),
    }
}
