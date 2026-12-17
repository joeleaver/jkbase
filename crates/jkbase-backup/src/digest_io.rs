//! Readers and writers that count and hash what passes through them, and a writer that
//! refuses to grow past a cap: how a fetch bounds decompression by the size a record names
//! (a zstd bomb fails at the cap, never after filling the disk).

use sha2::{Digest, Sha256};
use std::io::{self, Read, Write};

/// Hashes and counts everything read through it: the data's own size and SHA-256, taken
/// while sealing so they cost no second pass.
pub(crate) struct HashingReader<R> {
    inner: R,
    hash: Sha256,
    len: u64,
}

impl<R: Read> HashingReader<R> {
    pub(crate) fn new(inner: R) -> Self {
        Self {
            inner,
            hash: Sha256::new(),
            len: 0,
        }
    }

    pub(crate) fn finish(self) -> (u64, [u8; 32]) {
        (self.len, self.hash.finalize().into())
    }
}

impl<R: Read> Read for HashingReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.hash.update(&buf[..n]);
        self.len += n as u64;
        Ok(n)
    }
}

/// Writes through to `inner`, hashing and counting, and fails once more than `cap` bytes
/// were offered: nothing past the cap reaches `inner`.
pub(crate) struct CappedWriter<W> {
    inner: W,
    hash: Sha256,
    len: u64,
    cap: u64,
}

impl<W: Write> CappedWriter<W> {
    pub(crate) fn new(inner: W, cap: u64) -> Self {
        Self {
            inner,
            hash: Sha256::new(),
            len: 0,
            cap,
        }
    }

    /// Flush and give back the size and SHA-256 of everything written.
    pub(crate) fn finish(mut self) -> io::Result<(u64, [u8; 32])> {
        self.inner.flush()?;
        Ok((self.len, self.hash.finalize().into()))
    }
}

impl<W: Write> Write for CappedWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if buf.len() as u64 > self.cap - self.len {
            return Err(io::Error::other("more data than the record names"));
        }
        let n = self.inner.write(buf)?;
        self.hash.update(&buf[..n]);
        self.len += n as u64;
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_cap_is_exact() {
        let mut w = CappedWriter::new(Vec::new(), 4);
        w.write_all(b"abcd").unwrap();
        assert!(w.write_all(b"e").is_err());
        let (len, h) = w.finish().unwrap();
        assert_eq!(len, 4);
        assert_eq!(h, <[u8; 32]>::from(Sha256::digest(b"abcd")));
        assert!(CappedWriter::new(Vec::new(), 0).write_all(b"x").is_err());
        assert!(CappedWriter::new(Vec::new(), 0).write_all(b"").is_ok());
    }

    #[test]
    fn the_reader_counts_and_hashes() {
        let mut r = HashingReader::new(&b"hello"[..]);
        io::copy(&mut r, &mut io::sink()).unwrap();
        assert_eq!(r.finish(), (5, <[u8; 32]>::from(Sha256::digest(b"hello"))));
    }
}
