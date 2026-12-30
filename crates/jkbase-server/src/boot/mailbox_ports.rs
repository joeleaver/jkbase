//! The managed mailboxes' client ports (993, 465, 587; docs/mailbox-client-ports.md): their
//! sockets, their certificate, and what a mail name leads to, there and for calendars and contacts
//! on the public HTTPS port. Off unless `--mailbox-ports`.
//!
//! Nothing here stops the server from booting: a port that can't be had is logged and stays
//! closed, since web hosting must not go down for mail.

use super::Planes;
use crate::cli::Args;
use crate::platform::{PlatformState, VmLifecycle};
use crate::socket_activation;
use crate::vm_identity::{VmRole, split_vm_id, vm_id};
use crate::wake::app_wake_callback;
use async_trait::async_trait;
use jkbase_common::mailbox::{HTTP_PORT, IMAP_PORT, SUBMISSION_PORT};
use jkbase_control::store::{MailboxPlane, PlaneState, Store};
use jkbase_proxy::mail_dav::{DavLimits, MailDavConfig};
use jkbase_proxy::mail_ports::sessions::MailSessions;
use jkbase_proxy::mail_ports::standing::Standings;
use jkbase_proxy::mail_ports::{
    MailBackend, MailLimits, MailLookup, MailPort, MailPortsConfig, MailRoute, RunningVm, serve,
};
use jkbase_proxy::tls::CertManager;
use jkbase_proxy::{ActivityTracker, WakeCallback, WakeError};
use std::net::{Ipv4Addr, TcpListener};
use std::sync::Arc;
use tokio::sync::Mutex;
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

/// What the ports, calendars and contacts know of their clients together: a cut ends the sessions of
/// both, and wrong passwords at either are one count.
pub(crate) struct Clients {
    sessions: Arc<MailSessions>,
    standings: Arc<Standings>,
}

impl Default for Clients {
    fn default() -> Self {
        Clients {
            sessions: MailSessions::new(),
            standings: Arc::new(Standings::new(&DavLimits::default())),
        }
    }
}

