//! The managed mailboxes' client ports (993, 465, 587; docs/mailbox-client-ports.md): their
//! sockets, their certificate, and what a mail name leads to. Off unless `--mailbox-ports`.
//!
//! Nothing here stops the server from booting: a port that can't be had is logged and stays
//! closed, since web hosting must not go down for mail.

use super::Planes;
use crate::cli::Args;
use crate::socket_activation;
use crate::wake::app_wake_callback;
use async_trait::async_trait;
use jkbase_common::mailbox::{IMAP_PORT, SUBMISSION_PORT};
use jkbase_control::store::{MailboxPlane, PlaneState, Store};
use jkbase_proxy::mail_ports::sessions::MailSessions;
use jkbase_proxy::mail_ports::{
    MailBackend, MailLimits, MailLookup, MailPort, MailPortsConfig, MailRoute, serve,
};
use jkbase_proxy::tls::CertManager;
use jkbase_proxy::{ActivityTracker, WakeCallback, WakeError};
use std::net::{Ipv4Addr, TcpListener};
use std::sync::Arc;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::{error, info, warn};

/// The ports in the order of `--mailbox-port-numbers`, each with its systemd socket's
/// `FileDescriptorName=`.
const PORTS: [(MailPort, &str); 3] = [
    (MailPort::Imaps, "mailbox-imaps"),
    (MailPort::Submissions, "mailbox-submissions"),
    (MailPort::Submission, "mailbox-submission"),
];

pub(crate) struct MailboxPorts {
    /// What holds a mail VM awake, and what ends its sessions ([`MailSessions::cut_vm`]).
    pub(crate) sessions: Arc<MailSessions>,
    /// Done once the ports have drained; at once if they are off.
    pub(crate) serving: JoinHandle<()>,
}

pub(crate) fn start(
    args: &Args,
    planes: &Planes,
    store: &Store,
    activity: &ActivityTracker,
    certs: Option<&Arc<CertManager>>,
    shutdown: &CancellationToken,
) -> MailboxPorts {
    let sessions = MailSessions::new();
    let closed = |sessions| MailboxPorts {
        sessions,
        serving: tokio::spawn(async {}),
    };
    if !args.mailbox_ports {
        for (_, name) in PORTS {
            if socket_activation::take_listener(name).is_some() {
                warn!(
                    name,
                    "systemd holds a mail client port, but --mailbox-ports is off: its clients wait for nothing"
                );
            }
        }
        return closed(sessions);
    }
    let Some(certs) = certs else {
        error!("--mailbox-ports needs --tls: the mail client ports stay closed");
        return closed(sessions);
    };
    let listeners = listeners(
        &args.mailbox_port_numbers,
        socket_activation::activated(),
        socket_activation::take_listener,
    );
    if listeners.is_empty() {
        return closed(sessions);
    }
    certs.enable_mail_cert();
    info!(
        "mail client ports on; no project has a mail VM in this version, so every name is refused"
    );
    let config = MailPortsConfig {
        domain: args.domain.clone(),
        imap_tls: certs.mail_server_config(b"imap"),
        smtp_tls: certs.mail_server_config(b"smtp"),
        backend: Arc::new(Backend {
            store: store.clone(),
            // Wakes by VM id, whatever its role.
            wake: app_wake_callback(
                planes.platform.clone(),
                planes.routing.clone(),
                planes.domains.clone(),
                planes.shipper.clone(),
            ),
        }),
        sessions: sessions.clone(),
        activity: Some(activity.clone()),
        limits: MailLimits::default(),
        vm_imap_port: IMAP_PORT,
        vm_submission_port: SUBMISSION_PORT,
    };
    MailboxPorts {
        sessions,
        serving: tokio::spawn(serve(config, listeners, shutdown.clone())),
    }
}

/// The ports that can be had: from systemd if it started us with sockets, else bound here.
fn listeners(
    numbers: &[u16],
    activated: bool,
    take: impl Fn(&str) -> Option<TcpListener>,
) -> Vec<(MailPort, tokio::net::TcpListener)> {
    if numbers.len() != PORTS.len() {
        error!("--mailbox-port-numbers takes three ports: the mail client ports stay closed");
        return Vec::new();
    }
    let mut out = Vec::new();
    for ((port, name), number) in PORTS.into_iter().zip(numbers) {
        let std = if activated {
            // Not bound here instead: where systemd holds the port that fails, and where it
            // doesn't, the port would refuse connections at every restart.
            take(name).ok_or_else(|| anyhow::anyhow!("no socket named {name} from systemd"))
        } else {
            bind(*number)
        };
        match std.and_then(|l| Ok(tokio::net::TcpListener::from_std(l)?)) {
            Ok(l) => out.push((port, l)),
            Err(e) => error!(?port, error = %e, "mail client port stays closed"),
        }
    }
    out
}

