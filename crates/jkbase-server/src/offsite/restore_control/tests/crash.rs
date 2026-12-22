//! A crash after any step leaves the control store that was live, or the restored one, and a rerun
//! finishes.

use super::*;
use anyhow::bail;

const STEPS: [Step; 5] = [
    Step::Fetched,
    Step::Moved,
    Step::Guarded,
    Step::Kept,
    Step::Installed,
];

/// As a crash does, leave what is staged: put back after the clean-up an error gets.
async fn crash(l: &Lost, at: Step, replace: bool) {
    let left = l.dir.path().join("left");
    let staging = l.data().join(STAGING);
    let after = |s| {
        if s != at {
            return Ok(());
        }
        std::fs::create_dir_all(&left)?;
        for f in std::fs::read_dir(&staging)? {
            let f = f?;
            std::fs::copy(f.path(), left.join(f.file_name()))?;
        }
        bail!("crashed")
    };
    let e = l
        .run(|r| {
            r.replace = replace;
            r.after = &after;
        })
        .await
        .unwrap_err();
    assert!(e.to_string().contains("crashed"), "{e:#}");
    std::fs::rename(&left, &staging).unwrap();
}

#[tokio::test]
async fn on_an_empty_machine() {
    for at in STEPS {
        let l = lost().await;
        crash(&l, at, false).await;
        assert_eq!(l.live().exists(), at == Step::Installed, "{at:?}");
        let key = std::fs::read(l.host_key()).ok();
        assert_eq!(key.is_some(), at != Step::Fetched, "{at:?}");
        if at == Step::Installed {
            // Done but for staging, and saying so is safe: it isn't replaced unasked.
            l.run(|_| {}).await.unwrap_err();
            l.run(|r| r.replace = true).await.unwrap();
        } else {
            let r = l.run(|_| {}).await.unwrap();
            assert_eq!(r.host_key_made, key.is_none());
        }
        if let Some(k) = key {
            assert_eq!(std::fs::read(l.host_key()).unwrap(), k, "{at:?}");
        }
        l.assert_restored();
    }
}

#[tokio::test]
async fn over_an_existing_store() {
    for at in STEPS {
        let l = lost().await;
        let old = Store::open(&l.live()).unwrap();
        old.record_control_store_sent(4242).unwrap();
        drop(old);
        crash(&l, at, true).await;
        let live = Store::open(&l.live()).unwrap();
        let is_old = live.control_store_sent_unix().unwrap() == Some(4242);
        assert_eq!(is_old, at != Step::Installed, "{at:?}");
        drop(live);
        l.run(|r| r.replace = true).await.unwrap();
        l.assert_restored();
        // The one there was is kept, whatever else is.
        let kept = std::fs::read_dir(l.data()).unwrap().map(|f| f.unwrap());
        let kept = kept.filter(|f| f.file_name().to_string_lossy().contains(".replaced-"));
        let sent = kept.map(|f| {
            let s = Store::open(&f.path()).unwrap();
            s.control_store_sent_unix().unwrap()
        });
        assert!(sent.into_iter().any(|s| s == Some(4242)), "{at:?}");
    }
}
