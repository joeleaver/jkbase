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
    /// A keeper report that isn't one, isn't signed by the keeper, or holds what it never writes.
    #[error("bad keeper report: {0}")]
    BadReport(String),
    /// What the provider holds isn't what a record says: missing, another size or hash.
    #[error("remote file {name} doesn't match its record: {why}")]
    Mismatch { name: String, why: String },
    /// The thread doing the work died: says nothing about the data.
    #[error("a worker thread failed: {0}")]
    Worker(String),
}

impl Error {
    /// Whether the copy itself is at fault: its files were read, and aren't what its record
    /// says or don't open. Anything else (the provider, this machine's disk or memory) says
    /// nothing about the copy, so must never count against it.
    pub fn is_copy_fault(&self) -> bool {
        use jkbase_seal::SealError;
        // The operating system's errors carry its number. One without is a decoder's: bytes
        // that match their hash but don't decompress, or decompress past their named size.
        let decoder = |e: &std::io::Error| {
            e.raw_os_error().is_none() && e.kind() != std::io::ErrorKind::OutOfMemory
        };
        match self {
            Self::BadRecord(_) | Self::Mismatch { .. } => true,
            Self::Seal(SealError::Auth | SealError::Malformed(_) | SealError::Range(_)) => true,
            Self::Seal(SealError::Io(e)) | Self::Io(e) => decoder(e),
            _ => false,
        }
    }
}
