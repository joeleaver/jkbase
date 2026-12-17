//! Whole-object sealing and opening, streaming in constant memory (two chunks), so a
//! multi-GiB database tar or disk snapshot never lands in RAM.
//!
//! Wire format (version 1):
//! ```text
//! header  = "JKSEAL" | version:u8 = 1 | encoding:u8 | object_id:[u8;16]      (24 bytes)
//! chunk_i = ChaCha20-Poly1305(key = ObjectKey, nonce = be88(i) | last:u8, aad = header,
//!                             plaintext = 64 KiB, or 1..=64 KiB for the last chunk)
//! ```
//! An empty object is one empty last chunk. A full-size last chunk is never followed by an
//! empty one, so every plaintext length has exactly one sealed form ([`layout`](crate::layout)).

use crate::layout::{CHUNK, SEALED_CHUNK, chunk_count};
use crate::{ObjectId, ObjectKey, Result, SealError};
use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{ChaCha20Poly1305, Key, Nonce};
use sha2::{Digest, Sha256};
use std::io::{ErrorKind, Read, Write};
use std::path::Path;

pub(crate) const MAGIC: &[u8; 6] = b"JKSEAL";
pub(crate) const VERSION: u8 = 1;
pub const HEADER_LEN: usize = 24;

/// What the sealed plaintext is. Authenticated (it is in the header), so a provider can't
/// make a reader skip decompression. Ranged reads require [`Encoding::None`]: a compressed
/// stream can't be entered in the middle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Encoding {
    /// Raw bytes (customer segments; anything read by range).
    None = 0,
    /// A zstd frame (whole-file backups: compress, then seal).
    Zstd = 1,
}

impl Encoding {
    fn from_byte(b: u8) -> Result<Self> {
        match b {
            0 => Ok(Self::None),
            1 => Ok(Self::Zstd),
            _ => Err(SealError::Malformed(format!("unknown encoding {b}"))),
        }
    }
}

/// What [`seal`] wrote: the sizes and the SHA-256 of the sealed bytes, which a copy record
/// stores so the keeper can check a download before even trying to decrypt it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SealedInfo {
    pub plain_len: u64,
    pub sealed_len: u64,
    pub sealed_sha256: [u8; 32],
}

pub(crate) fn header(id: &ObjectId, enc: Encoding) -> [u8; HEADER_LEN] {
    let mut h = [0u8; HEADER_LEN];
    h[..6].copy_from_slice(MAGIC);
    h[6] = VERSION;
    h[7] = enc as u8;
    h[8..].copy_from_slice(id.as_bytes());
    h
}

pub(crate) fn nonce(index: u64, last: bool) -> Nonce {
    let mut n = [0u8; 12];
    n[3..11].copy_from_slice(&index.to_be_bytes());
    n[11] = last as u8;
    *Nonce::from_slice(&n)
}

pub(crate) fn cipher(key: &ObjectKey) -> ChaCha20Poly1305 {
    ChaCha20Poly1305::new(Key::from_slice(key.bytes()))
}

pub(crate) fn open_chunk(
    c: &ChaCha20Poly1305,
    aad: &[u8; HEADER_LEN],
    index: u64,
    last: bool,
    sealed: &[u8],
) -> Result<Vec<u8>> {
    let pt = c
        .decrypt(&nonce(index, last), Payload { msg: sealed, aad })
        .map_err(|_| SealError::Auth)?;
    // A non-canonical empty last chunk after full ones: only a forger could make it, but
    // refusing it keeps one sealed form per plaintext.
    if last && pt.is_empty() && index > 0 {
        return Err(SealError::Malformed("empty final chunk".into()));
    }
    Ok(pt)
}

