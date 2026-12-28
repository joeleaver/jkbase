//! Letters into mail VMs, with the reconciler's rig around them: its fake answers the management
//! calls, and each test says what is at the mail port.

use super::*;
use crate::mail_vm::deliver::Deliverer;
use jkbase_common::mail_inbound::{
    AcceptedRecipient, AcceptedReport, DeliverResponse, InboundReserveResponse, MailboxTarget,
};
use jkbase_common::mailbox::LMTP_PORT;
use jkbase_control::mail::mailbox_deliver::{MailboxHost, Message, Times, Tried};
use jkbase_control::store::{HeldWhy, MailboxDelivery, ReadyCopy};
use jkbase_mail_admin::HDR_SENT_TO;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::time::sleep;

#[path = "edge_tests.rs"]
mod edge;
#[path = "export_tests.rs"]
mod export;
#[path = "hold_tests.rs"]
mod hold;
#[path = "notify_tests.rs"]
mod notify;
#[path = "probe_tests.rs"]
mod probe;

const ID: &str = "shop.mail";
const MESSAGE: &[u8] = b"Message-ID: <1@else>\r\n\r\nhi\r\n";

/// All that came in at the mail port, one entry a connection.
type Heard = Arc<SyncMutex<Vec<Arc<SyncMutex<Vec<u8>>>>>>;

/// The mail program's answers, in turn: the greeting, `LHLO`, `MAIL`, `RCPT`, `DATA`, the letter.
/// After the last of them it says nothing more, and stays on the line.
type Says = &'static [&'static str];
const WELL: Says = &[
    "220 hi\r\n",
    "250 hi\r\n",
    "250 ok\r\n",
    "250 ok\r\n",
    "354 go\r\n",
    "250 ok\r\n",
];

async fn talk(line: DuplexStream, says: Says, heard: Heard) {
    let mine: Arc<SyncMutex<Vec<u8>>> = Arc::default();
    heard.lock().unwrap().push(mine.clone());
    let mut line = BufReader::new(line);
    let mut proxy = [0; 28];
    if line.read_exact(&mut proxy).await.is_err() {
        return;
    }
    mine.lock().unwrap().extend(proxy);
    for (step, say) in says.iter().enumerate() {
        let end: &[u8] = if step == 5 { b"\r\n.\r\n" } else { b"\r\n" };
        let mut told = Vec::new();
        while step > 0 && !told.ends_with(end) {
            match line.read_until(b'\n', &mut told).await {
                Ok(0) | Err(_) => return,
                Ok(_) => {}
            }
        }
        mine.lock().unwrap().extend(&told);
        if line.write_all(say.as_bytes()).await.is_err() {
            return;
        }
    }
    let mut rest = Vec::new();
    let _ = line.read_to_end(&mut rest).await;
    mine.lock().unwrap().extend(rest);
}

/// The shop's and the blog's VMs at their addresses, both ports of each.
#[derive(Clone)]
struct Vms<F> {
    shop: &'static Vm,
    blog: &'static Vm,
    says: Says,
    heard: Heard,
    /// Called for every connection that is made, before it is handed on.
    on: F,
}

impl<F, R> Connect for Vms<F>
where
    F: Fn(IpAddr, u16) -> R + Clone + Send + Sync + 'static,
    R: Future<Output = Result<()>> + Send,
{
    type Stream = DuplexStream;
    async fn connect(&self, ip: IpAddr, port: u16) -> Result<DuplexStream> {
        (self.on)(ip, port).await?;
        let shop = ip.to_string() == SHOP;
        if port == LMTP_PORT {
            let (ours, theirs) = tokio::io::duplex(64);
            let says = if shop { self.says } else { WELL };
            tokio::spawn(talk(theirs, says, self.heard.clone()));
            return Ok(ours);
        }
        assert_eq!(port, HTTP_PORT);
        let vm = if shop { self.shop } else { self.blog };
        (&vm).dial().await
    }
}

struct Mail {
    r: Rig,
    heard: Heard,
}

/// `jo` of the shop and `bo` of the blog, each with an account.
async fn mail() -> Mail {
    let r = rig().await;
    r.add("shop", "jo");
    r.add("blog", "bo");
    assert_eq!(r.round(&r.vms()).await, 2);
    r.reconciler.notes.lock().unwrap().asked.clear();
    Mail {
        r,
        heard: Heard::default(),
    }
}

