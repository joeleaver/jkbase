pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Seal(#[from] jkbase_seal::SealError),
    #[error(transparent)]
    S3(#[from] jkbase_s3::Error),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    /// A record or note no honest server writes, or one that doesn't parse.
    #[error("bad copy record: {0}")]
    BadRecord(String),
    /// What the provider holds isn't what a record says: missing, another size or hash.
    #[error("remote file {name} doesn't match its record: {why}")]
    Mismatch { name: String, why: String },
}
