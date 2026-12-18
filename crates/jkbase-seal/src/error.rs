//! The one error type. Authentication failures are deliberately a single variant with no
//! detail: a caller must treat "wrong key", "tampered" and "truncated" the same way (try the
//! other copy, alert), and the error must never tempt anyone to use partial plaintext.
//!
//! **Reading a copy:** only [`SealError::Io`] is worth retrying as-is. `Auth`, `Malformed` and
//! `Range` all mean *this copy, as served, is unusable*: discard any output, try another copy,
//! and alert. (A stream cut inside its own 24-byte header, or with a changed version byte,
//! is `Malformed`; one cut anywhere after that is `Auth`.)

pub type Result<T> = std::result::Result<T, SealError>;

#[derive(Debug, thiserror::Error)]
pub enum SealError {
    /// A chunk, wrapped key or envelope failed authentication: wrong key, wrong object id,
    /// tampered, reordered or cut short. Nothing decrypted so far may be used.
    #[error("authentication failed: wrong key, or the data was altered or cut short")]
    Auth,
    /// The bytes are not in a format (or version) this crate writes.
    #[error("malformed sealed data: {0}")]
    Malformed(String),
    /// A plaintext or sealed range outside the object, or a size no sealed object can have.
    #[error("bad range or size: {0}")]
    Range(String),
    /// A key file whose permissions or owner would let someone other than us read it.
    #[error("unsafe key file {path}: {why}")]
    UnsafeKeyFile { path: String, why: String },
    /// Reading the source or writing the output failed (not a verdict on the data).
    #[error(transparent)]
    Io(#[from] std::io::Error),
}