fn plain(_: IpAddr, _: u16) -> std::future::Ready<Result<()>> {
    std::future::ready(Ok(()))
}

impl Mail {
    fn by<F>(&self, says: Says, on: F) -> Deliverer<Vms<F>> {
        Deliverer {
            reconciler: self.r.reconciler.clone(),
            activity: Default::default(),
            connect: Vms {
                shop: self.r.shop,
                blog: self.r.blog,
                says,
                heard: self.heard.clone(),
                on,
            },
        }
    }

    fn target(&self, project: &str, name: &str) -> MailboxTarget {
        MailboxTarget {
            mbx_id: self.r.plane(project).mbx_id,
            mailbox_id: self.r.row(project, name).id,
        }
    }

    /// Accepted for the mailbox, and handed over by the edge.
    fn copy(&self, project: &str, name: &str, in_id: &str) -> ReadyCopy {
        let t = self.target(project, name);
        let to = |recipient: String| AcceptedRecipient {
            project_id: project.into(),
            recipient,
            mailbox: Some(t.clone()),
        };
        let recipients = vec![to(format!("{name}+news@{project}.example"))];
        let store = &self.r.store;
        let size = Some(MESSAGE.len() as u64);
        let held = store.reserve_mailbox_inbound(in_id, &recipients, size, 1);
        assert_eq!(held.unwrap(), Some(InboundReserveResponse::Reserved));
        let report = AcceptedReport {
            in_id: in_id.into(),
            envelope_from: "ann@else.example".into(),
            remote_ip: "192.0.2.9".into(),
            size: MESSAGE.len() as u64,
            recipients,
            received_unix: 1,
        };
        assert!(store.record_mailbox_inbound_accepted(&report, 1).unwrap());
        match store.mailbox_delivery(&t, in_id).unwrap() {
            MailboxDelivery::Ready(copy) => *copy,
            other => panic!("{other:?}"),
        }
    }

    fn letters(&self) -> Vec<String> {
        let heard = self.heard.lock().unwrap();
        let text =
            |h: &Arc<SyncMutex<Vec<u8>>>| String::from_utf8_lossy(&h.lock().unwrap()).into_owned();
        heard.iter().map(text).collect()
    }

    fn asked(&self) -> bool {
        let mbx_id = self.r.plane("shop").mbx_id;
        self.r
            .reconciler
            .notes
            .lock()
            .unwrap()
            .asked
            .contains(&mbx_id)
    }

    /// Changes what the shop's VM says of jo's account.
    fn edit(&self, change: impl FnOnce(&mut serde_json::Value)) {
        let id = self.r.row("shop", "jo").vm_account_id.unwrap();
        let mut state = self.r.shop.state.lock().unwrap();
        change(state.accounts.get_mut(&id).unwrap());
    }
}

fn whole() -> Message {
    Message::whole(MESSAGE)
}

fn times() -> Times {
    let now = Instant::now();
    Times {
        send_by: now + Duration::from_secs(40),
        over_by: now + Duration::from_secs(75),
    }
}

#[track_caller]
fn is_held(tried: &Tried, why: HeldWhy, says: &str) {
    match tried {
        Tried::Held(w, reason) if *w == why && reason.contains(says) => {}
        other => panic!("{other:?}, not {why:?}: {says}"),
    }
}

/// Nothing was said of the letter.
#[track_caller]
fn is_no_vm(tried: &Tried, says: &str) {
    match tried {
        Tried::NoVm(reason) if reason.contains(says) => {}
        other => panic!("{other:?}, not {says}"),
    }
}

