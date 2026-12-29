//! The checksums S3 clients send after an upload's data.

use base64::{Engine as _, engine::general_purpose::STANDARD};
use crc::{CRC_32_ISCSI, CRC_32_ISO_HDLC, CRC_64_NVME, Crc, Table};
use sha1::Sha1;
use sha2::{Digest, Sha256};

type Fast = Table<16>;
static CRC32: Crc<u32, Fast> = Crc::<u32, Fast>::new(&CRC_32_ISO_HDLC);
static CRC32C: Crc<u32, Fast> = Crc::<u32, Fast>::new(&CRC_32_ISCSI);
static CRC64NVME: Crc<u64, Fast> = Crc::<u64, Fast>::new(&CRC_64_NVME);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Algorithm {
    Crc32,
    Crc32c,
    Crc64Nvme,
    Sha1,
    Sha256,
}

impl Algorithm {
    pub const ALL: [Self; 5] = [
        Self::Crc32,
        Self::Crc32c,
        Self::Crc64Nvme,
        Self::Sha1,
        Self::Sha256,
    ];

    /// The header, or trailer, that carries it.
    pub fn header(self) -> &'static str {
        match self {
            Self::Crc32 => "x-amz-checksum-crc32",
            Self::Crc32c => "x-amz-checksum-crc32c",
            Self::Crc64Nvme => "x-amz-checksum-crc64nvme",
            Self::Sha1 => "x-amz-checksum-sha1",
            Self::Sha256 => "x-amz-checksum-sha256",
        }
    }

    pub fn from_header(name: &str) -> Option<Self> {
        let mut all = Self::ALL.into_iter();
        all.find(|a| a.header().eq_ignore_ascii_case(name))
    }

    /// Whether `value` has the form of this checksum: base64 of the right number of bytes.
    pub(super) fn is_value(self, value: &str) -> bool {
        let size = match self {
            Self::Crc32 | Self::Crc32c => 4,
            Self::Crc64Nvme => 8,
            Self::Sha1 => 20,
            Self::Sha256 => 32,
        };
        STANDARD.decode(value).is_ok_and(|b| b.len() == size)
    }
}

/// One checksum being taken.
pub(super) enum Checksum {
    Crc32(crc::Digest<'static, u32, Fast>),
    Crc32c(crc::Digest<'static, u32, Fast>),
    Crc64Nvme(crc::Digest<'static, u64, Fast>),
    Sha1(Sha1),
    Sha256(Sha256),
}

impl Checksum {
    pub(super) fn new(algorithm: Algorithm) -> Self {
        match algorithm {
            Algorithm::Crc32 => Self::Crc32(CRC32.digest()),
            Algorithm::Crc32c => Self::Crc32c(CRC32C.digest()),
            Algorithm::Crc64Nvme => Self::Crc64Nvme(CRC64NVME.digest()),
            Algorithm::Sha1 => Self::Sha1(Sha1::new()),
            Algorithm::Sha256 => Self::Sha256(Sha256::new()),
        }
    }

    pub(super) fn update(&mut self, data: &[u8]) {
        match self {
            Self::Crc32(d) | Self::Crc32c(d) => d.update(data),
            Self::Crc64Nvme(d) => d.update(data),
            Self::Sha1(d) => d.update(data),
            Self::Sha256(d) => d.update(data),
        }
    }

    /// As S3 writes it: base64, a CRC's bytes most significant first.
    pub(super) fn finish(self) -> String {
        match self {
            Self::Crc32(d) | Self::Crc32c(d) => STANDARD.encode(d.finalize().to_be_bytes()),
            Self::Crc64Nvme(d) => STANDARD.encode(d.finalize().to_be_bytes()),
            Self::Sha1(d) => STANDARD.encode(d.finalize()),
            Self::Sha256(d) => STANDARD.encode(d.finalize()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The CRC catalogue's check values and the SHA digests of "123456789", which the AWS CLI
    /// 2.44 sends too.
    #[test]
    fn published_check_values() {
        for (algorithm, expected) in [
            (Algorithm::Crc32, "y/Q5Jg=="),         // cbf43926
            (Algorithm::Crc32c, "4waSgw=="),        // e3069283
            (Algorithm::Crc64Nvme, "rosUhgp5mIg="), // ae8b14860a799888
            (Algorithm::Sha1, "98O8HYCOBHMq32eZZczDTKeuNEE="),
            (
                Algorithm::Sha256,
                "FeKw08M4keuw8e9gnsQZQgwg4yDOlMZfvIwzEkSOsiU=",
            ),
        ] {
            let mut checksum = Checksum::new(algorithm);
            checksum.update(b"1234");
            checksum.update(b"56789");
            assert_eq!(checksum.finish(), expected, "{algorithm:?}");
            assert!(algorithm.is_value(expected));
            assert_eq!(Algorithm::from_header(algorithm.header()), Some(algorithm));
        }
    }
}
