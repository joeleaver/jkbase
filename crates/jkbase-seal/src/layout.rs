//! Size arithmetic and ranged reads. Chunks are fixed-size, so the sealed bytes holding any
//! plaintext range are known without fetching anything: a reader asks the provider for
//! exactly [`ChunkSpan::sealed_bytes`], then [`open_span`] verifies those chunks alone.
//! The header isn't fetched: the reader rebuilds it from the id and encoding it already
//! knows, and since it is every chunk's AAD, a mismatch fails authentication.

use crate::stream::{Encoding, HEADER_LEN, cipher, header, open_chunk};
use crate::{ObjectId, ObjectKey, Result, SealError};
use std::ops::Range;

/// Plaintext bytes per chunk.
pub const CHUNK: u64 = 64 * 1024;
/// Poly1305 tag per chunk.
pub const TAG: u64 = 16;
/// Sealed bytes per full chunk.
pub const SEALED_CHUNK: u64 = CHUNK + TAG;

/// Chunks holding `plain` bytes: at least one (an empty object is one empty last chunk), and
/// never a trailing empty chunk after full ones.
pub fn chunk_count(plain: u64) -> u64 {
    plain.div_ceil(CHUNK).max(1)
}

/// Sealed size of a `plain`-byte object, or an error for a size so large the sealed form
/// would not fit in a `u64` (only a lying caller or provider gets near it).
pub fn sealed_len(plain: u64) -> Result<u64> {
    (HEADER_LEN as u64)
        .checked_add(plain)
        .and_then(|n| n.checked_add(TAG.checked_mul(chunk_count(plain))?))
        .ok_or_else(|| SealError::Range(format!("{plain} bytes is too large to seal")))
}

/// Plaintext size of a `sealed`-byte object, or an error if no sealed object has that size
/// (a provider reporting such a size has cut or padded it).
pub fn plain_len(sealed: u64) -> Result<u64> {
    let bad = || SealError::Range(format!("{sealed} bytes is not a valid sealed size"));
    let body = sealed.checked_sub(HEADER_LEN as u64).ok_or_else(bad)?;
    let (full, rem) = (body / SEALED_CHUNK, body % SEALED_CHUNK);
    let plain = match (full, rem) {
        (0, 0) => return Err(bad()),
        (_, 0) => full * CHUNK,
        // The last chunk carries a tag, and is empty only if it is the only chunk.
        (0, r) if r >= TAG => r - TAG,
        (_, r) if r > TAG => full * CHUNK + (r - TAG),
        _ => return Err(bad()),
    };
    debug_assert_eq!(sealed_len(plain).ok(), Some(sealed));
    Ok(plain)
}

/// Which sealed bytes hold a plaintext range, and where the range sits inside them once
/// opened.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChunkSpan {
    /// Byte range of the sealed object to fetch (e.g. an HTTP `Range`, end exclusive).
    pub sealed_bytes: Range<u64>,
    /// Index of the first chunk in that range.
    pub first_chunk: u64,
    /// Plaintext bytes to skip at the start of the opened chunks.
    pub skip: u64,
    /// Plaintext bytes wanted after the skip.
    pub take: u64,
}

/// The [`ChunkSpan`] for plaintext bytes `plain` of an object whose sealed size is
/// `sealed_len`. The range must be non-empty and inside the object.
pub fn sealed_range(plain: Range<u64>, sealed_len: u64) -> Result<ChunkSpan> {
    let total = plain_len(sealed_len)?;
    if plain.start >= plain.end || plain.end > total {
        return Err(SealError::Range(format!(
            "plaintext range {}..{} outside a {total}-byte object",
            plain.start, plain.end
        )));
    }
    let first = plain.start / CHUNK;
    let last = (plain.end - 1) / CHUNK;
    let start = HEADER_LEN as u64 + first * SEALED_CHUNK;
    // The last chunk ends at the next chunk boundary or the object's end, whichever is first.
    // Near `u64::MAX` the boundary itself overflows; the object's end is then the answer.
    let end = (last + 1)
        .checked_mul(SEALED_CHUNK)
        .and_then(|n| n.checked_add(HEADER_LEN as u64))
        .map_or(sealed_len, |e| e.min(sealed_len));
    Ok(ChunkSpan {
        sealed_bytes: start..end,
        first_chunk: first,
        skip: plain.start - first * CHUNK,
        take: plain.end - plain.start,
    })
}

