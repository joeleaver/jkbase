//! A disk image fetched without its empty space: most of one is zeros, and writing them out
//! would cost the host's disk the whole size every time.

use crate::Result;
use crate::record::FileRef;
use crate::transfer::{blocking, download, land, open_into, temp_beside};
use jkbase_s3::S3Client;
use std::fs::File;
use std::io::{self, Write};
use std::os::unix::fs::FileExt;
use std::path::Path;

const BLOCK: usize = 4096;

/// [`crate::fetch_file`] for a disk image: blocks of zeros become holes in `dst`, whose length is
/// the record's `data_size` all the same. Everything is checked as there, the zeros too.
pub async fn fetch_disk_image(
    s3: &S3Client,
    f: &FileRef,
    work_dir: &Path,
    dst: &Path,
) -> Result<()> {
    let (scratch, sealed) = download(s3, f, work_dir).await?;
    let (f, dst) = (f.clone(), dst.to_path_buf());
    blocking(move || {
        open_sparse(&f, &sealed, &dst)?;
        drop(scratch);
        Ok(())
    })
    .await
}

fn open_sparse(f: &FileRef, sealed: &Path, dst: &Path) -> Result<()> {
    let out = temp_beside(dst)?;
    open_into(f, sealed, SparseWriter::new(out.as_file()))?.finish()?;
    land(out, dst)
}

/// Writes a new, empty file from its start, leaving out whatever is zero.
struct SparseWriter<'a> {
    file: &'a File,
    at: u64,
}

impl<'a> SparseWriter<'a> {
    fn new(file: &'a File) -> Self {
        Self { file, at: 0 }
    }

    /// A hole at the end isn't there until the length is set.
    fn finish(self) -> io::Result<()> {
        self.file.set_len(self.at)
    }
}

impl Write for SparseWriter<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let mut left = buf;
        // What is to be written in one go: everything between two blocks of zeros.
        let mut run = 0;
        while run < left.len() {
            // To the next block of the file, wherever this buffer began.
            let to_edge = BLOCK - (self.at as usize + run) % BLOCK;
            let end = left.len().min(run + to_edge);
            if left[run..end].iter().any(|b| *b != 0) {
                run = end;
                continue;
            }
            self.file.write_all_at(&left[..run], self.at)?;
            self.at += end as u64;
            left = &left[end..];
            run = 0;
        }
        self.file.write_all_at(left, self.at)?;
        self.at += left.len() as u64;
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::sealed;
    use jkbase_seal::Encoding;
    use std::os::unix::fs::MetadataExt;

    fn written(data: &[u8], pieces: usize) -> (Vec<u8>, u64) {
        let f = tempfile::NamedTempFile::new().unwrap();
        let mut w = SparseWriter::new(f.as_file());
        for piece in data.chunks(pieces) {
            w.write_all(piece).unwrap();
        }
        w.finish().unwrap();
        let blocks = f.as_file().metadata().unwrap().blocks();
        (std::fs::read(f.path()).unwrap(), blocks * 512)
    }

    #[test]
    fn it_reads_as_it_was_whatever_the_pieces() {
        let mut data = vec![0u8; 40 * BLOCK + 512];
        data[0] = 1;
        data[5 * BLOCK - 1..5 * BLOCK + 1].fill(2);
        data[9 * BLOCK..12 * BLOCK].fill(3);
        for pieces in [1, 511, BLOCK, BLOCK + 1, 10 * BLOCK, data.len()] {
            assert!(written(&data, pieces).0 == data, "pieces of {pieces}");
        }
        assert_eq!(written(&[], 1), (vec![], 0));
    }

    #[test]
    fn zeros_take_no_room() {
        let mut data = vec![0u8; 8 << 20];
        data[4 << 20] = 1;
        let (read, room) = written(&data, 128 << 10);
        assert!(read == data);
        assert!(room <= 64 << 10, "{room} bytes for one block");
    }

    /// Unlike its record, or more than it says: nothing appears.
    #[test]
    fn an_image_is_whole_or_not_there() {
        let dir = tempfile::tempdir().unwrap();
        let mut data = vec![0u8; 1 << 20];
        data[70_000] = 7;
        let (tmp, f) = sealed(dir.path(), &data, Encoding::Zstd);
        let dst = dir.path().join("image");
        let mut small = f.clone();
        small.data_size = 4096;
        let mut other = f.clone();
        other.data_sha256 = "00".repeat(32);
        for wrong in [small, other] {
            let e = open_sparse(&wrong, tmp.path(), &dst).unwrap_err();
            assert!(e.is_copy_fault(), "{e}");
            assert!(!dst.exists());
        }
        open_sparse(&f, tmp.path(), &dst).unwrap();
        assert!(std::fs::read(&dst).unwrap() == data);
        // Only the two are left: no temporary file.
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 2);
    }
}
