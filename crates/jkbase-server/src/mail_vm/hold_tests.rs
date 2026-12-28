//! Nobody's letter gets into a restored disk's queue before its hold is over (P0-MBX-RESTORE): what is
//! cancelled right before its end was there from the start, or the server made it itself. One test for each way
//! in that the host has. The others: an export (`export_tests.rs`), the relay (`store/tests/mail_personal.rs`), another VM
//! (`tap/mail_fence_tests.rs`), JMAP from outside (`jkbase-proxy/tests/mail_dav`).

use super::*;
use crate::boot::mailbox_ports::backend;
use jkbase_control::api::{PasswordError, PasswordRequest};
use jkbase_control::store::PlaneState;
use jkbase_proxy::mail_ports::{MailBackend, MailLookup};

const LINK: &str = "a-secret-of-a-setup-link";

impl Rig {
    /// The shop's disk was restored, and its VM is up in the hold, or asleep.
    pub(super) async fn hold(&self, up: bool) {
        let now = unix_now();
        let mbx_id = self.plane("shop").mbx_id;
        let held = self.store.hold_restored_mail("shop", &mbx_id, 7, now, now);
        held.unwrap();
        assert_eq!(self.plane("shop").state, PlaneState::Starting);
        started(&self.platform, "shop").await;
        if !up {
            let mut plat = self.platform.lock().await;
            plat.vm_states.insert(ID.into(), VmLifecycle::Hibernated);
        }
        self.woken.lock().unwrap().clear();
    }

    fn through(&self) {
        let on = self
            .store
            .mail_restore_through(&self.plane("shop"), unix_now());
        assert!(on.unwrap().is_some());
    }

    fn ways_in(&self) -> Arc<dyn MailBackend> {
        let wake = self.reconciler.wake.clone();
        backend(self.store.clone(), self.platform.clone(), wake)
    }

    fn nobody_woke_it(&self) -> bool {
        self.woken.lock().unwrap().is_empty()
    }
}

/// IMAP, submission, calendars and contacts all ask this.
#[tokio::test]
async fn no_client_is_let_in_before_the_hold_is_over() {
    let m = mail().await;
    let (ports, mbx_id) = (m.r.ways_in(), m.r.plane("shop").mbx_id);
    assert!(matches!(ports.find(&mbx_id), MailLookup::Serve(_)));
    m.r.hold(true).await;
    assert_eq!(ports.find(&mbx_id), MailLookup::TryAgain);
    m.r.through();
    assert!(matches!(ports.find(&mbx_id), MailLookup::Serve(_)));
}

/// It was let through while the plane was on, and is still on its way to the VM.
#[tokio::test]
async fn a_connection_accepted_just_before_the_hold_gets_to_no_vm_of_it() {
    let m = mail().await;
    let (ports, mbx_id) = (m.r.ways_in(), m.r.plane("shop").mbx_id);
    assert!(matches!(ports.find(&mbx_id), MailLookup::Serve(_)));
    // The hold begins while it waits for the VM...
    m.r.hold(true).await;
    assert!(ports.wake(ID).await.is_err());
    // ...or after that, while it connects.
    assert!(ports.running(ID).await.is_none());
    m.r.through();
    assert!(ports.wake(ID).await.is_ok() && ports.running(ID).await.is_some());
}

