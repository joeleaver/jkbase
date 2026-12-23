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

/// Yields exactly `len` bytes of `inner`, failing as soon as it proves shorter or longer: a
/// streamed source (a segment the engine may reclaim mid-read) can't seal into a file that
/// differs from the size the caller will name. It remembers failing, which tells its errors
/// from those of whatever the bytes are written to.
pub(crate) struct ExactReader<R> {
    inner: R,
    left: u64,
    failed: bool,
}

impl<R: Read> ExactReader<R> {
    pub(crate) fn new(inner: R, len: u64) -> Self {
        Self {
            inner,
            left: len,
            failed: false,
        }
    }

    /// Whether a read failed for good (an interrupted one is only repeated).
    pub(crate) fn failed(&self) -> bool {
        self.failed
    }

    fn read_exactly(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        if self.left == 0 {
            // One byte more than promised fails the seal; a true end is the only success.
            return match self.inner.read(&mut [0u8])? {
                0 => Ok(0),
                _ => Err(io::Error::other("source is longer than its stated length")),
            };
        }
        let want = buf
            .len()
            .min(usize::try_from(self.left).unwrap_or(usize::MAX));
        let n = self.inner.read(&mut buf[..want])?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "source is shorter than its stated length",
            ));
        }
        self.left -= n as u64;
        Ok(n)
    }
}

impl<R: Read> Read for ExactReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let got = self.read_exactly(buf);
        self.failed |= matches!(&got, Err(e) if e.kind() != io::ErrorKind::Interrupted);
        got
    }
}

/// Writes through to `inner`, hashing and counting, and fails once more than `cap` bytes
/// were offered: nothing past the cap reaches `inner`.
pub(crate) struct CappedWriter<W> {
    inner: W,
    hash: Sha256,
    len: u64,
    cap: u64,
    over: bool,
}

impl<W: Write> CappedWriter<W> {
    pub(crate) fn new(inner: W, cap: u64) -> Self {
        Self {
            inner,
            hash: Sha256::new(),
            len: 0,
            cap,
            over: false,
        }
    }

    /// Whether it failed for more than `cap` bytes, not for what `inner` said.
    pub(crate) fn over(&self) -> bool {
        self.over
    }

    /// Flush and give back the size and SHA-256 of everything written.
    pub(crate) fn finish(self) -> io::Result<(u64, [u8; 32])> {
        self.finish_into().map(|(_, len, sha)| (len, sha))
    }

    /// As [`CappedWriter::finish`], also giving back the writer (a part-list parser).
    pub(crate) fn finish_into(mut self) -> io::Result<(W, u64, [u8; 32])> {
        self.inner.flush()?;
        Ok((self.inner, self.len, self.hash.finalize().into()))
    }
}

impl<W: Write> Write for CappedWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if buf.len() as u64 > self.cap - self.len {
            self.over = true;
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
    fn an_exact_reader_refuses_short_and_long_sources() {
        let read = |src: &'static [u8], len| {
            let mut out = Vec::new();
            io::copy(&mut ExactReader::new(src, len), &mut out).map(|_| out)
        };
        assert_eq!(read(b"abcd", 4).unwrap(), b"abcd");
        assert_eq!(read(b"", 0).unwrap(), b"");
        assert!(read(b"abc", 4).is_err());
        assert!(read(b"abcde", 4).is_err());
        assert!(read(b"a", 0).is_err());
    }

    #[test]
    fn the_reader_counts_and_hashes() {
        let mut r = HashingReader::new(&b"hello"[..]);
        io::copy(&mut r, &mut io::sink()).unwrap();
        assert_eq!(r.finish(), (5, <[u8; 32]>::from(Sha256::digest(b"hello"))));
    }
}