/// Open the chunks a [`ChunkSpan`] names (`bytes` = exactly `span.sealed_bytes` of the
/// object) and return the wanted plaintext. Every chunk is authenticated, including its
/// position and whether it is the object's last, so a provider can't serve another object's
/// chunks, another offset, or a shortened object.
pub fn open_span(
    key: &ObjectKey,
    id: &ObjectId,
    enc: Encoding,
    span: &ChunkSpan,
    sealed_len: u64,
    bytes: &[u8],
) -> Result<Vec<u8>> {
    let want = span
        .sealed_bytes
        .end
        .checked_sub(span.sealed_bytes.start)
        .ok_or_else(|| SealError::Range("span ends before it starts".into()))?;
    if bytes.len() as u64 != want {
        return Err(SealError::Range(format!(
            "got {} sealed bytes, expected {want}",
            bytes.len()
        )));
    }
    let last_chunk = chunk_count(plain_len(sealed_len)?) - 1;
    let aad = header(id, enc);
    let c = cipher(key);
    // Sized from the bytes actually handed over, never from the span's (public) claims.
    let mut out = Vec::with_capacity(bytes.len());
    for (i, sealed) in bytes.chunks(SEALED_CHUNK as usize).enumerate() {
        let index = span
            .first_chunk
            .checked_add(i as u64)
            .ok_or_else(|| SealError::Range("chunk index overflows".into()))?;
        out.extend_from_slice(&open_chunk(&c, &aad, index, index == last_chunk, sealed)?);
    }
    let (s, t) = (span.skip as usize, span.take as usize);
    if s.checked_add(t).is_none_or(|end| out.len() < end) {
        return Err(SealError::Range(
            "span shorter than the range it claims".into(),
        ));
    }
    out.truncate(s + t);
    out.drain(..s);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{DataKey, seal};

    #[test]
    fn huge_sizes_are_errors_not_overflows() {
        assert!(sealed_len(u64::MAX).is_err());
        assert!(sealed_len(u64::MAX - CHUNK).is_err());
        // A provider claiming a near-u64::MAX object: the span stays inside it.
        let sealed = u64::MAX - 1;
        let total = plain_len(sealed).unwrap();
        let span = sealed_range(total - 10..total, sealed).unwrap();
        assert_eq!(span.sealed_bytes.end, sealed);
        assert!(span.sealed_bytes.start < span.sealed_bytes.end);
    }

    #[test]
    fn plain_len_inverts_sealed_len_and_rejects_impossible_sizes() {
        for p in [0, 1, CHUNK - 1, CHUNK, CHUNK + 1, 5 * CHUNK, 5 * CHUNK + 3] {
            assert_eq!(plain_len(sealed_len(p).unwrap()).unwrap(), p);
        }
        let h = HEADER_LEN as u64;
        for bad in [
            0,
            h,
            h + TAG - 1,
            h + SEALED_CHUNK + TAG,
            h + SEALED_CHUNK + 5,
        ] {
            assert!(plain_len(bad).is_err(), "{bad} must be rejected");
        }
    }

    #[test]
    fn every_range_of_a_multi_chunk_object_reads_back() {
        let n = 3 * CHUNK as usize + 1000;
        let pt: Vec<u8> = (0..n).map(|i| (i % 253) as u8).collect();
        let id = ObjectId::random();
        let key = DataKey::generate().object_key(&id);
        let mut ct = Vec::new();
        seal(&key, &id, Encoding::None, &pt[..], &mut ct).unwrap();
        let s = ct.len() as u64;
        let c = CHUNK;
        let ranges = [
            0..1,
            0..n as u64,
            c - 1..c + 1,
            c..2 * c,
            2 * c + 5..3 * c + 999,
            n as u64 - 1..n as u64,
        ];
        for r in ranges {
            let span = sealed_range(r.clone(), s).unwrap();
            let bytes = &ct[span.sealed_bytes.start as usize..span.sealed_bytes.end as usize];
            let got = open_span(&key, &id, Encoding::None, &span, s, bytes).unwrap();
            assert_eq!(got, pt[r.start as usize..r.end as usize], "range {r:?}");
        }
        assert!(sealed_range(0..0, s).is_err());
        assert!(sealed_range(0..n as u64 + 1, s).is_err());
    }

    #[test]
    fn ranged_reads_detect_substitution_and_lies_about_size() {
        let n = 2 * CHUNK as usize + 10;
        let pt = vec![7u8; n];
        let id = ObjectId::random();
        let key = DataKey::generate().object_key(&id);
        let mut ct = Vec::new();
        seal(&key, &id, Encoding::None, &pt[..], &mut ct).unwrap();
        let s = ct.len() as u64;
        // Chunk 1 served where chunk 0 was asked for (identical plaintext, different index).
        let span0 = sealed_range(0..10, s).unwrap();
        let span1 = sealed_range(CHUNK..CHUNK + 10, s).unwrap();
        let wrong = &ct[span1.sealed_bytes.start as usize..span1.sealed_bytes.end as usize];
        assert!(open_span(&key, &id, Encoding::None, &span0, s, wrong).is_err());
        // The provider claims the object is one chunk shorter: the true last chunk is no
        // longer "last" and a middle chunk would be — both fail.
        let fake_len = sealed_len(2 * CHUNK).unwrap();
        let span = sealed_range(CHUNK..CHUNK + 10, fake_len).unwrap();
        let b = &ct[span.sealed_bytes.start as usize..span.sealed_bytes.end as usize];
        assert!(matches!(
            open_span(&key, &id, Encoding::None, &span, fake_len, b),
            Err(SealError::Auth)
        ));
        // Wrong declared encoding.
        let b0 = &ct[span0.sealed_bytes.start as usize..span0.sealed_bytes.end as usize];
        assert!(open_span(&key, &id, Encoding::Zstd, &span0, s, b0).is_err());
        assert!(open_span(&key, &id, Encoding::None, &span0, s, &b0[1..]).is_err());
    }
}
