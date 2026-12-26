//! Submission peer attestation (M3 hardening): the edge proves who is connected to the host
//! gateway's submission listener by handing jkbase-server the accepted socket itself, never an
//! address it read. The server reads the peer from the socket (`getsockname`, `getpeername`,
//! state, network namespace), closes its copy at once, and answers for that address only.
//!
//! Transport: a Unix stream socket beside the edge socket ([`attest_socket_path`]), with the same
//! gate (the server checks `SO_PEERCRED`). One exchange per connection: the edge sends one byte,
//! the op ([`ATTEST_GATEWAY`] or [`ATTEST_TICKET`]), carrying exactly one descriptor in an
//! `SCM_RIGHTS` message; the server answers one [`AttestResponse`] as JSON and closes. HTTP over
//! the Unix socket can't carry descriptors, hence the second socket.
//!
//! **Why a ticket.** A gateway send's `authorize` carries no address: it carries a ticket the
//! server minted for an attested socket ([`ATTEST_TICKET`]), single-use and short-lived, bound to
//! the address and to the allocation that held it then. The edge asks for one per message, as
//! its body ends, so every keyless send is backed by a connection that had just heard from the
//! address's current holder.

use crate::vm_role::VmRole;
use serde::{Deserialize, Serialize};
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};

/// Who is on this socket? The admission check before the banner. Answers without a ticket.
pub const ATTEST_GATEWAY: u8 = b'G';
/// The same, plus a ticket for one `authorize` ([`crate::mail_edge::AuthorizeRequest`]).
pub const ATTEST_TICKET: u8 = b'T';
/// Largest answer the server writes.
pub const MAX_ATTEST_RESPONSE: usize = 1024;
/// How long a ticket lives. The edge asks for one as the body ends (the server only attests a
/// socket that heard from its peer within seconds), before it waits up to 30 s for parse budget
/// and then calls `authorize`. A longer life costs nothing: a ticket is single-use and dies with
/// the allocation it names.
pub const TICKET_TTL_SECS: u64 = 90;

/// The submission listener's address: the bridge gateway (`tools/units/jkbase-mail-submission
/// .socket`). An attested socket's local end must be exactly this.
pub const SUBMISSION_ADDR: (Ipv4Addr, u16) = (Ipv4Addr::new(172, 16, 0, 1), 587);
/// Where tenant VMs live on the bridge (`tap::slot_identity`): an attested peer must be in it.
pub const SUBMISSION_PEERS: (Ipv4Addr, u8) = (Ipv4Addr::new(172, 16, 0, 0), 24);

/// The attestation socket for the edge socket at `edge`: same directory, `<name>.attest`, so
/// both ends derive it from the one path they're configured with.
pub fn attest_socket_path(edge: &Path) -> PathBuf {
    let mut name = edge.file_name().unwrap_or_default().to_os_string();
    name.push(".attest");
    edge.with_file_name(name)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "result", rename_all = "snake_case")]
pub enum AttestResponse {
    /// The socket is a live submission connection from `project_id`'s VM of `role`: its app VM,
    /// if the project can send now, or its mail VM. `ticket` on an [`ATTEST_TICKET`] ask only.
    Known {
        tenant_id: String,
        project_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ticket: Option<String>,
        /// Which of the project's VMs, and so which stream. Left out for the app VM. An edge
        /// that doesn't know the field takes a mail VM for an app's; `authorize` then refuses.
        #[serde(default, skip_serializing_if = "is_app")]
        role: VmRole,
    },
    /// Not a live submission connection, not a VM that may submit, or an app VM whose project
    /// can't send now.
    Unknown,
    /// Ours (the store, the ticket book full): try again.
    Unavailable,
}

fn is_app(role: &VmRole) -> bool {
    match role {
        VmRole::App => true,
        VmRole::Db | VmRole::Mail => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// App mail is byte for byte what it was, whichever side is older.
    #[test]
    fn an_app_vms_answer_is_unchanged() {
        let known = |role| AttestResponse::Known {
            tenant_id: "t".into(),
            project_id: "a".into(),
            ticket: None,
            role,
        };
        let old = r#"{"result":"known","tenant_id":"t","project_id":"a"}"#;
        assert_eq!(serde_json::to_string(&known(VmRole::App)).unwrap(), old);
        assert_eq!(
            serde_json::from_str::<AttestResponse>(old).unwrap(),
            known(VmRole::App)
        );
        let mail = serde_json::to_string(&known(VmRole::Mail)).unwrap();
        assert!(mail.contains(r#""role":"mail""#), "{mail}");
        assert_eq!(
            serde_json::from_str::<AttestResponse>(&mail).unwrap(),
            known(VmRole::Mail)
        );
    }

    #[test]
    fn the_attest_socket_sits_beside_the_edge_socket() {
        assert_eq!(
            attest_socket_path(Path::new("/run/jkbase/mail-edge/policy.sock")),
            PathBuf::from("/run/jkbase/mail-edge/policy.sock.attest")
        );
    }
}