/// The boot of a held disk ends every session before anything else, and the VM they were with. That
/// a session never moves to another VM is shown in `jkbase-proxy/tests/mail_ports`.
#[tokio::test]
async fn no_session_from_before_a_restore_lives_on_in_its_hold() {
    let r = crate::mail_vm::keeper::tests::rig();
    r.on().await;
    let from = "192.0.2.1:4000".parse().unwrap();
    let sessions = &r.keeper.sessions;
    let session = sessions.open(ID, from, 9, 9).unwrap();
    let request = sessions.open_request(ID, from.ip().into(), 9, 9, false);
    let request = request.unwrap();
    let other = sessions.open("blog.mail", from, 9, 9).unwrap();
    let (mbx_id, now) = (r.plane().mbx_id, unix_now());
    let held = r.store.hold_restored_mail("shop", &mbx_id, 7, now, now);
    held.unwrap();

    // There is no layer here, so nothing starts after it.
    assert!(
        crate::mail_vm::boot::boot(&r.keeper, &r.plane())
            .await
            .is_err()
    );
    assert!(session.cut.is_cancelled() && request.cut.is_cancelled());
    assert!(!other.cut.is_cancelled());
    assert_ne!(r.vm().await, Some(VmLifecycle::Running));
    assert!(r.plane().in_restore());
}

/// Read from the store in the hold, or just before it.
#[tokio::test]
async fn no_letter_and_no_notice_is_delivered_in_a_hold() {
    let m = mail().await;
    let before = m.copy("shop", "jo", "in_01");
    m.r.hold(false).await;
    let mut now = m.copy("shop", "jo", "in_02");
    now.plane = m.r.plane("shop");
    let by = m.by(WELL, plain);
    is_no_vm(&by.deliver(&now, &mut whole(), times()).await, "isn't on");
    let told = by.notify(&now.plane, &now.mailbox, b"S: s\r\n\r\nhi\r\n", times());
    is_no_vm(&told.await, "isn't on");
    assert!(m.r.nobody_woke_it());

    m.r.hold(true).await;
    is_no_vm(&by.deliver(&before, &mut whole(), times()).await, "changed");
    assert_eq!(m.letters(), Vec::<String>::new());
}

/// The last door of all the host's own ways in, whoever forgot to ask before.
#[tokio::test]
async fn the_ordinary_door_is_shut_in_a_hold() {
    let m = mail().await;
    let by = m.by(WELL, plain);
    let opens = async || {
        let plane = m.r.plane("shop");
        let up = m.r.reconciler.marker("shop").await.unwrap();
        let until = Instant::now() + Duration::from_secs(5);
        by.door(&plane, up, LMTP_PORT, until).dial().await.is_ok()
    };
    assert!(opens().await);
    m.r.hold(true).await;
    assert!(!opens().await);
    m.r.through();
    assert!(opens().await);
}

#[tokio::test]
async fn no_probe_is_sent_in_a_hold() {
    let m = mail().await;
    let t = m.target("shop", "jo");
    let copy = m.copy("shop", "jo", "in_01").copy;
    let store = &m.r.store;
    let waits = store.hold_mailbox_copy(&t, &copy.in_id, HeldWhy::Failed, false, 1);
    assert!(waits.unwrap());
    assert!(store.wants_probe(&m.r.plane("shop")).unwrap());
    m.r.hold(true).await;
    assert!(!store.wants_probe(&m.r.plane("shop")).unwrap());
}

/// An app password is what a new client would sign in with; its setup link stays good for later.
#[tokio::test]
async fn no_app_password_is_made_in_a_hold() {
    let m = mail().await;
    let (r, now) = (&m.r, unix_now());
    let jo = r.row("shop", "jo");
    let link = (r.store).offer_mailbox_setup("shop", by("t1"), &jo.address, LINK, now);
    link.unwrap().unwrap();
    let mbx_id = r.plane("shop").mbx_id;
    let spend = || r.store.spend_mailbox_setup(&mbx_id, &jo.id, LINK, now);
    r.hold(false).await;
    assert!(spend().unwrap().is_none());
    let what = PasswordRequest {
        project_id: "shop".into(),
        tenant_id: "t1".into(),
        operator: false,
        mailbox_id: jo.id.clone(),
        name: "phone".into(),
    };
    let made = r.reconciler.password(&what, &r.vms()).await;
    assert!(matches!(made, Err(PasswordError::Unavailable)));
    assert!(r.nobody_woke_it());
    r.through();
    assert!(spend().unwrap().is_some());
}
