//! How large a file system is, and how much of it is free.

use std::path::Path;

/// `f_bavail * f_frsize` for the filesystem holding `path`. A product that doesn't fit a u64
/// is an error, not a clamp: no real filesystem reports one, so it means a bad reading.
pub fn statvfs_free_bytes(path: &Path) -> std::io::Result<u64> {
    let st = statvfs(path)?;
    blocks_to_bytes(st.f_bavail, st.f_frsize)
}

pub fn statvfs(path: &Path) -> std::io::Result<libc::statvfs> {
    use std::os::unix::ffi::OsStrExt;
    let c = std::ffi::CString::new(path.as_os_str().as_bytes())
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?;
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: `c` is a valid NUL-terminated path and `st` a writable statvfs.
    if unsafe { libc::statvfs(c.as_ptr(), &mut st) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(st)
}

pub fn blocks_to_bytes(blocks: u64, block_size: u64) -> std::io::Result<u64> {
    blocks.checked_mul(block_size).ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("statvfs reports {blocks} free blocks of {block_size} bytes: overflows"),
        )
    })
}