#[tokio::test]
async fn a_letter_wakes_the_vm_and_arrives() {
    let m = mail().await;
    let copy = m.copy("shop", "jo", "in_01");
    (m.r.platform.lock().await.vm_states).insert(ID.into(), VmLifecycle::Hibernated);
    m.edit(|a| a["usedDiskQuota"] = 700.into());
    let by = m.by(WELL, plain);
    let tried = by.deliver(&copy, &mut whole(), times()).await;
    assert!(matches!(tried, Tried::Stored), "{tried:?}");
    assert_eq!(*m.r.woken.lock().unwrap(), [ID]);
    assert!(by.activity.read().await.contains_key(ID));
    let jo = m.r.row("shop", "jo");
    assert_eq!((jo.used_bytes, jo.queued_bytes), (700, 0));
    let letters = m.letters();
    let [heard] = &letters[..] else { panic!() };
    let should = format!(
        "LHLO localhost\r\nMAIL FROM:<ann@else.example>\r\nRCPT TO:<jo@shop.example>\r\nDATA\r\n\
         {HDR_SENT_TO}: jo+news@shop.example\r\n{}.\r\n",
        String::from_utf8_lossy(MESSAGE)
    );
    assert!(heard.ends_with(&should), "{heard}");

    // The same bytes if it has to come again.
    by.deliver(&copy, &mut whole(), times()).await;
    let letters = m.letters();
    assert!(letters.len() == 2 && letters[0] == letters[1]);
    assert_eq!(m.r.woken.lock().unwrap().len(), 1);
}

/// What the edge names goes into a header only as an address. A letter that can't be sent never comes
/// to its last line, which alone would make it one.
#[tokio::test]
async fn what_the_edge_names_is_checked() {
    let m = mail().await;
    let mut copy = m.copy("shop", "jo", "in_01");
    copy.copy.recipients = vec!["x@y\r\nBcc: z".into(), "jo+b@shop.example".into()];
    let by = m.by(WELL, plain);
    by.deliver(&copy, &mut whole(), times()).await;
    copy.copy.recipients.pop();
    by.deliver(&copy, &mut whole(), times()).await;
    for (letter, address) in m.letters().iter().zip(["jo+b", "jo"]) {
        let header = format!("{HDR_SENT_TO}: {address}@shop.example\r\n");
        assert!(letter.contains(&header) && !letter.contains("Bcc"));
    }
    m.r.platform.lock().await.vm_states.remove(ID);
    copy.copy.envelope_from = "a@b c".into();
    let tried = by.deliver(&copy, &mut whole(), times()).await;
    is_held(&tried, HeldWhy::Failed, "sender");
    assert!(m.r.woken.lock().unwrap().is_empty() && m.letters().len() == 2);
    started(&m.r.platform, "shop").await;
    let copy = m.copy("shop", "jo", "in_02");
    let tried = by
        .deliver(&copy, &mut Message::whole(b"a\nb"), times())
        .await;
    assert!(matches!(&tried, Tried::NotThisOne(why) if why.contains("alone")));
    assert!(!m.letters()[2].contains("\r\n.\r\n"));
}

/// The program would say `250`: so it isn't asked. By what the VM says now, not when it last did.
#[tokio::test]
async fn a_full_mailbox_isnt_offered_the_letter() {
    let m = mail().await;
    let copy = m.copy("shop", "jo", "in_01");
    let quota = copy.mailbox.quota_bytes;
    let by = m.by(WELL, plain);
    let full = |used: u64, queued: u64| {
        m.edit(|a| a["usedDiskQuota"] = used.into());
        let to = serde_json::json!({"JO+x@shop.example": {}});
        let letter = serde_json::json!({"id": "q1", "size": queued, "recipients": to});
        m.r.shop.state.lock().unwrap().queued = vec![letter];
    };
    for (used, queued) in [
        (quota, 0),
        (0, quota),
        (quota - 100, 0),
        (quota / 2, quota / 2),
    ] {
        full(used, queued);
        let tried = by.deliver(&copy, &mut whole(), times()).await;
        is_held(&tried, HeldWhy::NoRoom, "room");
        let jo = m.r.row("shop", "jo");
        assert_eq!((jo.used_bytes, jo.queued_bytes), (used, queued));
    }
    assert!(m.letters().is_empty() && !m.asked());
    // The store still has the last number, and it isn't gone by.
    full(quota - (64 << 10), 0);
    let tried = by.deliver(&copy, &mut whole(), times()).await;
    assert!(matches!(tried, Tried::Stored), "{tried:?}");
}

