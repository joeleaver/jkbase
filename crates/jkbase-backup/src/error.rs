pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Seal(#[from] jkbase_seal::SealError),
    #[error(transparent)]
    S3(#[from] jkbase_s3::Error),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    /// The provider refused the call itself (403): says nothing about what the bucket holds or
    /// how it locks, only that this key's policy lacks a permission there.
    #[error("bucket {bucket} refused {permission} to this server's key; allow it on that bucket")]
    Denied {
        bucket: String,
        permission: &'static str,
        source: jkbase_s3::Error,
    },
    /// A record or note no honest server writes, or one that doesn't parse.
    #[error("bad copy record: {0}")]
    BadRecord(String),
    /// A keeper report that isn't one, isn't signed by the keeper, or holds what it never writes.
    #[error("bad keeper report: {0}")]
    BadReport(String),
    /// What the provider holds isn't what a record says: missing, another size or hash.
    #[error("remote file {name} doesn't match its record: {why}")]
    Mismatch { name: String, why: String },
}