pub(crate) fn start(
    args: &Args,
    planes: &Planes,
    store: &Store,
    activity: &ActivityTracker,
    certs: Option<&Arc<CertManager>>,
    clients: Clients,
    shutdown: &CancellationToken,
) -> MailboxPorts {
    let Clients {
        sessions,
        standings,
    } = clients;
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
    // Calendars and contacts need it too, whatever becomes of the ports.
    certs.enable_mail_cert();
    let listeners = listeners(
        &args.mailbox_port_numbers,
        socket_activation::activated(),
        socket_activation::take_listener,
    );
    if listeners.is_empty() {
        return closed(sessions);
    }
    info!("mail client ports on");
    // Calendars and contacts tell of theirs themselves.
    let hears = crate::mail_vm::wrong_passwords::run(
        planes.platform.clone(),
        standings.clone(),
        sessions.clone(),
    );
    tokio::spawn(hears);
    let config = MailPortsConfig {
        domain: args.domain.clone(),
        imap_tls: certs.mail_server_config(b"imap"),
        smtp_tls: certs.mail_server_config(b"smtp"),
        backend: planes_backend(planes, store),
        sessions: sessions.clone(),
        standings,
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

/// Calendars and contacts, for the public proxy: with the ports, or not at all.
pub(crate) fn dav(
    args: &Args,
    planes: &Planes,
    store: &Store,
    certs: Option<&Arc<CertManager>>,
    clients: &Clients,
) -> Option<MailDavConfig> {
    // Without TLS the passwords would cross the internet as they are.
    let certs = certs.filter(|_| args.mailbox_ports)?;
    Some(MailDavConfig {
        names: certs.mail_names(),
        backend: planes_backend(planes, store),
        sessions: clients.sessions.clone(),
        standings: clients.standings.clone(),
        limits: DavLimits::default(),
        vm_port: HTTP_PORT,
    })
}

fn planes_backend(planes: &Planes, store: &Store) -> Arc<dyn MailBackend> {
    // Wakes by VM id, whatever its role.
    let wake = app_wake_callback(
        planes.platform.clone(),
        planes.routing.clone(),
        planes.domains.clone(),
        planes.shipper.clone(),
    );
    backend(store.clone(), planes.platform.clone(), wake)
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

/// What the ports ask: the store for a name, `platform` and `wake` for its VM.
pub(crate) fn backend(
    store: Store,
    platform: Arc<Mutex<PlatformState>>,
    wake: WakeCallback,
) -> Arc<dyn MailBackend> {
    Arc::new(Backend {
        store,
        platform,
        wake,
    })
}

struct Backend {
    store: Store,
    platform: Arc<Mutex<PlatformState>>,
    wake: WakeCallback,
}

impl Backend {
    fn at(&self, plane: anyhow::Result<Option<MailboxPlane>>) -> MailLookup {
        match plane {
            // Somebody lost a way in, and the VM may still let them: nobody gets to it before it
            // has done so. Unreadable counts as that.
            Ok(Some(plane)) if self.store.mail_sign_in_shut(&plane.mbx_id).unwrap_or(true) => {
                match lookup(Some(plane)) {
                    MailLookup::Serve(_) => MailLookup::TryAgain,
                    other => other,
                }
            }
            Ok(plane) => lookup(plane),
            Err(e) => {
                warn!(error = %e, "mail name not looked up");
                MailLookup::TryAgain
            }
        }
    }
}

#[async_trait]
impl MailBackend for Backend {
    fn find(&self, mbx_id: &str) -> MailLookup {
        self.at(self.store.mailbox_plane_named(mbx_id))
    }

    fn find_readable(&self, name: &str) -> MailLookup {
        let leads = self.store.mailbox_server_name(name);
        // Nobody signs in by a name before it is on record as used, and so kept from the domain's
        // next owner. Calendars could come by one early, with a website's wildcard certificate.
        self.at(leads.map(|l| l.filter(|l| l.name.used).map(|l| l.plane)))
    }

    async fn wake(&self, vm_id: &str) -> Result<String, WakeError> {
        let ip = (self.wake)(vm_id.to_string()).await?;
        // Since this session was let through, a cold start may have brought back what was taken away
        // and shut the ports for it (`Store::mail_vm_starts_cold`), or the plane isn't on any more:
        // a restored disk takes no letter before its hold is over.
        let plane = self.store.mailbox_plane(split_vm_id(vm_id).0);
        let open = plane.and_then(|p| match p {
            Some(p) if p.state == PlaneState::On => Ok(!self.store.mail_sign_in_shut(&p.mbx_id)?),
            Some(_) | None => Ok(false),
        });
        match open {
            Ok(true) => Ok(ip),
            Ok(false) | Err(_) => Err(WakeError::Unavailable("mail is closed for now".into())),
        }
    }

    async fn running(&self, vm_id: &str) -> Option<RunningVm> {
        // Not from the routing table: a mail VM is never in it (`vm_identity::proxy_routed`).
        let plat = self.platform.lock().await;
        if plat.vm_states.get(vm_id) != Some(&VmLifecycle::Running) {
            return None;
        }
        // The last question before a connection is handed on (`mail_ports::dial`): one that was
        // accepted while the plane was on must not end in a VM of the hold that began since.
        let plane = plat.store.mailbox_plane(split_vm_id(vm_id).0).ok()??;
        if plane.state != PlaneState::On {
            return None;
        }
        let alloc = plat.store.get_vm_allocation(vm_id).ok().flatten();
        Some(RunningVm {
            address: alloc?.ip,
            incarnation: plat.vm_incarnations.current(vm_id)?,
        })
    }
}

fn lookup(plane: Option<MailboxPlane>) -> MailLookup {
    let Some(plane) = plane else {
        return MailLookup::Unknown;
    };
    match plane.state {
        // `shut` is about mail arriving, not about reading it.
        PlaneState::On => MailLookup::Serve(MailRoute {
            vm_id: vm_id(&plane.project_id, VmRole::Mail),
            project_id: plane.project_id,
        }),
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
            disk_made: true,
            disk_made_unix: None,
            layer: None,
            settings_version: 0,
            reserved_mem_mib: 0,
            shut: true,
            silent: None,
            upgrade: None,
            restore: None,
            max_mailboxes: 1,
            created_unix: 0,
        }
    }

    #[test]
    fn only_mail_that_is_on_is_served_by_the_projects_mail_vm() {
        let of = |state| lookup(Some(plane(state)));
        let route = MailRoute {
            project_id: "shop".into(),
            vm_id: "shop.mail".into(),
        };
        assert_eq!(of(PlaneState::On), MailLookup::Serve(route));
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
        assert_eq!(lookup(None), MailLookup::Unknown);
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
