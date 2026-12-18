use thiserror::Error;

pub type CoreResult<T> = Result<T, CoreError>;

#[derive(Debug, Error)]
pub enum CoreError {
    #[error("network error: {0}")]
    Network(String),

    #[error("TLS error: {0}")]
    Tls(String),

    #[error("invalid URL: {0}")]
    InvalidUrl(String),

    #[error("untrusted host: {0}")]
    UntrustedHost(String),

    #[error("HTTP {status}: {body}")]
    HttpStatus { status: u16, body: String },

    #[error("rate limited (HTTP 429, retry_after={retry_after_secs:?}): {body}")]
    RateLimited {
        retry_after_secs: Option<u64>,
        body: String,
    },

    #[error("unauthorized (HTTP 401)")]
    Unauthorized,

    #[error("account banned: {0}")]
    Banned(String),

    #[error("transient secret store error: {0}")]
    TransientSecretStore(String),

    #[error("invalid sliced response: {0}")]
    SlicedEnvelope(String),

    #[error("size limit exceeded: {actual} > {limit} bytes")]
    SizeLimitExceeded { actual: usize, limit: usize },

    #[error("crypto error: {0}")]
    Crypto(String),

    #[error("invalid base64: {0}")]
    InvalidBase64(String),

    #[error("invalid P-256 public key: {0}")]
    InvalidPublicKey(String),

    #[error("E2EE decryption failed: {0}")]
    DecryptionFailed(String),

    #[error("storage error: {0}")]
    Storage(String),

    #[error("serialization error: {0}")]
    Serialization(String),

    #[error("realtime protocol error: {0}")]
    Protocol(String),

    #[error("invalid argument: {0}")]
    InvalidArgument(String),
}

fn sanitize_reqwest_error(err: reqwest::Error) -> String {
    let sanitized_url = err.url().map(|u| {
        let mut clean = u.clone();
        clean.set_query(None);
        clean.set_fragment(None);
        let _ = clean.set_password(None);
        let _ = clean.set_username("");
        clean.to_string()
    });
    let base = err.without_url().to_string();
    match sanitized_url {
        Some(u) => format!("{base} for url ({u})"),
        None => base,
    }
}

impl From<reqwest::Error> for CoreError {
    fn from(err: reqwest::Error) -> Self {
        Self::Network(sanitize_reqwest_error(err))
    }
}

impl From<serde_json::Error> for CoreError {
    fn from(err: serde_json::Error) -> Self {
        Self::Serialization(err.to_string())
    }
}

impl From<rusqlite::Error> for CoreError {
    fn from(err: rusqlite::Error) -> Self {
        Self::Storage(err.to_string())
    }
}

impl From<url::ParseError> for CoreError {
    fn from(err: url::ParseError) -> Self {
        Self::InvalidUrl(err.to_string())
    }
}

impl From<std::io::Error> for CoreError {
    fn from(err: std::io::Error) -> Self {
        Self::Storage(err.to_string())
    }
}
