use super::*;
use std::os::unix::fs::MetadataExt;

/// A layer store whose `platform.json` names a base and, if given, a mail layer.
pub(crate) fn store(dir: &Path, base: &[u8], mail: Option<&[u8]>, verity: bool) {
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
pub(crate) fn write(store_dir: &Path, facts: &MailboxFacts, image: &Path) -> Result<()> {
    write_mail_image(&mail_plan(store_dir, image, false)?, facts, image)
}

fn facts(hostname: &str) -> MailboxFacts {
    MailboxFacts {
        hostname: hostname.into(),
        source_url: "https://example.com/source".into(),
        admin_secret: "s".repeat(40),
        restored_at: None,
        hold_queue: false,
    }
}

#[test]
fn an_image_keeps_its_layers_when_the_store_has_newer_ones() {
    let dir = tempfile::tempdir().unwrap();
    let (layers, image) = (dir.path().join("l"), dir.path().join("i/shop.mail.ext4"));
    store(&layers, b"base", Some(b"mail 1"), true);
    write(&layers, &facts("a.example.com"), &image).unwrap();
    let first = plan_of_image(&image).unwrap().unwrap();
    let mail = first.runtime_layers.mail.as_ref().unwrap();
    assert_eq!(
        mail.layers,
        ["/dev/vdd", "/dev/vdc"],
        "the base is the lowest"
    );
    assert_eq!(first.runtime_layers.verity.len(), 2);
    assert_eq!(
        first.runtime_layers.data_device.as_deref(),
        Some("/dev/vde")
    );
    assert!(first.runtime_layers.servers.is_empty());

    store(&layers, b"base 2", Some(b"mail 2"), true);
    let before = std::fs::metadata(&image).unwrap().ino();
    write(&layers, &facts("a.example.com"), &image).unwrap();
    assert_eq!(
        std::fs::metadata(&image).unwrap().ino(),
        before,
        "same facts, same image"
    );
    write(&layers, &facts("b.example.com"), &image).unwrap();
    assert_eq!(mail_facts_of(&image).unwrap(), Some(facts("b.example.com")));
    let second = plan_of_image(&image).unwrap().unwrap();
    assert_eq!(second.layer_paths, first.layer_paths);
    assert_eq!(
        serde_json::to_value(&second.runtime_layers).unwrap(),
        serde_json::to_value(&first.runtime_layers).unwrap()
    );
    // Nothing on its way is left, and nobody else can read the secret.
    let left: Vec<_> = std::fs::read_dir(image.parent().unwrap())
        .unwrap()
        .collect();
    assert_eq!(left.len(), 1);
    assert_eq!(std::fs::metadata(&image).unwrap().mode() & 0o077, 0);
}

/// An agent, or a server, from before the hold reads `_mailbox.json` alone, and starts no mail server
/// without it. A VM that isn't held has the file it always had.
#[test]
fn an_image_of_a_hold_has_no_facts_for_one_that_doesnt_know_it() {
    let dir = tempfile::tempdir().unwrap();
    let (layers, image) = (dir.path().join("l"), dir.path().join("i/shop.mail.ext4"));
    store(&layers, b"base", Some(b"mail"), true);
    let mut wanted = facts("a.example.com");
    for held in [false, true, false] {
        wanted.hold_queue = held;
        write(&layers, &wanted, &image).unwrap();
        let older = read_baked(&image, "_mailbox.json").unwrap();
        assert_eq!(older.is_none(), held);
        assert_eq!(mail_facts_of(&image).unwrap().as_ref(), Some(&wanted));
    }
}

#[test]
fn no_image_without_a_whole_checked_mail_layer() {
    let dir = tempfile::tempdir().unwrap();
    let image = dir.path().join("i/shop.mail.ext4");
    let fails = |layers: &Path, why: &str| {
        let e = write(layers, &facts("a.example.com"), &image).unwrap_err();
        assert!(format!("{e:#}").contains(why), "{e:#}");
        assert!(!image.exists());
    };
    let none = dir.path().join("none");
    store(&none, b"base", None, true);
    fails(&none, "no mail layer");
    let unsealed = dir.path().join("unsealed");
    store(&unsealed, b"base", Some(b"mail"), false);
    fails(&unsealed, "dm-verity");
    let changed = dir.path().join("changed");
    store(&changed, b"base", Some(b"mail"), true);
    for blob in std::fs::read_dir(&changed).unwrap().flatten() {
        if blob.path().extension().is_some_and(|e| e == "erofs") {
            std::fs::write(blob.path(), b"other").unwrap();
        }
    }
    fails(&changed, "mismatch");
}

#[test]
fn facts_the_agent_would_refuse_make_no_image() {
    let dir = tempfile::tempdir().unwrap();
    let (layers, image) = (dir.path().join("l"), dir.path().join("i/shop.mail.ext4"));
    store(&layers, b"base", Some(b"mail"), true);
    assert!(write(&layers, &facts("nodots"), &image).is_err());
    assert!(!image.exists());
}

#[test]
fn only_what_a_crash_left_is_swept() {
    let dir = tempfile::tempdir().unwrap();
    sweep_mail_temp(&dir.path().join("none yet")).unwrap();
    let image = dir.path().join("shop.mail.ext4");
    std::fs::write(&image, b"image").unwrap();
    let left = beside(&image, "new").unwrap();
    std::fs::create_dir_all(left.join("stage")).unwrap();
    std::fs::write(left.join("stage/_mailbox.json"), b"secret").unwrap();
    sweep_mail_temp(dir.path()).unwrap();
    assert!(!left.exists() && image.exists());
}

/// Whatever an old image is, or its layers are, a restored disk gets the store's.
#[test]
fn the_newest_layers_need_nothing_of_the_image_before() {
    let dir = tempfile::tempdir().unwrap();
    let (layers, image) = (dir.path().join("l"), dir.path().join("i/shop.mail.ext4"));
    store(&layers, b"base", Some(b"mail"), true);
    let mut wanted = facts("a.example.com");
    wanted.hold_queue = true;
    let write =
        || write_mail_image(&mail_plan(&layers, &image, true).unwrap(), &wanted, &image).unwrap();
    let inode = || std::fs::metadata(&image).unwrap().ino();
    write();
    let first = inode();
    write();
    assert_eq!(inode(), first, "nothing to change");
    std::fs::write(&image, b"no image").unwrap();
    write();
    assert_eq!(mail_facts_of(&image).unwrap().as_ref(), Some(&wanted));
    // The layers it was made with aren't there any more.
    for blob in std::fs::read_dir(&layers).unwrap().flatten() {
        std::fs::remove_file(blob.path()).unwrap();
    }
    store(&layers, b"base", Some(b"newer"), true);
    write();
    assert!(newer_mail_layers(&layers, &image).unwrap().is_none());
}
