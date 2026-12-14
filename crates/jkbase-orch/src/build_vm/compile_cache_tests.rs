use super::*;

const DONE: Option<BuildOutcome> = Some(BuildOutcome::Completed);

#[test]
fn only_a_finished_flushed_attached_image_is_returned() {
    use CcDisposition::*;
    use CcState::*;
    assert_eq!(cc_disposition(Attempted, true, DONE), Return);
    assert_eq!(cc_disposition(Attempted, false, DONE), Drop, "no marker after the attach");
    assert_eq!(cc_disposition(Attempted, true, Some(BuildOutcome::TimedOut)), Drop);
    let crashed = Some(BuildOutcome::Crashed { code: Some(1), signal: None });
    assert_eq!(cc_disposition(Attempted, true, crashed), Drop);
    assert_eq!(cc_disposition(Attempted, true, None), Drop, "the run errored");
    // Never seen by the guest: back untouched, whatever the run did.
    for synced in [false, true] {
        for outcome in [DONE, None, Some(BuildOutcome::TimedOut)] {
            assert_eq!(cc_disposition(InJail, synced, outcome), PutBack);
            assert_eq!(cc_disposition(NotAttached, synced, outcome), Drop);
        }
    }
}

#[test]
fn a_poisoned_state_counts_as_attempted() {
    let cc = std::sync::Arc::new(CcRun::default());
    assert_eq!(cc.get(), CcState::NotAttached);
    let c = cc.clone();
    let _ = std::thread::spawn(move || {
        let _g = c.state.lock().unwrap();
        panic!("poison");
    })
    .join();
    assert_eq!(cc.get(), CcState::Attempted);
}

#[test]
fn put_back_refuses_a_symlink() {
    let d = tempfile::tempdir().unwrap();
    let (in_jail, image) = (d.path().join("in"), d.path().join("image"));
    std::os::unix::fs::symlink("/etc/passwd", &in_jail).unwrap();
    assert!(put_back(&in_jail, &image).is_err());
    assert!(!image.exists());
    std::fs::remove_file(&in_jail).unwrap();
    std::fs::write(&in_jail, b"img").unwrap();
    put_back(&in_jail, &image).unwrap();
    assert_eq!(std::fs::read(&image).unwrap(), b"img");
}

#[tokio::test]
async fn take_out_returns_a_regular_file_beside_the_image() {
    let d = tempfile::tempdir().unwrap();
    let (in_jail, image) = (d.path().join("jail.img"), d.path().join("cc-x.img"));
    std::fs::write(&in_jail, b"img").unwrap();
    let r = take_out(&in_jail, &image).await.expect("returned");
    assert_eq!(r.path.parent(), image.parent());
    assert!(r.path.file_name().unwrap().to_string_lossy().starts_with("cc-x.img.returned-"));
    assert!(!r.sealed);
    std::os::unix::fs::symlink("/etc/passwd", &in_jail).unwrap();
    assert!(take_out(&in_jail, &image).await.is_none(), "a planted symlink");
}

#[tokio::test]
async fn a_hard_linked_image_is_neither_put_back_nor_taken_out() {
    let d = tempfile::tempdir().unwrap();
    let (in_jail, image, other) =
        (d.path().join("jail.img"), d.path().join("cc-x.img"), d.path().join("output.img"));
    std::fs::write(&other, b"someone else's").unwrap();
    std::fs::hard_link(&other, &in_jail).unwrap();
    assert!(put_back(&in_jail, &image).is_err(), "put back");
    assert!(!image.exists());
    assert!(take_out(&in_jail, &image).await.is_none(), "taken out");
    assert_eq!(std::fs::read(&other).unwrap(), b"someone else's");
}
