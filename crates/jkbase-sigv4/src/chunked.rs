//! Chunk signatures of a `STREAMING-AWS4-HMAC-SHA256-PAYLOAD[-TRAILER]` body. Each covers its
//! chunk and the signature before it, the first one the request's own, so chunks can't be
//! changed, dropped, reordered or taken from another request.

use super::{AWS_REQUEST, SERVICE, ct_eq, hex, hmac, parse_amz_date, sha256_hex, signing_key};

/// Where a body's chain of signatures stands. Holds a signing key: no `Debug`.
#[derive(Clone)]
pub struct ChunkSigner {
    key: [u8; 32],
    /// `<x-amz-date>\n<credential scope>`, the same in every string to sign.
    context: String,
    previous: String,
}

impl ChunkSigner {
    /// The chain that `authorization`'s signature starts. Only for a header
    /// [`verify_header`](super::verify_header) has accepted with this date and secret: nothing of
    /// it is checked again. As there, a field named twice counts as its last.
    pub fn seeded_by(authorization: &str, amz_date: &str, secret: &str) -> Option<Self> {
        let fields = authorization.strip_prefix("AWS4-HMAC-SHA256")?;
        let field = |name: &str| {
            let mut named = fields
                .split(',')
                .filter_map(|f| f.trim().strip_prefix(name));
            named.next_back()
        };
        let (_, scope) = field("Credential=")?.split_once('/')?;
        let [date, region, SERVICE, AWS_REQUEST] = scope.split('/').collect::<Vec<_>>()[..] else {
            return None;
        };
        parse_amz_date(amz_date)?;
        Some(Self {
            key: signing_key(secret, date, region),
            context: format!("{amz_date}\n{scope}"),
            previous: field("Signature=")?.to_string(),
        })
    }

    /// The signature of the next chunk, whose data hashes to `sha256` (lowercase hex).
    pub fn sign_chunk(&mut self, sha256: &str) -> String {
        self.next("PAYLOAD", &format!("{}\n{sha256}", sha256_hex(b"")))
    }

    /// The signature of the trailers, given as `name:value\n` each, names in lowercase.
    pub fn sign_trailer(&mut self, trailers: &str) -> String {
        self.next("TRAILER", &sha256_hex(trailers.as_bytes()))
    }

    /// Whether `provided` signs the next chunk.
    pub fn verify_chunk(&mut self, sha256: &str, provided: &str) -> bool {
        ct_eq(self.sign_chunk(sha256).as_bytes(), provided.as_bytes())
    }

    /// Whether `provided` signs the trailers, after the last chunk.
    pub fn verify_trailer(&mut self, trailers: &str, provided: &str) -> bool {
        ct_eq(self.sign_trailer(trailers).as_bytes(), provided.as_bytes())
    }

    fn next(&mut self, what: &str, hashes: &str) -> String {
        let to_sign = format!(
            "AWS4-HMAC-SHA256-{what}\n{}\n{}\n{hashes}",
            self.context, self.previous
        );
        self.previous = hex(&hmac(&self.key, to_sign.as_bytes()));
        self.previous.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The two worked examples of the S3 API reference ("Signature calculations: transferring
    /// payload in multiple chunks", without and with trailing headers).
    #[test]
    fn chains_match_the_aws_published_examples() {
        let signer = |seed: &str| {
            let authorization = format!(
                "AWS4-HMAC-SHA256 Credential=AKIAIOSFODNN7EXAMPLE/20130524/us-east-1/s3/aws4_request,\
                 SignedHeaders=host,Signature={seed}"
            );
            let secret = "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY";
            ChunkSigner::seeded_by(&authorization, "20130524T000000Z", secret).unwrap()
        };
        let chunks = [vec![b'a'; 65536], vec![b'a'; 1024], Vec::new()].map(|c| sha256_hex(&c));

        let mut plain = signer("4f232c4386841ef735655705268965c44a0e4690baa4adea153f7db9fa80a0a9");
        for (chunk, signature) in chunks.iter().zip([
            "ad80c730a21e5b8d04586a2213dd63b9a0e99e0e2307b0ade35a65485a288648",
            "0055627c9e194cb4542bae2aa5492e3c1575bbb81b612b7d234b86a503ef5497",
            "b6c6ea8a5354eaf15b3cb7646744f4275b71ea724fed81ceb9323e279d449df9",
        ]) {
            assert_eq!(plain.sign_chunk(chunk), signature);
        }

        let mut trailing =
            signer("106e2a8a18243abcf37539882f36619c00e2dfc72633413f02d3b74544bfeb8e");
        for (chunk, signature) in chunks.iter().zip([
            "b474d8862b1487a5145d686f57f013e54db672cee1c953b3010fb58501ef5aa2",
            "1c1344b170168f8e65b41376b44b20fe354e373826ccbbe2c1d40a8cae51e5c7",
            "2ca2aba2005185cf7159c6277faf83795951dd77a3a99e6e65d5c9f85863f992",
        ]) {
            assert!(trailing.verify_chunk(chunk, signature));
        }
        assert!(trailing.verify_trailer(
            "x-amz-checksum-crc32c:sOO8/Q==\n",
            "d81f82fc3505edab99d459891051a732e8730629a2e4a59689829ca17fe2e435"
        ));
    }
}
