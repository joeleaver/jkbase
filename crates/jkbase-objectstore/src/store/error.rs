/// Errors surfaced by the object store. The HTTP layer maps these onto S3 error
/// codes (NoSuchBucket, NoSuchKey, BucketNotEmpty, …).
#[derive(Debug, thiserror::Error)]
pub enum ObjectError {
    #[error("no such bucket: {0}")]
    NoSuchBucket(String),
    #[error("no such key: {0}")]
    NoSuchKey(String),
    /// A create-only write whose name is taken.
    #[error("{0} already exists, and the request asked for a new object (If-None-Match: *)")]
    AlreadyExists(String),
    #[error("bucket already exists: {0}")]
    BucketAlreadyExists(String),
    #[error("bucket not empty: {0}")]
    BucketNotEmpty(String),
    #[error("invalid bucket name: {0}")]
    InvalidBucketName(String),
    #[error("invalid key: {0}")]
    InvalidKey(String),
    #[error("corrupt object metadata for {0}")]
    CorruptMeta(String),
    #[error("no such upload: {0}")]
    NoSuchUpload(String),
    #[error("invalid argument: {0}")]
    InvalidArgument(String),
    /// Slow-loris: idle-timeout per read or total upload cap exceeded.
    #[error("request timeout: {0}")]
    Timeout(String),
    /// x-amz-content-sha256 mismatch (body corrupted in transit).
    #[error("content sha256 mismatch")]
    ContentSha256Mismatch,
    /// A bucket's PUT with content, as an upload with an empty key is.
    #[error("the body is not a CreateBucketConfiguration; an object needs a key: /bucket/key")]
    NotABucketConfig,
    /// CompleteMultipartUpload listed parts out of ascending order (or repeated one).
    #[error("parts must be listed in ascending order without repeats")]
    InvalidPartOrder,
    /// A part other than the last is under S3's 5 MiB minimum.
    #[error("part {0} is smaller than the 5 MiB minimum for all but the last part")]
    EntityTooSmall(u32),
    /// `x-amz-storage-class` names a class jkbase doesn't offer.
    #[error("invalid storage class: {0}")]
    InvalidStorageClass(String),
    /// The object's bytes are in the slow tier and this store has no remote reader.
    #[error("the object is in slow storage, which is not available right now")]
    SlowTierUnavailable,
    /// A complete would put more bytes in the slow tier than the embedding server charged the
    /// request for ([`SlowAllowance`](crate::SlowAllowance)).
    #[error(
        "completing this upload would add {size} bytes to the slow tier; {allowed} were reserved"
    )]
    SlowAllowanceExceeded { size: u64, allowed: u64 },
    /// A header or a query parameter that asks for what jkbase doesn't do, where ignoring it would do harm.
    #[error("{0} is not supported on this request")]
    NotImplemented(String),
    /// A condition on a copy's source, by its header, that doesn't hold.
    #[error("the condition {0} did not hold")]
    PreconditionFailed(&'static str),
    /// Well formed, but not something S3 does.
    #[error("{0}")]
    InvalidRequest(String),
    /// Too much of it at once: to be tried again.
    #[error("{0}")]
    SlowDown(String),
    /// An `aws-chunked` upload that is malformed, incomplete or not what it says.
    #[error(transparent)]
    Chunked(#[from] crate::aws_chunked::ChunkedError),
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

/// Result alias used throughout the object store.
pub(super) type Result<T> = std::result::Result<T, ObjectError>;
