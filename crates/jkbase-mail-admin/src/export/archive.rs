//! The archive: a plain tar, written as it comes. **Every path is the host's own.** What the VM named
//! is only in the JSON, but for the readable part of a folder's name, cut down to harmless letters.

use super::ExportError;
use crate::client::broken;
use hyper::body::Bytes;
use std::future::Future;

const BLOCK: u64 = 512;
/// Two empty blocks, as a tar ends.
static END: [u8; 2 * BLOCK as usize] = [0; 2 * BLOCK as usize];
/// Of a folder's name in a path; with it no path is over a tar header's 100 bytes.
const MAX_NAME: usize = 60;

/// Where the archive goes, piece by piece, each waited for. **It isn't whole until
/// [`export`](super::export) says so:** whoever keeps it must drop it at any other end.
pub trait Sink: Send {
    fn put(&mut self, piece: Bytes) -> impl Future<Output = anyhow::Result<()>> + Send;
}

pub(super) struct Archive<'a, S> {
    sink: &'a mut S,
    /// How many bytes it may still get.
    room: u64,
    /// Of the file that is being written: what is missing, and what fills its last block.
    missing: u64,
    padding: usize,
}

impl<'a, S: Sink> Archive<'a, S> {
    pub fn new(sink: &'a mut S, room: u64) -> Self {
        Self {
            sink,
            // For the end, so that it can't be what doesn't fit.
            room: room.saturating_sub(END.len() as u64),
            missing: 0,
            padding: 0,
        }
    }

    async fn put(&mut self, piece: Bytes) -> Result<(), ExportError> {
        self.sink.put(piece).await.map_err(ExportError::Sink)
    }

    fn reserve(&mut self, bytes: u64) -> Result<(), ExportError> {
        let left = self.room.checked_sub(bytes);
        self.room = left.ok_or(ExportError::TooMuch("bytes"))?;
        Ok(())
    }

    fn header(&mut self, path: &str, size: u64) -> Result<Bytes, ExportError> {
        let padding = size.wrapping_neg() % BLOCK;
        let all = size.checked_add(padding + BLOCK);
        self.reserve(all.ok_or(ExportError::TooMuch("bytes"))?)?;
        (self.missing, self.padding) = (size, padding as usize);
        let mut header = tar::Header::new_ustar();
        header
            .set_path(path)
            .map_err(|_| broken("a path that doesn't fit"))?;
        header.set_size(size);
        header.set_mode(0o644);
        header.set_mtime(0);
        header.set_cksum();
        Ok(Bytes::copy_from_slice(header.as_bytes()))
    }

    /// A file of `size` bytes, which [`Self::body`] brings and [`Self::end`] ends.
    pub async fn begin(&mut self, path: &str, size: u64) -> Result<(), ExportError> {
        let header = self.header(path, size)?;
        self.put(header).await
    }

    pub async fn body(&mut self, piece: Bytes) -> Result<(), ExportError> {
        let left = self.missing.checked_sub(piece.len() as u64);
        self.missing = left.ok_or_else(|| broken("a letter is longer than announced"))?;
        self.put(piece).await
    }

    pub async fn end(&mut self) -> Result<(), ExportError> {
        if self.missing != 0 {
            return Err(broken("a letter is shorter than announced").into());
        }
        let padding = Bytes::from_static(&[0; BLOCK as usize]).slice(..self.padding);
        match padding.is_empty() {
            true => Ok(()),
            false => self.put(padding).await,
        }
    }

    pub async fn json(
        &mut self,
        path: &str,
        what: &impl serde::Serialize,
    ) -> Result<(), ExportError> {
        let file = self.json_file(path, what)?;
        self.put(file.into()).await
    }

    fn json_file(
        &mut self,
        path: &str,
        what: &impl serde::Serialize,
    ) -> Result<Vec<u8>, ExportError> {
        let mut text = serde_json::to_vec_pretty(what).map_err(broken)?;
        text.push(b'\n');
        let mut file = self.header(path, text.len() as u64)?.to_vec();
        file.append(&mut text);
        file.resize(file.len() + self.padding, 0);
        self.missing = 0;
        Ok(file)
    }

    /// The last file and the archive's end, in one piece: what was put away before it never looks
    /// whole.
    pub async fn finish(
        mut self,
        path: &str,
        what: &impl serde::Serialize,
    ) -> Result<(), ExportError> {
        let mut last = self.json_file(path, what)?;
        last.extend(END);
        self.put(last.into()).await
    }
}

/// The directory of folder `number`, which makes it the only one of its name.
pub(super) fn directory(number: usize, name: &str) -> String {
    let harmless = |c: char| c.is_ascii_alphanumeric() || "._ -".contains(c);
    let name = name.chars().take(MAX_NAME);
    let name: String = name.map(|c| if harmless(c) { c } else { '_' }).collect();
    let dir = format!("{number:04}-{}", name.trim_matches([' ', '.']));
    dir.trim_end_matches('-').to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_folders_name_makes_no_path() {
        for (name, dir) in [
            ("Projects", "0007-Projects"),
            ("../../etc/passwd", "0007-_.._etc_passwd"),
            ("/", "0007-_"),
            ("..", "0007"),
            ("", "0007"),
            ("a\0b\nc\\d", "0007-a_b_c_d"),
            ("Entwürfe 2.0 ", "0007-Entw_rfe 2.0"),
        ] {
            assert_eq!(directory(7, name), dir, "{name:?}");
        }
        let long = format!("mail/{}/999999999.eml", directory(1000, &"ü".repeat(5000)));
        assert!(long.len() <= 100, "{}", long.len());
    }

    struct Kept(Vec<u8>);

    impl Sink for Kept {
        async fn put(&mut self, piece: Bytes) -> anyhow::Result<()> {
            self.0.extend(&piece);
            Ok(())
        }
    }

    #[tokio::test]
    async fn a_file_has_the_bytes_it_was_announced_with() {
        for (size, pieces) in [(3, vec!["ab", "cd"]), (3, vec!["ab"]), (0, vec!["a"])] {
            let mut kept = Kept(Vec::new());
            let mut archive = Archive::new(&mut kept, 1 << 20);
            archive.begin("a", size).await.unwrap();
            let mut went = Ok(());
            for piece in pieces {
                if went.is_ok() {
                    went = archive.body(piece.into()).await;
                }
            }
            if went.is_ok() {
                went = archive.end().await;
            }
            assert!(went.is_err(), "{size}");
            assert!(
                kept.0.len() as u64 <= BLOCK + size,
                "too much was passed on"
            );
        }
    }

    /// To the byte, the ends of blocks included.
    #[tokio::test]
    async fn no_more_is_written_than_there_is_room_for() {
        for (size, all) in [(0, 2560), (1, 3072), (512, 3072), (513, 3584)] {
            for room in [all, all - 1] {
                let mut kept = Kept(Vec::new());
                let mut archive = Archive::new(&mut kept, room);
                let went = async {
                    archive.begin("a", size).await?;
                    archive.body(vec![1; size as usize].into()).await?;
                    archive.end().await?;
                    archive.finish("last", &1).await
                };
                assert_eq!(went.await.is_ok(), room == all, "{size}");
                assert!(kept.0.len() as u64 <= room, "{size}");
                assert!(room != all || kept.0.len() as u64 == all, "{size}");
            }
        }
        let mut kept = Kept(Vec::new());
        let mut archive = Archive::new(&mut kept, u64::MAX);
        assert!(archive.begin("a", u64::MAX).await.is_err());
    }
}