/// The store and the VM disagree about the mailbox: the reconciler is asked to look.
#[tokio::test]
async fn a_mailbox_the_vm_doesnt_have() {
    let m = mail().await;
    let copy = m.copy("shop", "jo", "in_01");
    const NO: Says = &["220 hi\r\n", "250 hi\r\n", "250 ok\r\n", "550 who\r\n"];
    let tried = m.by(NO, plain).deliver(&copy, &mut whole(), times()).await;
    is_held(&tried, HeldWhy::Refused, "550");
    assert!(m.asked());

    // A no to everybody is the VM's own trouble.
    const NOBODY: Says = &["554 no\r\n"];
    const HELLO: Says = &["220 hi\r\n", "550 no\r\n"];
    for says in [NOBODY, HELLO] {
        let tried = m
            .by(says, plain)
            .deliver(&copy, &mut whole(), times())
            .await;
        is_no_vm(&tried, "answered 55");
    }
    // Any other is about this letter, or about nothing at all.
    const LATER: Says = &["220 hi\r\n", "250 hi\r\n", "250 ok\r\n", "451 no\r\n"];
    const SENDER: Says = &["220 hi\r\n", "250 hi\r\n", "550 no\r\n"];
    const LETTER: Says = &[
        "220 hi\r\n",
        "250 hi\r\n",
        "250 ok\r\n",
        "250 ok\r\n",
        "354 go\r\n",
        "554 no\r\n",
    ];
    for says in [LATER, SENDER] {
        let tried = m
            .by(says, plain)
            .deliver(&copy, &mut whole(), times())
            .await;
        is_held(&tried, HeldWhy::Failed, "answered");
    }
    // Here it has taken the mailbox.
    let tried = m
        .by(LETTER, plain)
        .deliver(&copy, &mut whole(), times())
        .await;
    assert!(matches!(&tried, Tried::NotThisOne(why) if why.contains("554")));

    // Seen before the letter is offered. A closed account may throw away what it is given.
    m.heard.lock().unwrap().clear();
    let by = m.by(WELL, plain);
    let off = serde_json::json!({"@type": "Merge", "disabledPermissions": {"emailReceive": true}});
    m.edit(|a| a["permissions"] = off);
    let tried = by.deliver(&copy, &mut whole(), times()).await;
    is_held(&tried, HeldWhy::Failed, "open");
    m.r.shop.state.lock().unwrap().accounts.clear();
    m.r.reconciler.notes.lock().unwrap().asked.clear();
    let tried = by.deliver(&copy, &mut whole(), times()).await;
    is_held(&tried, HeldWhy::Refused, "no account");
    assert!(m.asked() && m.letters().is_empty());
}

/// It hangs at each step, or hangs up: an end in time, and meanwhile the platform's lock is free and
/// another project's letter arrives at once.
#[tokio::test(start_paused = true)]
async fn a_vm_that_hangs_anywhere_holds_up_nobody() {
    for step in 0..WELL.len() {
        let m = mail().await;
        let copy = m.copy("shop", "jo", "in_01");
        let other = m.copy("blog", "bo", "in_02");
        let by = m.by(&WELL[..step], plain);
        let begun = Instant::now();
        let beside = async {
            sleep(Duration::from_secs(1)).await;
            let before = Instant::now();
            drop(m.r.platform.lock().await);
            let tried = by.deliver(&other, &mut whole(), times()).await;
            assert!(matches!(tried, Tried::Stored), "{tried:?}");
            assert!(before.elapsed() < Duration::from_millis(100));
        };
        let mut message = whole();
        let (tried, ()) = tokio::join!(by.deliver(&copy, &mut message, times()), beside);
        // From the answer to `RCPT` on, it is known to have the mailbox.
        match step {
            4.. => assert!(matches!(tried, Tried::NotThisOne(_)), "{tried:?}"),
            0 | 1 => is_no_vm(&tried, ""),
            _ => is_held(&tried, HeldWhy::Failed, ""),
        }
        assert!(begun.elapsed() <= Duration::from_secs(76), "at {step}");
    }
}