fn bind(port: u16) -> anyhow::Result<TcpListener> {
    let l = TcpListener::bind((Ipv4Addr::UNSPECIFIED, port))?;
    l.set_nonblocking(true)?;
    Ok(l)
}

struct Backend {
    store: Store,
    wake: WakeCallback,
}

#[async_trait]
impl MailBackend for Backend {
    fn find(&self, mbx_id: &str) -> MailLookup {
        match self.store.mailbox_plane_named(mbx_id) {
            Ok(plane) => lookup(plane, mail_vm_of),
            Err(e) => {
                warn!(error = %e, "mail name not looked up");
                MailLookup::TryAgain
            }
        }
    }

    async fn wake(&self, vm_id: &str) -> Result<String, WakeError> {
        (self.wake)(vm_id.to_string()).await
    }
}

/// The id of the project's mail VM. `None`: VMs have no mail role in this version
/// ([`jkbase_common::vm_role::VmRole`]), so there is none to connect to.
fn mail_vm_of(_project_id: &str) -> Option<String> {
    None
}

fn lookup(plane: Option<MailboxPlane>, vm_of: impl Fn(&str) -> Option<String>) -> MailLookup {
    let Some(plane) = plane else {
        return MailLookup::Unknown;
    };
    match plane.state {
        // `shut` is about mail arriving, not about reading it.
        PlaneState::On => match vm_of(&plane.project_id) {
            Some(vm_id) => MailLookup::Serve(MailRoute {
                project_id: plane.project_id,
                vm_id,
            }),
            None => MailLookup::TryAgain,
        },
        PlaneState::Starting | PlaneState::Upgrading | PlaneState::Failed | PlaneState::Unknown => {
            MailLookup::TryAgain
        }
        PlaneState::Off | PlaneState::Revoked => MailLookup::Unknown,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    fn plane(state: PlaneState) -> MailboxPlane {
        MailboxPlane {
            mbx_id: "mbx-0a".into(),
            project_id: "shop".into(),
            tenant_id: "t".into(),
            generation: "g".into(),
            state,
            state_seq: 0,
            failure: None,
            vm_recorded: true,
            layer: None,
            settings_version: 0,
            reserved_mem_mib: 0,
            shut: true,
            max_mailboxes: 1,
            created_unix: 0,
        }
    }

    #[test]
    fn only_mail_that_is_on_is_served_and_only_where_there_is_a_vm() {
        let vm = |p: &str| Some(format!("{p}.mail"));
        let of = |state| lookup(Some(plane(state)), vm);
        let route = MailRoute {
            project_id: "shop".into(),
            vm_id: "shop.mail".into(),
        };
        assert_eq!(of(PlaneState::On), MailLookup::Serve(route));
        assert_eq!(
            lookup(Some(plane(PlaneState::On)), |_| None),
            MailLookup::TryAgain
        );
        for later in [
            PlaneState::Starting,
            PlaneState::Upgrading,
            PlaneState::Failed,
            PlaneState::Unknown,
        ] {
            assert_eq!(of(later), MailLookup::TryAgain, "{later:?}");
        }
        for never in [PlaneState::Off, PlaneState::Revoked] {
            assert_eq!(of(never), MailLookup::Unknown, "{never:?}");
        }
        assert_eq!(lookup(None, vm), MailLookup::Unknown);
    }

    #[test]
    fn the_ports_are_off_unless_asked_for() {
        let args = |more: &[&str]| {
            let base = ["jkbase-server", "--fc-dir", "/fc", "--agent-bin", "/agent"];
            Args::try_parse_from(base.iter().chain(more)).unwrap()
        };
        assert!(!args(&[]).mailbox_ports);
        assert_eq!(args(&[]).mailbox_port_numbers, [993, 465, 587]);
        let on = args(&["--mailbox-ports", "--mailbox-port-numbers", "1,2,3"]);
        assert!(on.mailbox_ports);
        assert_eq!(on.mailbox_port_numbers, [1, 2, 3]);
    }

    /// systemd's sockets by name; one it didn't pass stays closed, is never bound here, and
    /// doesn't take the others with it.
    #[tokio::test]
    async fn a_socket_systemd_didnt_pass_stays_closed() {
        let free = bind(0).unwrap().local_addr().unwrap().port();
        let got = listeners(&[free, free, free], true, |name| {
            (name != "mailbox-submissions").then(|| bind(0).unwrap())
        });
        let ports: Vec<_> = got.iter().map(|(p, _)| *p).collect();
        assert_eq!(ports, [MailPort::Imaps, MailPort::Submission]);
        assert!(
            got.iter()
                .all(|(_, l)| l.local_addr().unwrap().port() != free)
        );

        assert_eq!(listeners(&[0, 0, 0], false, |_| None).len(), 3);
        assert!(listeners(&[0, 0], false, |_| None).is_empty());
    }
}
