//! The host's own notices, on the same way into a VM as the letters.

use super::*;

const NOTICE: &[u8] = b"X-Jkbase-Auth: pass\r\nSubject: s\r\n\r\nIt failed.\r\n";

async fn notify(m: &Mail, says: Says, notice: &[u8]) -> Tried {
    let (plane, jo) = (m.r.plane("shop"), m.r.row("shop", "jo"));
    m.by(says, plain).notify(&plane, &jo, notice, times()).await
}

/// To the mailbox's own address, from nobody: whatever goes wrong with it, nobody is written to.
#[tokio::test]
async fn a_notice_wakes_the_vm_and_arrives_from_nobody() {
    let m = mail().await;
    (m.r.platform.lock().await.vm_states).insert(ID.into(), VmLifecycle::Hibernated);
    let tried = notify(&m, WELL, NOTICE).await;
    assert!(matches!(tried, Tried::Stored), "{tried:?}");
    assert_eq!(*m.r.woken.lock().unwrap(), [ID]);
    let letters = m.letters();
    let [heard] = &letters[..] else { panic!() };
    let should = format!(
        "LHLO localhost\r\nMAIL FROM:<>\r\nRCPT TO:<jo@shop.example>\r\nDATA\r\n\
         {HDR_SENT_TO}: jo@shop.example\r\n{}.\r\n",
        String::from_utf8_lossy(NOTICE)
    );
    assert!(heard.ends_with(&should), "{heard}");
}

#[tokio::test]
async fn a_notice_that_isnt_taken_isnt_called_stored() {
    let m = mail().await;
    const LATER: Says = &["220 hi\r\n", "250 hi\r\n", "250 ok\r\n", "450 later\r\n"];
    is_held(&notify(&m, LATER, NOTICE).await, HeldWhy::Failed, "450");
    is_no_vm(&notify(&m, &["554 no\r\n"], NOTICE).await, "554");
    let bad = notify(&m, WELL, b"a\nb").await;
    assert!(matches!(bad, Tried::NotThisOne(_)), "{bad:?}");
    let heard = m.letters().len();

    // Full, as the VM says now.
    let quota = m.r.row("shop", "jo").quota_bytes;
    m.edit(|a| a["usedDiskQuota"] = quota.into());
    is_held(&notify(&m, WELL, NOTICE).await, HeldWhy::NoRoom, "room");
    m.edit(|a| a["usedDiskQuota"] = 0.into());

    // Deleted since the notice was read from the store.
    let (plane, jo) = (m.r.plane("shop"), m.r.row("shop", "jo"));
    let gone =
        m.r.store
            .delete_mailbox("shop", by("t1"), "jo@shop.example", 1);
    gone.unwrap().unwrap();
    let tried = m.by(WELL, plain).notify(&plane, &jo, NOTICE, times()).await;
    is_held(&tried, HeldWhy::Failed, "takes no mail");
    assert_eq!(m.letters().len(), heard);
}

/// Whose fault it is, by how far the talk came: the notice's own once the VM has taken the mailbox,
/// so that the mailbox's others still go.
#[tokio::test]
async fn a_refusal_is_the_notices_or_the_mailboxs() {
    const NO_BOX: Says = &["220 hi\r\n", "250 hi\r\n", "250 ok\r\n", "550 no\r\n"];
    const NO_DATA: Says = &[NO_BOX[0], NO_BOX[1], NO_BOX[2], "250 ok\r\n", "451 no\r\n"];
    const LATER: Says = &[
        NO_BOX[0],
        NO_BOX[1],
        NO_BOX[2],
        "250 ok\r\n",
        "354 go\r\n",
        "452 no\r\n",
    ];
    const NEVER: Says = &[
        NO_BOX[0],
        NO_BOX[1],
        NO_BOX[2],
        "250 ok\r\n",
        "354 go\r\n",
        "554 no\r\n",
    ];
    let m = mail().await;
    is_held(&notify(&m, NO_BOX, NOTICE).await, HeldWhy::Refused, "550");
    for (says, code) in [(NO_DATA, "451"), (LATER, "452"), (NEVER, "554")] {
        let tried = notify(&m, says, NOTICE).await;
        assert!(
            matches!(&tried, Tried::NotThisOne(why) if why.contains(code)),
            "{tried:?}"
        );
    }
}
