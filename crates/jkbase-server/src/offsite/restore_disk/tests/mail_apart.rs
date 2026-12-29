//! An app's disk never waits for, or goes by, anything about mail; and with `--mail`, one project's fault
//! is its own.

use super::super::mail::after;
use super::mail::{Mail, machine, machine_of};
use super::*;
use jkbase_control::store::PlaneStep;
use jkbase_control::store::test_support::{
    edit_mailbox_plane, plant_item_row, put_raw_backup_item, put_raw_mailbox_plane,
};

/// All that can be wrong with the mail of [`P`], and whether that hides how it stands.
const FAULTS: [(&str, bool); 6] = [
    ("row", true),
    ("item", true),
    ("copies", false),
    ("unreadable", true),
    ("mark", false),
    ("record", false),
];

/// The machine lost both apps' disks, and something is wrong with a mail disk.
async fn faulty(what: &str) -> Mail {
    let o = old().await;
    o.copy(OTHER, 1).await;
    let m = machine_of(o, !matches!(what, "row" | "item" | "copies")).await;
    let s = m.l.control();
    match what {
        "row" => put_raw_mailbox_plane(&s, P, b"{"),
        "item" => plant_item_row(&s, &m.item, br#"{"kind":"mail"}"#),
        "copies" => {}
        "unreadable" => {
            let mark = m.at("data-disks/shop.mail.mbx");
            std::fs::remove_file(&mark).unwrap();
            std::fs::create_dir(mark).unwrap();
        }
        "mark" => m.put(
            "data-disks/shop.mail.mbx",
            format!("{}\n{{", m.id()).as_bytes(),
        ),
        _ => m.put("data-disks/shop.mail.restored", b"{"),
    }
    drop(s);
    m
}

impl Mail {
    fn id(&self) -> String {
        std::fs::read_to_string(self.at("data-disks/shop.mail.mbx")).unwrap()
    }
}

#[tokio::test]
async fn an_apps_disk_comes_back_whatever_is_wrong_with_mail() {
    for (what, hidden) in FAULTS {
        let told = |out: &str| {
            let says = out.matches("couldn't be found out for shop (").count();
            assert_eq!(says, usize::from(hidden), "{what}: {out}");
            let last = out.trim_end().lines().last().unwrap();
            assert!(last.contains("MAIL") && last.contains(P), "{what}: {out}");
        };
        // `done`: no error, and exit code 0.
        let m = faulty(what).await;
        told(&m.l.done(&[]).await);
        let out = m.l.done(&["--all"]).await;
        assert!(out.contains("In place: other, shop."), "{what}: {out}");
        assert_eq!(
            out.lines().filter(|l| l.starts_with("MAIL")).count(),
            1,
            "{what}: {out}"
        );
        told(&out);
        assert!(m.l.disk(P).exists() && m.l.disk(OTHER).exists(), "{what}");
        told(&m.l.done(&["--all"]).await);
        m.l.done(&["--project", P]).await;
        told(
            &m.l.done(&["--project", P, "--newest", "--replace", "--yes"])
                .await,
        );

        let m = faulty(what).await;
        told(&m.l.done(&["--project", OTHER, "--newest"]).await);
        let record = m.l.copies(P)[0].record.name.clone();
        told(&m.l.done(&["--project", P, "--record", &record]).await);
        assert!(m.l.disk(P).exists() && m.l.disk(OTHER).exists(), "{what}");
    }
}

/// Nor is a signal's ending longer for it.
#[tokio::test]
async fn mail_is_looked_up_once_and_last() {
    let m = faulty("row").await;
    let stop = std::rc::Rc::new(Interrupt::default());
    let (hit, said) = (stop.clone(), std::rc::Rc::new(RefCell::new(Vec::new())));
    let (to, n) = (said.clone(), Cell::new(0));
    let second = Box::new(move |s: Step| {
        if s == Step::Fetched {
            n.set(n.get() + 1);
        }
        if n.get() == 2 {
            assert_eq!(hit.hit(&mut *to.borrow_mut(), || 7), Some(7));
            anyhow::bail!("the process ended")
        }
        Ok(())
    });
    let r = m.l.run_after(&["--all"], &stop, second).await;
    assert_eq!(r.out.matches("MAIL DISKS").count(), 1, "{}", r.out);
    let said = String::from_utf8(said.take()).unwrap();
    assert!(
        said.contains("In place: other.") && !said.contains("MAIL"),
        "{said}"
    );
}

/// A failure of the app's own keeps its exit code, and mail is still told of.
#[tokio::test]
async fn an_apps_own_fault_stays_one() {
    let m = faulty("row").await;
    let own = m.l.data().join("disk-restore").join(OTHER);
    std::fs::create_dir_all(&own).unwrap();
    std::fs::write(own.join("replaced-1.img"), b"whose?").unwrap();
    let r = m.l.run(&["--all"]).await;
    assert_eq!(r.code, 1);
    assert!(r.err.contains("1 of 2 projects: other"), "{}", r.err);
    assert!(
        !r.err.contains("MAIL") && r.out.contains("found out for shop"),
        "{}",
        r.out
    );
    assert!(m.l.disk(P).exists());
}

#[tokio::test]
async fn one_projects_mail_keeps_no_others_from_its_disk() {
    let m = machine(false).await;
    put_raw_mailbox_plane(&m.l.control(), OTHER, b"{");
    let r = m.l.run(&["--mail", "--all"]).await;
    assert_eq!(r.code, 1);
    assert!(r.out.contains("In place: shop."), "{}", r.out);
    assert!(
        r.out
            .contains("Project other: how its mail disk stands couldn't"),
        "{}",
        r.out
    );
    assert!(
        r.err.contains("whether their disks are here: other"),
        "{}",
        r.err
    );
    m.assert_placed(false, "beside a faulty one");
    // None left but that one, and the list.
    for args in [&["--mail", "--all"][..], &["--mail"]] {
        let r = m.l.run(args).await;
        assert!(r.code == 1 && r.err.contains(": other"), "{}", r.err);
        assert!(!r.out.contains("No project without"), "{}", r.out);
    }
}

/// Of the copies' own row, which is no JSON at all.
#[tokio::test]
async fn one_unreadable_backup_row_keeps_no_others_from_their_disks() {
    let m = machine(false).await;
    let s = m.l.control();
    s.approve_mail(OTHER, "", 1).unwrap();
    // Room for both.
    let budget = 2 * u64::from(jkbase_common::mailbox::MAIL_VM_SHARE_MIB);
    s.enable_mailboxes(OTHER, "tenant-other", budget, 1)
        .unwrap();
    let plane = s.mailbox_plane(OTHER).unwrap().unwrap();
    let plane = s.record_mail_vm(&plane).unwrap().plane;
    // Only one that had a disk has an item.
    let on = s.step_mailbox_plane(&plane, PlaneStep::On);
    on.unwrap().unwrap();
    let item = s.mail_disk_item(OTHER, &plane.mbx_id).unwrap().unwrap();
    put_raw_backup_item(&s, &item, b"no json");
    drop(s);
    let r = m.l.run(&["--mail", "--all"]).await;
    assert_eq!(r.code, 1, "{}", r.out);
    assert!(r.out.contains("In place: shop."), "{}", r.out);
    assert!(r.err.contains(": other"), "{}", r.err);
    m.assert_placed(false, "beside an unreadable row");
}

#[tokio::test]
async fn what_cant_be_told_of_one_in_place_is_an_error_of_its_own() {
    let m = machine(false).await;
    let s = m.l.control();
    edit_mailbox_plane(&s, P, |_| {});
    assert!(after(&s, P).is_ok());
    put_raw_mailbox_plane(&s, P, b"{");
    let said = after(&s, P).unwrap_err();
    assert!(
        said.contains("can't be read") && said.starts_with(P),
        "{said}"
    );
}
