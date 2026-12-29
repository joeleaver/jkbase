//! Uploads of "123456789" as real programs sent them (dummy credentials, recorded on a local
//! listener): the bodies, and for the signed ones the `Authorization` their signatures start from.

use crate::sigv4::ChunkSigner;

pub(crate) const DATA: &str = "123456789";
pub(crate) const UNSIGNED: &str = "STREAMING-UNSIGNED-PAYLOAD-TRAILER";
pub(crate) const SIGNED: &str = "STREAMING-AWS4-HMAC-SHA256-PAYLOAD";
pub(crate) const SIGNED_TRAILER: &str = "STREAMING-AWS4-HMAC-SHA256-PAYLOAD-TRAILER";

/// AWS CLI 2.44, `aws s3 cp`.
pub(crate) const CLI: &str = "9\r\n\
     123456789\r\n\
     0\r\n\
     x-amz-checksum-crc64nvme:rosUhgp5mIg=\r\n\
     \r\n";
/// boto3, `upload_part` with `ChecksumAlgorithm="SHA256"`.
pub(crate) const BOTO3_SHA256: &str = "9\r\n\
     123456789\r\n\
     0\r\n\
     x-amz-checksum-sha256:FeKw08M4keuw8e9gnsQZQgwg4yDOlMZfvIwzEkSOsiU=\r\n\
     \r\n";
/// AWS SDK for JavaScript v3, a stream that yields "1234" and "56789".
pub(crate) const JS_STREAM: &str = "4\r\n\
     1234\r\n\
     5\r\n\
     56789\r\n\
     0\r\n\
     x-amz-checksum-crc32:y/Q5Jg==\r\n\
     \r\n";

pub(crate) struct Signed {
    pub(crate) body: &'static str,
    authorization: &'static str,
    date: &'static str,
}

impl Signed {
    pub(crate) fn signer(&self) -> ChunkSigner {
        ChunkSigner::seeded_by(self.authorization, self.date, "secret").unwrap()
    }
}

/// AWS SDK for Java 2.61 over plain HTTP, `putObject`.
pub(crate) const JAVA_TRAILER: Signed = Signed {
    body: "9;chunk-signature=af0b18855948e00f8d29ee0fe16ea1feacc0748e40fd7d112237f237c26097b8\r\n\
     123456789\r\n\
     0;chunk-signature=6a7fa7368b40a2eb15ae15dab3714c14e9b119ed08a37589702b3050e89a23cc\r\n\
     x-amz-checksum-crc32:y/Q5Jg==\r\n\
     x-amz-trailer-signature:a59d6bb4d5ae3dad06a3f994c29c3cbdb74fd9033a27aa4a198e7096ef22e047\r\n\
     \r\n",
    authorization: "AWS4-HMAC-SHA256 Credential=AKIAEXAMPLE/20261229/us-east-1/s3/aws4_request, \
        SignedHeaders=host, \
        Signature=3d5a7a9162245ad649e432b50be5aa6bedb2c6a148e022d5fdc08904a342175f",
    date: "20261229T214202Z",
};

/// The same with `RequestChecksumCalculation.WHEN_REQUIRED`: no checksum.
pub(crate) const JAVA: Signed = Signed {
    body: "9;chunk-signature=969766339150a5a9c550524a2949914b6a7d7c1b5c69b5b4393fe32713804c5c\r\n\
     123456789\r\n\
     0;chunk-signature=b45c9a92b8ab829395ba1333a2fda1863bf6d808aaf10ed5424ecbac6fa04aca\r\n\
     \r\n",
    authorization: "AWS4-HMAC-SHA256 Credential=AKIAEXAMPLE/20261229/us-east-1/s3/aws4_request, \
        SignedHeaders=host, \
        Signature=f390b6604c4589072eb216bac7ce0a57234f6241b455e05247aa1ec2753ad6b5",
    date: "20261229T214202Z",
};
