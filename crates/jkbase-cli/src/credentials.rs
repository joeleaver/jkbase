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

    let path = credentials_path();
    if !path.exists() {
        return Ok(None);
    }

    let content = std::fs::read_to_string(&path)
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
    save_token_to(&credentials_path(), token)
}

/// Save `token` at `path`, whole or not at all: stopped halfway, the one there before stays.
pub fn save_token_to(path: &Path, token: &str) -> Result<()> {
    // Through a link, as a home folder kept elsewhere may have: the link stays one.
    let path = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let dir = path.parent().context("no folder to save the token in")?;
    std::fs::create_dir_all(dir)?;
    // One per process: two at once each write their own.
    let temp = path.with_extension(format!("{}.new", std::process::id()));
    let saved = write_private(&temp, token).and_then(|()| std::fs::rename(&temp, &path));
    if saved.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    saved.with_context(|| format!("failed to write {}", path.display()))
}

fn write_private(path: &Path, text: &str) -> std::io::Result<()> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options.open(path)?;
    file.write_all(text.as_bytes())?;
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