/// Read until `buf` is full or EOF; returns bytes read. (`read_exact` can't report a short
/// final read, and a single `read` may return less than is available.)
fn fill(r: &mut impl Read, buf: &mut [u8]) -> std::io::Result<usize> {
    let mut n = 0;
    while n < buf.len() {
        match r.read(&mut buf[n..]) {
            Ok(0) => break,
            Ok(k) => n += k,
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(n)
}

struct HashingWriter<W> {
    inner: W,
    hash: Sha256,
    len: u64,
}

impl<W: Write> HashingWriter<W> {
    fn put(&mut self, b: &[u8]) -> std::io::Result<()> {
        self.inner.write_all(b)?;
        self.hash.update(b);
        self.len += b.len() as u64;
        Ok(())
    }
}

/// Seal everything `src` yields into `dst`. Never reuse `(key, id)` for different plaintext:
/// derive the key from a fresh [`ObjectId`] each time.
pub fn seal(
    key: &ObjectKey,
    id: &ObjectId,
    enc: Encoding,
    mut src: impl Read,
    dst: impl Write,
) -> Result<SealedInfo> {
    let aad = header(id, enc);
    let c = cipher(key);
    let mut out = HashingWriter {
        inner: dst,
        hash: Sha256::new(),
        len: 0,
    };
    out.put(&aad)?;
    let mut cur = vec![0u8; CHUNK as usize];
    let mut next = vec![0u8; CHUNK as usize];
    let mut cur_len = fill(&mut src, &mut cur)?;
    let mut plain_len = 0u64;
    for index in 0u64.. {
        // Look one chunk ahead: the last flag must be known before sealing.
        let next_len = if cur_len == CHUNK as usize {
            fill(&mut src, &mut next)?
        } else {
            0
        };
        let last = next_len == 0;
        let ct = c
            .encrypt(
                &nonce(index, last),
                Payload {
                    msg: &cur[..cur_len],
                    aad: &aad,
                },
            )
            .map_err(|_| SealError::Malformed("chunk too large to seal".into()))?;
        out.put(&ct)?;
        plain_len += cur_len as u64;
        if last {
            break;
        }
        std::mem::swap(&mut cur, &mut next);
        cur_len = next_len;
    }
    out.inner.flush()?;
    debug_assert_eq!(crate::sealed_len(plain_len).ok(), Some(out.len));
    Ok(SealedInfo {
        plain_len,
        sealed_len: out.len,
        sealed_sha256: out.hash.finalize().into(),
    })
}

/// Open a whole sealed object, checking it was sealed for `id`. Returns the inner encoding
/// and the plaintext length.
///
/// Plaintext is written to `dst` as each chunk verifies, so on **any** error what `dst`
/// received must be discarded: truncation is only detectable at the end. [`open_file`] does
/// that for you.
pub fn open(
    key: &ObjectKey,
    id: &ObjectId,
    mut src: impl Read,
    mut dst: impl Write,
) -> Result<(Encoding, u64)> {
    let mut hdr = [0u8; HEADER_LEN];
    if fill(&mut src, &mut hdr)? != HEADER_LEN {
        return Err(SealError::Malformed("shorter than a header".into()));
    }
    if &hdr[..6] != MAGIC {
        return Err(SealError::Malformed("not a jkbase sealed object".into()));
    }
    if hdr[6] != VERSION {
        return Err(SealError::Malformed(format!(
            "unsupported version {}",
            hdr[6]
        )));
    }
    let enc = Encoding::from_byte(hdr[7])?;
    if &hdr[8..] != id.as_bytes() {
        // Swapped object: report as an auth failure, like any other substitution.
        return Err(SealError::Auth);
    }
    let c = cipher(key);
    let mut cur = vec![0u8; SEALED_CHUNK as usize];
    let mut next = vec![0u8; SEALED_CHUNK as usize];
    let mut cur_len = fill(&mut src, &mut cur)?;
    let mut plain_len = 0u64;
    for index in 0u64.. {
        let next_len = if cur_len == SEALED_CHUNK as usize {
            fill(&mut src, &mut next)?
        } else {
            0
        };
        let last = next_len == 0;
        let pt = open_chunk(&c, &hdr, index, last, &cur[..cur_len])?;
        dst.write_all(&pt)?;
        plain_len += pt.len() as u64;
        if last {
            break;
        }
        std::mem::swap(&mut cur, &mut next);
        cur_len = next_len;
    }
    debug_assert!(chunk_count(plain_len) >= 1);
    dst.flush()?;
    Ok((enc, plain_len))
}

/// [`seal`] a file to a file. `dst` appears only complete, and never replaces a file.
pub fn seal_file(
    key: &ObjectKey,
    id: &ObjectId,
    enc: Encoding,
    src: &Path,
    dst: &Path,
) -> Result<SealedInfo> {
    let r = std::io::BufReader::new(std::fs::File::open(src)?);
    crate::fsio::write_new(dst, 0o600, |w| seal(key, id, enc, r, w))
}

/// [`open`] a file to a file. The plaintext (mode 0600: it may be any tenant's data, or the
/// control store with every secret) appears at `dst` only once every chunk and the end have
/// verified, and never replaces an existing file. On error nothing is left behind.
pub fn open_file(
    key: &ObjectKey,
    id: &ObjectId,
    src: &Path,
    dst: &Path,
) -> Result<(Encoding, u64)> {
    let r = std::io::BufReader::new(std::fs::File::open(src)?);
    crate::fsio::write_new(dst, 0o600, |w| open(key, id, r, w))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::DataKey;

    fn sample(n: usize) -> Vec<u8> {
        (0..n).map(|i| (i * 31 % 251) as u8).collect()
    }

    fn sealed(n: usize) -> (ObjectKey, ObjectId, Vec<u8>, Vec<u8>) {
        let id = ObjectId::random();
        let key = DataKey::generate().object_key(&id);
        let pt = sample(n);
        let mut out = Vec::new();
        let info = seal(&key, &id, Encoding::None, &pt[..], &mut out).unwrap();
        assert_eq!(info.plain_len, n as u64);
        assert_eq!(info.sealed_len, out.len() as u64);
        assert_eq!(info.sealed_len, crate::sealed_len(n as u64).unwrap());
        assert_eq!(info.sealed_sha256, <[u8; 32]>::from(Sha256::digest(&out)));
        (key, id, pt, out)
    }

    #[test]
    fn round_trips_at_chunk_boundaries() {
        let c = CHUNK as usize;
        for n in [0, 1, c - 1, c, c + 1, 2 * c, 3 * c + 17] {
            let (key, id, pt, ct) = sealed(n);
            let mut back = Vec::new();
            let (enc, len) = open(&key, &id, &ct[..], &mut back).unwrap();
            assert_eq!((enc, len), (Encoding::None, n as u64));
            assert_eq!(back, pt, "n = {n}");
        }
    }

    #[test]
    fn truncation_at_a_chunk_boundary_is_detected() {
        let c = CHUNK as usize;
        let (key, id, _, ct) = sealed(2 * c + 5);
        // Drop the last chunk entirely: the remaining last chunk was sealed as non-last.
        let cut = HEADER_LEN + 2 * SEALED_CHUNK as usize;
        assert!(matches!(
            open(&key, &id, &ct[..cut], Vec::new()),
            Err(SealError::Auth)
        ));
        // Cut inside a chunk.
        assert!(open(&key, &id, &ct[..ct.len() - 1], Vec::new()).is_err());
    }

    #[test]
    fn a_forged_empty_final_chunk_is_refused() {
        // Someone holding the key could append an empty last chunk after a full non-last one;
        // it authenticates, but it isn't the one sealed form of that plaintext.
        let c = CHUNK as usize;
        let (key, id, _, ct) = sealed(c);
        let aad = header(&id, Encoding::None);
        let ci = cipher(&key);
        let first = ci
            .encrypt(
                &nonce(0, false),
                Payload {
                    msg: &sample(c),
                    aad: &aad,
                },
            )
            .unwrap();
        let empty = ci
            .encrypt(
                &nonce(1, true),
                Payload {
                    msg: &[],
                    aad: &aad,
                },
            )
            .unwrap();
        let forged = [&ct[..HEADER_LEN], &first, &empty].concat();
        assert!(matches!(
            open(&key, &id, &forged[..], Vec::new()),
            Err(SealError::Malformed(_))
        ));
    }

    #[test]
    fn tamper_reorder_and_swap_are_detected() {
        let c = CHUNK as usize;
        let (key, id, _, ct) = sealed(3 * c);
        let mut t = ct.clone();
        t[HEADER_LEN + 10] ^= 1;
        assert!(matches!(
            open(&key, &id, &t[..], Vec::new()),
            Err(SealError::Auth)
        ));
        // Swap chunks 0 and 1.
        let s = SEALED_CHUNK as usize;
        let mut r = ct.clone();
        let (a, b) = (HEADER_LEN, HEADER_LEN + s);
        let first: Vec<u8> = r[a..a + s].to_vec();
        r.copy_within(b..b + s, a);
        r[b..b + s].copy_from_slice(&first);
        assert!(matches!(
            open(&key, &id, &r[..], Vec::new()),
            Err(SealError::Auth)
        ));
        // Header encoding flipped: every chunk's AAD changes.
        let mut e = ct.clone();
        e[7] = Encoding::Zstd as u8;
        assert!(matches!(
            open(&key, &id, &e[..], Vec::new()),
            Err(SealError::Auth)
        ));
        // Opened under another object's id (a swapped remote file).
        let other = ObjectId::random();
        assert!(matches!(
            open(&key, &other, &ct[..], Vec::new()),
            Err(SealError::Auth)
        ));
        // Wrong key.
        let wrong = DataKey::generate().object_key(&id);
        assert!(matches!(
            open(&wrong, &id, &ct[..], Vec::new()),
            Err(SealError::Auth)
        ));
    }

    #[test]
    fn files_round_trip_and_failed_open_leaves_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let (src, sealed_p, out) = (
            dir.path().join("a"),
            dir.path().join("a.sealed"),
            dir.path().join("a.out"),
        );
        std::fs::write(&src, sample(200_000)).unwrap();
        let id = ObjectId::random();
        let key = DataKey::generate().object_key(&id);
        seal_file(&key, &id, Encoding::Zstd, &src, &sealed_p).unwrap();
        assert!(
            seal_file(&key, &id, Encoding::Zstd, &src, &sealed_p).is_err(),
            "O_EXCL"
        );
        assert_eq!(
            open_file(&key, &id, &sealed_p, &out).unwrap().0,
            Encoding::Zstd
        );
        assert_eq!(std::fs::read(&out).unwrap(), std::fs::read(&src).unwrap());

        let mut bytes = std::fs::read(&sealed_p).unwrap();
        bytes.truncate(bytes.len() - 3);
        std::fs::write(&sealed_p, &bytes).unwrap();
        let out2 = dir.path().join("b.out");
        assert!(open_file(&key, &id, &sealed_p, &out2).is_err());
        let left: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(left.len(), 3, "no temp or partial output left: {left:?}");
    }

    #[test]
    fn format_is_pinned() {
        // Pins header layout, nonce layout and the AEAD so old backups stay readable.
        let id = ObjectId::from_bytes([1u8; 16]);
        let key = crate::DataKey::from_bytes([2u8; 32]).object_key(&id);
        let mut out = Vec::new();
        seal(&key, &id, Encoding::None, &b"jkbase"[..], &mut out).unwrap();
        assert_eq!(&out[..8], b"JKSEAL\x01\x00");
        let tail: String = out[HEADER_LEN..]
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        // Cross-checked against Python `cryptography` (HKDF by hand + ChaCha20Poly1305).
        assert_eq!(tail, "922b6a21c6eb63bf353ac455eab459c55a5cf126ed40");
    }
}
