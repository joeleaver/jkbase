use super::*;
use crate::store::ExportState;

#[test]
fn a_whole_notice() {
    let e = MailboxExport {
        id: "export-1".into(),
        project_id: "a".into(),
        tenant_id: "t1".into(),
        mbx_id: "mbx-1".into(),
        mailbox_id: "mb-1".into(),
        address: "jo@a.example".into(),
        bucket: "secret-bucket".into(),
        key: "secret-key".into(),
        asked_unix: 1_800_000_000,
        state: ExportState::Done,
        ended_unix: Some(1_800_086_400),
        why: None,
        letters: 3,
        letter_bytes: 4,
        events: 0,
        contacts: 0,
        archive_bytes: 5,
        completing: true,
        noticed: None,
    };
    let is = export_notice(&e).unwrap();
    assert_eq!(export_notice(&e), Some(is.clone()), "the same each time");
    let is = String::from_utf8(is).unwrap();
    let should = "X-Jkbase-Auth: pass\r\n\
        Date: Sat, 16 Jan 2027 08:00:00 +0000\r\n\
        From: Mail delivery <postmaster@a.example>\r\n\
        To: <jo@a.example>\r\n\
        Subject: Your mailbox was copied into an archive\r\n\
        Message-ID: <export-1@a.example>\r\n\
        Auto-Submitted: auto-replied\r\n\
        MIME-Version: 1.0\r\n\
        Content-Type: text/plain; charset=us-ascii\r\n\
        Content-Transfer-Encoding: 7bit\r\n\r\n\
        The letters, calendars and contacts in your mailbox jo@a.example were\r\n\
        copied into an archive on 16 January 2027 at 08:00 UTC.\r\n\r\n";
    assert!(is.starts_with(should), "{is}");
    assert!(!is.contains("secret"), "{is}");
}
