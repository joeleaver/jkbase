use reqwest::StatusCode;

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("s3 config: {0}")]
    Config(String),
    #[error("s3 transport: {0}")]
    Http(#[source] reqwest::Error),
    /// An upload of which nothing moved for two minutes.
    #[error("s3 transport: the upload stalled")]
    Stalled,
    #[error(transparent)]
    Io(#[from] std::io::Error),
    /// The provider answered with an error status. `code` is S3's error code (`AccessDenied`,
    /// `NoSuchKey`, `SlowDown`, …) when the body carried one.
    #[error("s3 {status}: {code} {message}")]
    Api {
        status: StatusCode,
        code: String,
        message: String,
    },
    /// The provider answered 2xx but not in the shape we require (e.g. no version id, which
    /// means the bucket isn't versioned and nothing it holds can be named exactly).
    #[error("s3 protocol: {0}")]
    Protocol(String),
}

impl Error {
    pub(crate) fn api(status: StatusCode, body: &str) -> Self {
        let code = crate::xml::first_text(body, "Code").unwrap_or_default();
        let mut message = crate::xml::first_text(body, "Message").unwrap_or_default();
        // At a character boundary: a provider's message is arbitrary UTF-8.
        if let Some((cut, _)) = message.char_indices().nth(300) {
            message.truncate(cut);
        }
        Self::Api {
            status,
            code,
            message,
        }
    }

    /// The S3 error code, if the provider sent one.
    pub fn code(&self) -> Option<&str> {
        match self {
            Self::Api { code, .. } if !code.is_empty() => Some(code),
            _ => None,
        }
    }

    pub fn status(&self) -> Option<StatusCode> {
        match self {
            Self::Api { status, .. } => Some(*status),
            _ => None,
        }
    }

    /// Worth retrying unchanged: throttling, provider-side errors, dropped connections.
    /// Access denials are not retried here — after a policy change OVH flickers for minutes,
    /// and that is the caller's to ride out (or to alert on), not a tight loop's.
    pub fn is_retryable(&self) -> bool {
        match self {
            Self::Stalled => true,
            Self::Http(e) => e.is_connect() || e.is_timeout() || e.is_request() || e.is_body(),
            Self::Api { status, code, .. } => {
                // 501 is OVH's "not implemented" (bucket policies): permanent, not transient.
                (status.is_server_error() && *status != StatusCode::NOT_IMPLEMENTED)
                    || *status == StatusCode::TOO_MANY_REQUESTS
                    || matches!(
                        code.as_str(),
                        "SlowDown" | "RequestTimeout" | "InternalError"
                    )
            }
            _ => false,
        }
    }
}
