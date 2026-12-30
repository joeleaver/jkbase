//! The process that compresses one tenant file, and does nothing else: the tenant's file is its
//! stdin, the copy its stdout, and [`sandbox`] takes away the rest before it reads a byte.
//!
//! `<program> hash` writes the SHA-256 of stdin to stdout in hex.
//! `<program> br|gz <size> <sha256>` writes the copy of stdin, which must have that size and hash,
//! and reads it back to see that it gives the original again.

use super::hex;
use super::sandbox;
use jkbase_routing::encoding::Encoding;
use sha2::{Digest, Sha256};
use std::fs::File;
use std::io::{self, BufReader, BufWriter, Read, Seek, Write};
use std::os::fd::FromRawFd;

pub(super) const DONE: i32 = 0;
pub(super) const FAILED: i32 = 1;
/// The copy would hardly be smaller than the file.
pub(super) const NOT_WORTH_IT: i32 = 3;

/// A copy is kept only if it saves a tenth.
pub(super) fn worth_it(size: u64, copy: u64) -> bool {
    copy > 0 && copy <= size - size / 10
}

const CHUNK: usize = 1 << 20;
/// Brotli's best is ten times slower than its next best. Files up to this size get it.
const BEST_UP_TO: u64 = 64 << 20;
/// Files from this size get the largest window browsers must take (16 MiB); it costs the visitor
/// that much memory.
const LARGE_WINDOW_FROM: u64 = 4 << 20;

enum Job {
    Hash,
    Compress(Encoding, u64, String),
}

fn job(args: &[String]) -> Option<Job> {
    match args {
        [op] if op == "hash" => Some(Job::Hash),
        [op, size, hash] => {
            let encoding = Encoding::ALL.into_iter().find(|e| e.suffix() == op)?;
            Some(Job::Compress(encoding, size.parse().ok()?, hash.clone()))
        }
        _ => None,
    }
}

/// Run as the child, with the arguments after the program's own, and return its exit code. Only for
/// a process with no other thread: `main`'s first step.
pub fn run(args: impl IntoIterator<Item = String>) -> i32 {
    let args: Vec<String> = args.into_iter().collect();
    let Some(job) = job(&args) else {
        eprintln!("compress: bad arguments");
        return FAILED;
    };
    if let Err(e) = sandbox::enter() {
        eprintln!("compress: not confined: {e}");
        return FAILED;
    }
    // SAFETY: the parent passes the file as stdin and the copy (or a pipe) as stdout; nothing else
    // in this process uses either.
    let (input, output) = unsafe { (File::from_raw_fd(0), File::from_raw_fd(1)) };
    match work(job, input, output) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("compress: {e}");
            FAILED
        }
    }
}

/// Hashes what is read through it.
struct Hashing<R> {
    inner: R,
    hash: Sha256,
    bytes: u64,
}

impl<R: Read> Hashing<R> {
    fn new(inner: R) -> Self {
        Self {
            inner,
            hash: Sha256::new(),
            bytes: 0,
        }
    }

    fn finish(self) -> (String, u64) {
        (hex(&self.hash.finalize()), self.bytes)
    }
}

impl<R: Read> Read for Hashing<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.hash.update(&buf[..n]);
        self.bytes += n as u64;
        Ok(n)
    }
}

fn hash_of(input: impl Read) -> io::Result<(String, u64)> {
    let mut hashing = Hashing::new(input);
    let mut chunk = vec![0; CHUNK];
    while hashing.read(&mut chunk)? > 0 {}
    Ok(hashing.finish())
}

fn work(job: Job, input: File, mut output: File) -> io::Result<i32> {
    let (encoding, size, hash) = match job {
        Job::Hash => {
            output.write_all(hash_of(input)?.0.as_bytes())?;
            return Ok(DONE);
        }
        Job::Compress(encoding, size, hash) => (encoding, size, hash),
    };
    let mut input = Hashing::new(BufReader::with_capacity(CHUNK, input));
    let mut copy = BufWriter::with_capacity(CHUNK, &output);
    match encoding {
        Encoding::Brotli => {
            let params = brotli::enc::BrotliEncoderParams {
                quality: if size <= BEST_UP_TO { 11 } else { 9 },
                lgwin: if size >= LARGE_WINDOW_FROM { 24 } else { 22 },
                size_hint: size as usize,
                ..Default::default()
            };
            brotli::BrotliCompress(&mut input, &mut copy, &params)?;
        }
        Encoding::Gzip => {
            let mut gz = flate2::write::GzEncoder::new(&mut copy, flate2::Compression::best());
            io::copy(&mut input, &mut gz)?;
            gz.finish()?;
        }
    }
    copy.flush()?;
    drop(copy);
    let original = (hash, size);
    if input.finish() != original {
        return Err(io::Error::other("not the file it was hashed as"));
    }
    if !worth_it(size, output.stream_position()?) {
        return Ok(NOT_WORTH_IT);
    }
    output.rewind()?;
    let copy = BufReader::with_capacity(CHUNK, output);
    let back = match encoding {
        Encoding::Brotli => hash_of(brotli::Decompressor::new(copy, 64 << 10)),
        Encoding::Gzip => hash_of(flate2::bufread::GzDecoder::new(copy)),
    }?;
    if back != original {
        return Err(io::Error::other("the copy doesn't give the file back"));
    }
    Ok(DONE)
}
