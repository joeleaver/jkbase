//! A letter that is passed on as it comes, and whose trouble it is when it doesn't arrive.

use super::*;
use tokio::sync::mpsc;

/// The edge's body, a piece whenever the test says so.
struct Fed(mpsc::UnboundedReceiver<Bytes>);

impl axum::body::HttpBody for Fed {
    type Data = Bytes;
    type Error = axum::Error;
    fn poll_frame(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<std::result::Result<hyper::body::Frame<Bytes>, axum::Error>>> {
        let next = self.0.poll_recv(cx);
        next.map(|piece| piece.map(|p| Ok(hyper::body::Frame::data(p))))
    }
}

/// Says which piece it got, as it gets it.
struct Tells(mpsc::UnboundedSender<Bytes>);

#[async_trait::async_trait]
impl MailboxHost for Tells {
    async fn deliver(&self, _: &ReadyCopy, message: &mut Message, _: Times) -> Tried {
        while let Ok(Some(piece)) = message.next().await {
            self.0.send(piece).unwrap();
        }
        Tried::Stored
    }

    async fn notify(&self, _: &MailboxPlane, _: &Mailbox, _: &[u8], _: Times) -> Tried {
        panic!("no letter failed")
    }
}

/// The edge sends each piece only once the VM has the one before: a server that read the whole letter
/// first would wait for ever, with all of it in memory.
#[tokio::test(start_paused = true)]
async fn no_more_than_a_piece_is_kept() {
    let (_d, s, jo) = one();
    let t = target(&s, &jo);
    accept(&s, "in_01", &to(&s, &jo, &[JO]));
    let (tells, mut told) = mpsc::unbounded_channel();
    let mut e = InboundEdge::new(s.clone(), Arc::new(App), "m.jkbase.test");
    e.mailboxes = true;
    e.mailbox_host = Some(Arc::new(Tells(tells)));
    let edge = Edge(inbound_router(Arc::new(e)));

    let (feed, body) = mpsc::unbounded_channel();
    let line = serde_json::to_vec(&meta("in_01", Some(t))).unwrap();
    feed.send([&line, &b"\n"[..]].concat().into()).unwrap();
    let going = tokio::spawn(async move { edge.send(Body::new(Fed(body))).await });
    for piece in LETTER.chunks(5) {
        feed.send(Bytes::from_static(piece)).unwrap();
        assert_eq!(told.recv().await.as_deref(), Some(piece));
    }
    drop(feed);
    let (_, said) = going.await.unwrap();
    let said: DeliverResponse = serde_json::from_slice(&said).unwrap();
    assert_eq!(said, DeliverResponse::Delivered);
}

/// Only a word against the letter makes it wait longer each time.
#[tokio::test(start_paused = true)]
async fn a_vm_that_takes_nothing_is_no_word_against_the_letter() {
    let (_d, s, jo) = one();
    let t = target(&s, &jo);
    accept(&s, "in_01", &to(&s, &jo, &[JO]));
    accept(&s, "in_02", &to(&s, &jo, &[JO]));
    let deliver = async |tried: fn() -> Tried| {
        let edge = Edge::new(&s, &Vms::new(move |_| tried()));
        edge.deliver("in_01", &t).await
    };
    is_soon(&deliver(|| Tried::NoVm("it wakes".into())).await, "wakes");
    let held = Some(Held {
        why: HeldWhy::Failed,
        since: NOW,
    });
    assert_eq!(state(&s, &t, "in_01"), MailboxCopyState::Waiting { held });
    let against: [fn() -> Tried; 4] = [
        || Tried::NotThisOne("no".into()),
        || Tried::Held(HeldWhy::Failed, "no".into()),
        || Tried::Held(HeldWhy::NoRoom, "no".into()),
        || Tried::Held(HeldWhy::Refused, "no".into()),
    ];
    for tried in against {
        assert_eq!(deliver(tried).await, DeliverResponse::retry("no"));
    }

    // The mailbox has a letter under way, and another waits for its place when the VM turns out slow:
    // it isn't tried then.
    let vms = Vms::new(|_| Tried::Stored);
    vms.hangs(JO);
    let edge = Edge::new(&s, &vms);
    let going = edge.begins(&vms, "in_01", &t).await;
    is_soon(&edge.deliver("in_02", &t).await, "busy");
    sleep(OVER_AFTER - Duration::from_secs(7)).await;
    let begun = Instant::now();
    is_soon(&edge.deliver("in_02", &t).await, "busy");
    assert!(!begun.elapsed().is_zero(), "it waited for the place");
    is_later(&going.await.unwrap(), "too slow");
    assert_eq!(vms.got(), 1);
}
