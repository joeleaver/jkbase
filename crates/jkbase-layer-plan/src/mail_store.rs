//! A made-up layer store, for tests here and in the server.

use super::*;

/// A layer store whose `platform.json` names a base and, if given, a mail layer.
pub fn store(dir: &Path, base: &[u8], mail: Option<&[u8]>, verity: bool) {
    std::fs::create_dir_all(dir).unwrap();
    let layer = |bytes: &[u8]| {
        let raw = dir.join("raw");
        std::fs::write(&raw, bytes).unwrap();
        let hex = sha256_hex(&raw).unwrap();
        let file = format!("sha256-{hex}.erofs");
        std::fs::rename(&raw, dir.join(&file)).unwrap();
        let mut l = serde_json::json!({"digest": format!("sha256:{hex}"), "file": file});
        if verity {
            l["verity"] = serde_json::json!({"root_hash": hex, "salt": "00", "data_size": 4096});
        }
        l
    };
    let mut manifest = serde_json::json!({"base": layer(base), "runtimes": {}});
    if let Some(mail) = mail {
        manifest["runtimes"]["stalwart"] = layer(mail);
    }
    std::fs::write(dir.join("platform.json"), manifest.to_string()).unwrap();
}

/// As a boot does it.
pub fn write(store_dir: &Path, facts: &MailboxFacts, image: &Path) -> Result<()> {
    write_mail_image(&mail_plan(store_dir, image, false)?, facts, image)
}
