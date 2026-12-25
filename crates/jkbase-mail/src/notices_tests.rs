use super::*;
use crate::backend::capture::{CaptureBackend, Fail};
use std::sync::Mutex;

#[derive(Default)]
struct Server {
    items: Mutex<Vec<NoticeItem>>,
    reports: Mutex<Vec<String>>,
}

#[async_trait]
impl NoticeClient for Server {
    async fn lease(&self, _: u32) -> Result<NoticeLease, PolicyError> {
        let items = self.items.lock().unwrap().clone();
        Ok(NoticeLease { items })
    }
    async fn submitted(&self, r: &NoticeSubmitted) -> Result<(), PolicyError> {
        let mut reports = self.reports.lock().unwrap();
        reports.push(format!("sent {}", r.notice_id));
        assert!(!r.provider_message_id.is_empty());
        Ok(())
    }
    async fn failed(&self, r: &NoticeFailed) -> Result<(), PolicyError> {
        let mut reports = self.reports.lock().unwrap();
        reports.push(format!("failed {} {}", r.notice_id, r.permanent));
        Ok(())
    }
}

const NOW: u64 = 1_800_000_000;

fn item() -> NoticeItem {
    NoticeItem {
        notice_id: "ntc-1".into(),
        to: "owner@example.net".into(),
        from: "notices@unsub.m.example.app".into(),
        project: "shop".into(),
        news: NoticeNews {
            held: 3,
            set_aside: 1,
            lost: 2,
            shut: true,
            mailboxes: vec![NoticeMailbox {
                address: "jo@shop.example".into(),
                held: 3,
                set_aside: 1,
            }],
            more_mailboxes: 4,
        },
        provider_tenant: NOTICE_TENANT.into(),
        configuration_set: NOTICE_TENANT.into(),
        lease_until: NOW + 900,
    }
}

#[test]
fn a_notice_says_all_of_it_without_a_link() {
    let t = words(&item());
    for part in [
        "project shop",
        "take no new mail",
        "2 letters we had accepted",
        "1 letter couldn't be delivered for 14 days",
        "3 letters couldn't be delivered yet",
        "jo@shop.example: 3 waiting, 1 set aside",
        "and 4 more mailboxes",
    ] {
        assert!(t.contains(part), "{part:?} is not in {t}");
    }
    assert!(!t.contains("://") && !t.contains('<'));
    // Only what there is.
    let mut quiet = item();
    quiet.news = NoticeNews {
        held: 1,
        ..Default::default()
    };
    let t = words(&quiet);
    assert!(t.contains("1 letter couldn't be delivered yet"));
    assert!(!t.contains("lost") && !t.contains("14 days") && !t.contains("no new mail"));
}

#[tokio::test(start_paused = true)]
async fn it_goes_to_the_owner_on_the_platforms_own_tenant_and_is_reported() {
    let server = Arc::new(Server::default());
    server.items.lock().unwrap().push(item());
    let backend = Arc::new(CaptureBackend::in_memory());
    let worker = NoticeWorker::new(server.clone(), backend.clone());
    worker.tick(NOW).await.unwrap();
    let sent = backend.captured();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].recipients, ["owner@example.net"]);
    assert_eq!(sent[0].provider_tenant, "prj-platform");
    let raw = String::from_utf8_lossy(&sent[0].raw).into_owned();
    assert!(raw.contains("Auto-Submitted: auto-generated") && !raw.contains("Reply-To"));
    for (kind, says) in [
        (Fail::Temporary, "failed ntc-1 false"),
        (Fail::Permanent, "failed ntc-1 true"),
    ] {
        backend.fail_next(1, kind);
        worker.tick(NOW).await.unwrap();
        assert_eq!(server.reports.lock().unwrap().last().unwrap(), says);
    }
    // Its lease is as good as over: another may have it already.
    worker.tick(NOW + 900 - LEASE_MARGIN).await.unwrap();
    assert_eq!(server.reports.lock().unwrap().len(), 3);
    assert_eq!(backend.captured().len(), 1);
}
