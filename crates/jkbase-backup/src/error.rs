pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Seal(#[from] jkbase_seal::SealError),
    #[error(transparent)]
    S3(#[from] jkbase_s3::Error),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    /// The caller's own source stream failed, or wasn't as long as stated, while it was sealed:
    /// nothing was uploaded, and neither the provider nor the work dir is to blame.
    #[error("reading the source: {0}")]
    Source(std::io::Error),
    /// The caller's file isn't the one it said it was, by its SHA-256: nothing was uploaded.
    #[error("{0} no longer holds the bytes it was written with")]
    Altered(String),
    /// The provider refused the call itself (403): says nothing about what the bucket holds or
    /// how it locks, only that this key's policy lacks a permission there.
    #[error("bucket {bucket} refused {permission} to this server's key; allow it on that bucket")]
    Denied {
        bucket: String,
        permission: &'static str,
        source: jkbase_s3::Error,
    },
    /// A copy of the control store opens to more than the caller has room for. Nothing says how
    /// large it is before that.
    #[error("it opens to more than {max} bytes")]
    TooLarge { max: u64 },
    /// A record or note no honest server writes, or one that doesn't parse.
    #[error("bad copy record: {0}")]
    BadRecord(String),
    /// What the provider holds isn't what a record says: missing, another size or hash.
    #[error("remote file {name} doesn't match its record: {why}")]
    Mismatch { name: String, why: String },
}
