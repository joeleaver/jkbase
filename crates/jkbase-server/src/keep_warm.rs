//! What holds a VM awake, asked by **VM id**: the one answer for the idle loop and for the re-check
//! a hibernate makes under the platform lock.

use crate::vm_identity::{VmRole, split_vm_id};
use jkbase_proxy::db_relay::DbRelayRegistry;
use jkbase_proxy::l4_plane::L4Plane;
use jkbase_proxy::mail_ports::sessions::MailSessions;
use std::sync::Arc;

/// Whether something live holds VM `vm_id` awake, however long it has been silent. `None` for a
/// plane that isn't running, or that the caller lets the hibernate win over.
///
/// The database and L4 registries count per project, for their own caps; which of a project's VMs
/// a count holds is decided here, per role. Mail sessions are counted by the VM that serves them.
/// A role's traffic must hold only the VMs that serve it.
pub(crate) fn held_awake(
    vm_id: &str,
    db_relays: Option<&Arc<DbRelayRegistry>>,
    l4_plane: Option<&Arc<L4Plane>>,
    mail: Option<&Arc<MailSessions>>,
) -> bool {
    // An idle mail program is silent for up to 29 minutes at a time.
    mail.is_some_and(|m| m.conn_count(vm_id) > 0)
        || held_by(
            vm_id,
            |project| db_relays.map_or(0, |r| r.conn_count(project)),
            |project| l4_plane.map_or(0, |p| p.conn_count(project)),
        )
}

fn held_by(
    vm_id: &str,
    db_relays_of: impl Fn(&str) -> usize,
    l4_flows_of: impl Fn(&str) -> usize,
) -> bool {
    let (project, role) = split_vm_id(vm_id);
    match role {
        // An app and its dedicated database are held together, by both kinds:
        // - §5: a LIVE managed-DB relay. A realtime subscription can be open but byte-silent, so
        //   last-byte activity alone would scale the VM to zero out from under it.
        // - §3(d): an ESTABLISHED L4 flow. PROVISIONAL (unpromoted, spoofable) flows deliberately
        //   do NOT count: they carry their own 5s timeout, and a spoof flood that never
        //   establishes would hold the VM for the full idle timeout (P0-L4-12). When established
        //   flows drain, the count goes to 0 and the VM sleeps on the normal idle path.
        VmRole::App | VmRole::Db => db_relays_of(project) > 0 || l4_flows_of(project) > 0,
        // Neither is its traffic: a database client must not keep the project's mail VM up.
        VmRole::Mail => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn count(of: &'static str) -> impl Fn(&str) -> usize {
        move |project| usize::from(project == of)
    }

    /// An app and its dedicated database sleep and stay awake together, whichever of the two
    /// kinds of connection there is; nobody else's does anything for them.
    #[test]
    fn a_connection_holds_the_vms_that_serve_it_and_no_others() {
        let none = |_: &str| 0;
        for role in VmRole::ALL {
            let id = crate::vm_identity::vm_id("shop", *role);
            let (by_relay, by_flow) = match role {
                VmRole::App | VmRole::Db => (true, true),
                VmRole::Mail => (false, false),
            };
            assert_eq!(held_by(&id, count("shop"), none), by_relay, "{id}: relay");
            assert_eq!(held_by(&id, none, count("shop")), by_flow, "{id}: flow");
            assert!(!held_by(&id, none, none), "{id}: nothing live");
            for other in ["shop-db", "sho", "shop2"] {
                assert!(!held_by(&id, count(other), count(other)), "{id}: {other}");
            }
        }
    }

    #[test]
    fn a_live_relay_holds_until_it_ends_and_a_plane_left_out_holds_nothing() {
        let relays = DbRelayRegistry::new();
        let (guard, _cancel) = relays.try_register("shop", None, "k", 8, 0, 0).unwrap();
        for id in ["shop", "shop.db"] {
            assert!(held_awake(id, Some(&relays), None, None), "{id}");
            assert!(!held_awake(id, None, None, None), "{id}: a plane left out");
        }
        assert!(!held_awake("other.db", Some(&relays), None, None));
        drop(guard);
        for id in ["shop", "shop.db"] {
            assert!(!held_awake(id, Some(&relays), None, None), "{id}: ended");
        }
    }

    /// A mail program open all day holds the mail VM, not the app and database beside it, and
    /// their connections don't hold the mail VM.
    #[test]
    fn a_mail_session_holds_exactly_the_vm_it_is_on() {
        let mail = MailSessions::new();
        let from: std::net::IpAddr = "192.0.2.1".parse().unwrap();
        let session = mail.open("shop.mail", from.into(), 9, 9).unwrap();
        let held = |id| held_awake(id, None, None, Some(&mail));
        assert!(held("shop.mail"));
        for other in ["shop", "shop.db", "blog.mail"] {
            assert!(!held(other), "{other}");
        }
        assert!(!held_awake("shop.mail", None, None, None));
        drop(session);
        assert!(!held("shop.mail"), "ended");
    }
}
