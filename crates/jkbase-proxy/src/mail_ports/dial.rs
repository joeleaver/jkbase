//! A connection to a project's mail VM, and to nobody else.
//!
//! An address is a VM's only while that VM runs: a mail server that isn't listening yet is tried
//! again and again, and meanwhile the VM can stop and its address go to another project's. That
//! one would be told who the client is, and then the password. So no byte goes out before the
//! platform has said, AFTER the connection stood, that the same VM still runs at that address.

use super::MailBackend;
use std::io::ErrorKind;
use std::net::IpAddr;
use std::time::Duration;
use tokio::net::TcpStream;

/// Between attempts at a VM whose mail server isn't listening yet.
const RETRY: Duration = Duration::from_millis(100);

/// Connect to `vm_id`, which the caller has woken, starting over if another VM takes its place.
/// Nothing has been sent on what this returns. No time limit of its own: the caller sets one.
///
/// What happens to the VM after the answer is [`super::sessions::MailSessions::cut_vm`]'s to tell,
/// so the caller must hold its slot BEFORE it calls this, and watch the slot's `cut` from then on.
pub(crate) async fn dial(
    backend: &dyn MailBackend,
    vm_id: &str,
    port: u16,
) -> Result<TcpStream, &'static str> {
    loop {
        // Before the first attempt, so that "the same VM" covers all of them.
        let vm = backend.running(vm_id).await;
        let vm = vm.ok_or("the mail VM stopped")?;
        let address: IpAddr = vm.address.parse().map_err(|_| "no address")?;
        let stream = loop {
            match TcpStream::connect((address, port)).await {
                Err(e) if e.kind() == ErrorKind::ConnectionRefused => {
                    tokio::time::sleep(RETRY).await;
                }
                other => break other.map_err(|_| "the mail VM can't be reached")?,
            }
        };
        match backend.running(vm_id).await {
            Some(now) if now == vm => return Ok(stream),
            Some(_) => {}
            None => return Err("the mail VM stopped"),
        }
        drop(stream);
        // Not merely found again: a wake also says whether its clients may be let in.
        let woken = backend.wake(vm_id).await;
        woken.map_err(|_| "the mail VM didn't wake")?;
    }
}
