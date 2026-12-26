//! What a mail server is asked in an upgrade, with a fake one at its ports.

use super::super::keeper::tests::{Rig, rig};
use super::*;
use jkbase_mail_admin::fake::Vm;
use std::net::IpAddr;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream};

/// What becomes of a letter.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Letters {
    Arrive,
    Refused,
    /// Taken, and never seen again.
    Lost,
    NoAnswer,
}

#[derive(Clone)]
struct Ports(&'static Vm, Letters);

impl Connect for Ports {
    type Stream = DuplexStream;
    async fn connect(&self, _: IpAddr, port: u16) -> Result<DuplexStream> {
        if port == HTTP_PORT {
            return self.0.dial_it().await;
        }
        let (ours, theirs) = tokio::io::duplex(4096);
        tokio::spawn(takes(theirs, self.0, self.1));
        Ok(ours)
    }
}

trait DialIt {
    async fn dial_it(&'static self) -> Result<DuplexStream>;
}
impl DialIt for Vm {
    async fn dial_it(&'static self) -> Result<DuplexStream> {
        jkbase_mail_admin::Dial::dial(&self).await
    }
}

async fn takes(line: DuplexStream, vm: &'static Vm, letters: Letters) -> Option<()> {
    let mut line = BufReader::new(line);
    let mut proxy = [0; 28];
    tokio::io::AsyncReadExt::read_exact(&mut line, &mut proxy)
        .await
        .ok()?;
    line.write_all(b"220 hi\r\n").await.ok()?;
    loop {
        let mut said = String::new();
        line.read_line(&mut said).await.ok().filter(|n| *n > 0)?;
        let answer: &[u8] = match said.get(..4)? {
            "RCPT" if letters == Letters::Refused => b"550 no\r\n",
            "DATA" => b"354 go\r\n",
            _ => b"250 ok\r\n",
        };
        line.write_all(answer).await.ok()?;
        if said.starts_with("DATA") {
            let mut text = String::new();
            while !text.ends_with("\r\n.\r\n") {
                line.read_line(&mut text).await.ok().filter(|n| *n > 0)?;
            }
            match letters {
                Letters::Arrive => drop(vm.state.lock().unwrap().letter(PROBE_ADDRESS, &text)),
                Letters::NoAnswer => std::future::pending().await,
                Letters::Lost | Letters::Refused => {}
            }
            line.write_all(b"250 ok\r\n").await.ok()?;
        }
    }
}

/// `shop`'s VM runs, for an upgrade that was just begun.
async fn up() -> (Rig, &'static Vm) {
    let r = rig();
    r.on().await;
    let slot = |o: u8| (format!("tap{o}"), format!("192.0.2.{o}"), format!("m{o}"));
    r.store.allocate_vm("shop.mail", "", &slot).unwrap();
    r.keeper
        .platform
        .lock()
        .await
        .vm_incarnations
        .commit("shop.mail");
    r.store.begin_mail_upgrade("shop", false, 1).unwrap();
    (r, Box::leak(Box::default()))
}

fn left(vm: &Vm) -> usize {
    vm.state
        .lock()
        .unwrap()
        .letters
        .values()
        .map(|l| l.len())
        .sum()
}

#[tokio::test(start_paused = true)]
async fn one_that_holds_the_same_and_takes_a_letter_passes() {
    let (r, vm) = up().await;
    let guest = Guest(Ports(vm, Letters::Arrive));
    let before = guest.holds(&r.keeper, &r.plane()).await.unwrap();
    guest.check(&r.keeper, &r.plane(), &before).await.unwrap();
    assert_eq!(left(vm), 0, "and the letter is deleted");
    // What it held isn't there.
    vm.state.lock().unwrap().domains.clear();
    assert!(guest.check(&r.keeper, &r.plane(), &before).await.is_err());
}

#[tokio::test(start_paused = true)]
async fn one_that_takes_no_letter_fails_in_time() {
    for letters in [Letters::Refused, Letters::Lost, Letters::NoAnswer] {
        let (r, vm) = up().await;
        let guest = Guest(Ports(vm, letters));
        let before = guest.holds(&r.keeper, &r.plane()).await.unwrap();
        let begun = Instant::now();
        assert!(guest.check(&r.keeper, &r.plane(), &before).await.is_err());
        assert!(begun.elapsed() <= ANSWERS_MOST + Duration::from_secs(1));
    }
}

/// The secret goes to the VM of the upgrade alone, as long as it is one.
#[tokio::test(start_paused = true)]
async fn nothing_is_asked_of_a_vm_that_is_another_or_down() {
    let (r, vm) = up().await;
    let guest = Guest(Ports(vm, Letters::Arrive));
    let seen = r.plane();
    r.store.revoke_mail("shop", "", 2).unwrap();
    assert!(guest.holds(&r.keeper, &seen).await.is_err());
    let calls = vm.calls.load(std::sync::atomic::Ordering::SeqCst);
    assert_eq!(calls, 0);

    let (r, vm) = up().await;
    r.keeper.platform.lock().await.vm_states.clear();
    let guest = Guest(Ports(vm, Letters::Arrive));
    let down = guest.holds(&r.keeper, &r.plane()).await.unwrap_err();
    assert!(down.to_string().contains("down"));
}
