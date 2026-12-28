use anyhow::{Context, Result};
use std::io::Write;
use std::path::{Path, PathBuf};

pub fn credentials_path() -> PathBuf {
    dirs::home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".jkbase")
        .join("credentials")
}

pub fn load_token() -> Result<Option<String>> {
    if let Ok(token) = std::env::var("JKBASE_TOKEN") {
        return Ok(Some(token));
    }

    saved_token(&credentials_path())
}

/// The token saved at `path`.
pub fn saved_token(path: &Path) -> Result<Option<String>> {
    if !path.exists() {
        return Ok(None);
    }

    let content = std::fs::read_to_string(path)
        .with_context(|| format!("failed to read {}", path.display()))?;
    let token = content.trim().to_string();
    if token.is_empty() {
        return Ok(None);
    }
    Ok(Some(token))
}

/// Whether [`load_token`] takes the token from `$JKBASE_TOKEN`, not the file.
pub fn from_env() -> bool {
    std::env::var("JKBASE_TOKEN").is_ok()
}

pub fn save_token(token: &str) -> Result<()> {
    let path = credentials_path();
    let _lock = lock(&path);
    save_token_to(&path, token)
}

/// Held while the token at `path` is replaced, so that two commands do it one after the other.
/// On a file beside it, as swapping the token's own file for a new one leaves a lock on that
/// behind; and on its own as well, for where it can't be swapped and what is beside it is not shared
/// or can't be written. (Not on Windows, where a lock keeps this process from writing it too.)
/// Empty on a file system without locks.
pub fn lock(path: &Path) -> Vec<std::fs::File> {
    let beside = open_private(&path.with_extension("lock"));
    let own = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path);
    let files = [beside.ok(), own.ok().filter(|_| cfg!(unix))];
    files.into_iter().flatten().filter(hold).collect()
}

fn hold(file: &std::fs::File) -> bool {
    match file.try_lock() {
        // Not locked once more: on Windows that would wait for itself.
        Ok(()) => true,
        Err(std::fs::TryLockError::WouldBlock) => {
            eprintln!("Waiting for another jkbase command that is changing the saved token…");
            file.lock().is_ok()
        }
        Err(std::fs::TryLockError::Error(_)) => false,
    }
}

/// Save `token` at `path`, whole or not at all: stopped halfway, the one there before stays.
/// Where the file can't be swapped for another (one mounted by itself into a container), it is
/// written in place.
pub fn save_token_to(path: &Path, token: &str) -> Result<()> {
    // Through a link, as a home folder kept elsewhere may have: the link stays one.
    let path = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let dir = path.parent().context("no folder to save the token in")?;
    std::fs::create_dir_all(dir)?;
    // One per process: two at once each write their own.
    let temp = path.with_extension(format!("{}.new", std::process::id()));
    let swapped = write_private(&temp, token).and_then(|()| std::fs::rename(&temp, &path));
    if swapped.is_err() {
        let _ = std::fs::remove_file(&temp);
        write_over(&path, token).with_context(|| format!("failed to write {}", path.display()))?;
    }
    // The swap itself, against a power cut; a folder can't be synced everywhere.
    if let Ok(dir) = std::fs::File::open(dir) {
        let _ = dir.sync_all();
    }
    Ok(())
}

fn open_private(path: &Path) -> std::io::Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(false);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.open(path)
}

fn write_private(path: &Path, text: &str) -> std::io::Result<()> {
    // Not one left by a stopped command, whose mode may differ.
    let _ = std::fs::remove_file(path);
    write_over(path, text)
}

/// Not emptied first: on a full disk that would lose the token there and find no room for the new
/// one, while writing as much over it needs none.
fn write_over(path: &Path, text: &str) -> std::io::Result<()> {
    let mut file = open_private(path)?;
    file.write_all(text.as_bytes())?;
    file.set_len(text.len() as u64)?;
    file.sync_all()
}

pub fn authenticated_client(token: &str) -> reqwest::Client {
    let mut headers = reqwest::header::HeaderMap::new();
    headers.insert(
        reqwest::header::AUTHORIZATION,
        reqwest::header::HeaderValue::from_str(&format!("Bearer {token}")).unwrap(),
    );
    reqwest::Client::builder()
        .default_headers(headers)
        .build()
        .unwrap()
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    /// As with a file mounted by itself: nothing can be put beside it or in its place.
    #[test]
    fn where_the_file_cant_be_swapped_it_is_written_in_place() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("credentials");
        save_token_to(&path, "a-longer-token").unwrap();
        let mode = |m| std::fs::set_permissions(dir.path(), PermissionsExt::from_mode(m)).unwrap();
        mode(0o500);
        let saved = save_token_to(&path, "new");
        let locks = lock(&path).len();
        mode(0o700);
        saved.unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "new");
        assert!(locks > 0);
    }
}
