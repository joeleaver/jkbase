//! `[volumes].size` (the `_volumes.json` sidecar) against the storage quota: a deploy whose disk
//! doesn't fit is refused before `live` moves, and one that asks for no more than there is ships
//! whatever the quota, for a disk never shrinks.

use super::*;

const VOLUMES: (&str, &str) = (
    "_servers/a.json",
    r#"{"volumes":[{"name":"d","mount":"/d"}]}"#,
);

fn size(mib: u64) -> String {
    format!(r#"{{"size_mib":{mib}}}"#)
}

#[tokio::test]
async fn a_volumes_size_over_the_quota_is_refused_and_a_smaller_one_never_is() {
    let h = spawn("volumes-size").await;
    let quota = |gib: u64| {
        let mut q = jkbase_control::store::DEFAULT_QUOTA;
        q.storage_bytes_max = gib << 30;
        h.store.set_quota("app", &q).unwrap();
    };
    quota(16);
    let ok = h
        .deploy(&[VOLUMES, ("_volumes.json", &size(10 * 1024))])
        .await;
    assert_eq!(ok.status().as_u16(), 200, "{}", ok.text().await.unwrap());

    // The host made the disk (sparse) as it was asked to.
    let disks = h.deploy_dir.parent().unwrap().join("data-disks");
    std::fs::create_dir_all(&disks).unwrap();
    let image = std::fs::File::create(disks.join("app.img")).unwrap();
    image.set_len(10 << 30).unwrap();

    let dedicated = r#"{"engine":"rhypedb","tier":"dedicated","size_mib":4096}"#;
    let colocated = r#"{"engine":"rhypedb","size_mib":7168}"#;
    for (volumes, database, says) in [
        (
            20 * 1024,
            None,
            "data disk of 20480 MiB ([volumes] size 20480 MiB)",
        ),
        // The files' image comes out of the quota too, before the disk is made.
        (16380, None, "data disk of 16380 MiB"),
        // Together on one disk, or on a disk each: both have to fit.
        (10 * 1024, Some(colocated), "data disk of 17408 MiB"),
        (
            13 * 1024,
            Some(dedicated),
            "4096 MiB for the database's own disk",
        ),
    ] {
        let volumes = size(volumes);
        let mut files = vec![VOLUMES, ("_volumes.json", volumes.as_str())];
        files.extend(database.map(|d| ("_database.json", d)));
        let r = h.deploy(&files).await;
        assert!(r.status().is_client_error(), "{says}: {}", r.status());
        let text = r.text().await.unwrap();
        assert!(text.contains(says), "{text}");
        assert!(text.contains("the cap is 16384 MiB"), "{text}");
        assert!(same(&h.live_target(), &h.version_dir(1)));
        assert_eq!(h.history(), vec![1]);
    }

    // The quota is lowered below the disk. The same size, a smaller one, one that can't be read,
    // none, and a rollback: nothing grows, so all of them ship.
    quota(5);
    let (same_size, smaller) = (size(10 * 1024), size(2048));
    for volumes in [Some(same_size.as_str()), Some(&smaller), Some("["), None] {
        let mut files = vec![VOLUMES];
        files.extend(volumes.map(|v| ("_volumes.json", v)));
        let ok = h.deploy(&files).await;
        let status = ok.status().as_u16();
        assert_eq!(status, 200, "{volumes:?}: {}", ok.text().await.unwrap());
    }
    let ok = h.rollback(1).await;
    assert_eq!(ok.status().as_u16(), 200, "{}", ok.text().await.unwrap());
}