/// Not awake, not listening or not answering by the time the letter should begin: none is begun.
#[tokio::test(start_paused = true)]
async fn nothing_is_sent_too_late() {
    let m = mail().await;
    let copy = m.copy("shop", "jo", "in_01");
    let refused = |_: IpAddr, _: u16| async {
        Err(std::io::Error::from(std::io::ErrorKind::ConnectionRefused).into())
    };
    let begun = Instant::now();
    let tried = m
        .by(WELL, refused)
        .deliver(&copy, &mut whole(), times())
        .await;
    is_no_vm(&tried, "");
    assert!(begun.elapsed() <= Duration::from_secs(41));

    // Listens after a while, as from a cold start: longer than one call may take.
    let up = Instant::now() + Duration::from_secs(20);
    let slow = move |_: IpAddr, _: u16| async move {
        match Instant::now() < up {
            true => Err(std::io::Error::from(std::io::ErrorKind::ConnectionRefused).into()),
            false => Ok(()),
        }
    };
    let tried = m.by(WELL, slow).deliver(&copy, &mut whole(), times()).await;
    assert!(matches!(tried, Tried::Stored), "{tried:?}");
    m.heard.lock().unwrap().clear();

    // A wake without end.
    let Mail { r, heard } = m;
    let wake: WakeCallback = Arc::new(|_| Box::pin(std::future::pending()));
    let (p, s) = (r.platform.clone(), r.store.clone());
    let reconciler = Reconciler::with_clock(p, s, MailSessions::new(), wake, unix_now);
    let m = Mail {
        r: Rig { reconciler, ..r },
        heard,
    };
    m.r.platform.lock().await.vm_states.remove(ID);
    let begun = Instant::now();
    let tried = m
        .by(WELL, plain)
        .deliver(&copy, &mut whole(), times())
        .await;
    is_no_vm(&tried, "in time");
    assert!(begun.elapsed() <= Duration::from_secs(41));
    assert!(m.letters().is_empty());
}

/// Another VM is behind the address once the connection stands: it hears nothing, on either port.
#[tokio::test]
async fn the_wrong_vm_hears_nothing() {
    for wrong in [HTTP_PORT, LMTP_PORT] {
        let m = mail().await;
        let copy = m.copy("shop", "jo", "in_01");
        let platform = m.r.platform.clone();
        let calls = calls(m.r.shop);
        let by = m.by(WELL, move |_, port| {
            let platform = platform.clone();
            async move {
                if port == wrong {
                    started(&platform, "shop").await;
                }
                Ok(())
            }
        });
        let tried = by.deliver(&copy, &mut whole(), times()).await;
        is_no_vm(&tried, "down or another");
        tokio::task::yield_now().await;
        assert!(m.letters().iter().all(|heard| heard.is_empty()));
        if wrong == HTTP_PORT {
            // The first connection, over which nothing was asked.
            assert_eq!(super::calls(m.r.shop), calls + 1);
            assert!(m.letters().is_empty());
        }
    }
}

/// The VM goes in the middle of the letter, and its address may be another's next: the line is cut.
#[tokio::test(start_paused = true)]
async fn the_line_is_cut_when_the_vm_goes() {
    let m = mail().await;
    let copy = m.copy("shop", "jo", "in_01");
    // It answers all but the letter, so all of that is sent and an answer awaited.
    let by = m.by(&WELL[..5], plain);
    let stops = async {
        sleep(Duration::from_secs(5)).await;
        m.r.platform.lock().await.vm_states.remove(ID);
    };
    let begun = Instant::now();
    let mut message = whole();
    let (tried, ()) = tokio::join!(by.deliver(&copy, &mut message, times()), stops);
    is_held(&tried, HeldWhy::Failed, "went away");
    assert!(begun.elapsed() < Duration::from_secs(7));
}

/// The store is asked again once the VM is awake and has said what it holds.
#[tokio::test]
async fn what_changed_while_the_vm_woke_counts() {
    let m = mail().await;
    let copy = m.copy("shop", "jo", "in_01");
    let by = m.by(WELL, plain);
    let t = m.target("shop", "jo");
    let store = &m.r.store;
    store.set_mailbox_copy_aside(&t, "in_01", 1).unwrap();
    let tried = by.deliver(&copy, &mut whole(), times()).await;
    assert!(matches!(tried, Tried::Answer(DeliverResponse::SetAside)));
    store.retry_mailbox_copy(&t, "in_01").unwrap();
    let deleted = store.delete_mailbox("shop", by_t1(), "jo@shop.example", 1);
    deleted.unwrap().unwrap();
    let tried = by.deliver(&copy, &mut whole(), times()).await;
    is_held(&tried, HeldWhy::Failed, "deleted");
    store.delete_mailbox_plane("shop", 1).unwrap();
    let tried = by.deliver(&copy, &mut whole(), times()).await;
    is_no_vm(&tried, "no mailboxes");
    assert!(m.letters().is_empty());
}

fn by_t1() -> jkbase_control::store::By<'static> {
    by("t1")
}
