//! Notices about mail that waits for a mailbox: the server decides what is due and leases it to the
//! mail edge, which has the words and sends it (docs/managed-mailboxes-design.md §5.4). It goes to
//! the project owner's sign-in address, as jkbase's own mail on jkbase's own provider tenant.
//!
//! Only numbers, the project's name and its own mailboxes' addresses are in it, never a word of a
//! stranger's: no sender, no subject, no reason a mail server gave.

use serde::{Deserialize, Serialize};

pub const PATH_NOTICE_LEASE: &str = "/v1/notice/lease";
pub const PATH_NOTICE_SUBMITTED: &str = "/v1/notice/submitted";
pub const PATH_NOTICE_FAILED: &str = "/v1/notice/failed";

/// `notices@unsub.{suffix}` sends them. Mail to it is taken and discarded, as `confirm@`'s is.
pub const NOTICE_LOCAL: &str = "notices";
/// Their provider tenant and configuration set. A project's has its stream at the end, so none can
/// have this name; and the edge's credential may send for `prj-*` only.
pub const NOTICE_TENANT: &str = "prj-platform";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NoticeLeaseRequest {
    pub max: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct NoticeLease {
    pub items: Vec<NoticeItem>,
}

/// What a project's owner is to be told, all in one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NoticeItem {
    pub notice_id: String,
    pub to: String,
    pub from: String,
    pub project: String,
    #[serde(flatten)]
    pub news: NoticeNews,
    pub provider_tenant: String,
    pub configuration_set: String,
    /// Unix seconds: not sent after this, as the server may lease it again then.
    pub lease_until: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NoticeNews {
    /// Letters held that the owner hasn't heard of.
    pub held: u64,
    /// Letters set aside that the owner hasn't heard of.
    pub set_aside: u64,
    /// Letters lost on our side.
    pub lost: u64,
    /// The project's mailboxes take no new mail now.
    pub shut: bool,
    /// Whose `held` and `set_aside` these are: the first few.
    pub mailboxes: Vec<NoticeMailbox>,
    /// How many more mailboxes there are.
    pub more_mailboxes: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NoticeMailbox {
    pub address: String,
    pub held: u64,
    pub set_aside: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NoticeSubmitted {
    pub notice_id: String,
    pub provider_message_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NoticeFailed {
    pub notice_id: String,
    /// The provider refused it for good: it isn't tried again before the next one is due.
    pub permanent: bool,
}
