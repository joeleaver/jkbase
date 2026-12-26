//! What a mail server is asked in an upgrade, with a fake one at its ports.

use super::super::keeper::tests::{Rig, rig};
use super::*;
use jkbase_mail_admin::fake::{State, Vm};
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
    /// Nor to anything else.
    Hangs,
    /// Each call gets its answer, just in time; the letter is lost.
    Slow,
}

#[derive(Clone)]
struct Ports(&'static Vm, Letters);

impl Connect for Ports {
    type Stream = DuplexStream;
    async fn connect(&self, _: IpAddr, port: u16) -> Result<DuplexStream> {
        if self.1 == Letters::Hangs {
            std::future::pending().await
        }
        if self.1 == Letters::Slow {
            sleep(Duration::from_secs(9)).await;
        }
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
                Letters::Lost | Letters::Refused | Letters::Hangs | Letters::Slow => {}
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
    r.store.begin_mail_upgrade(&r.plane(), false, 1).unwrap();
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
    // All else is well, but it holds something else.
    let other = |state: &mut State| {
        let mut domain = state.domains.values().next().unwrap().clone();
        domain["id"] = "other".into();
        domain["name"] = "other.example".into();
        state.domains.insert("other".into(), domain);
    };
    other(&mut vm.state.lock().unwrap());
    let said = guest.check(&r.keeper, &r.plane(), &before).await;
    let said = said.unwrap_err().to_string();
    assert!(said.contains("other domains"), "{said}");
}

/// More than are looked at, from probes nobody cleaned up after.
#[tokio::test(start_paused = true)]
async fn old_letters_of_the_probe_dont_hide_the_new_one() {
    let (r, vm) = up().await;
    for _ in 0..900 {
        vm.state.lock().unwrap().letter(PROBE_ADDRESS, "old");
    }
    let guest = Guest(Ports(vm, Letters::Arrive));
    let before = guest.holds(&r.keeper, &r.plane()).await.unwrap();
    guest.check(&r.keeper, &r.plane(), &before).await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_slow_one_is_given_up_in_time_and_a_hung_one_with_its_vm() {
    let (r, vm) = up().await;
    let guest = Guest(Ports(vm, Letters::Slow));
    let before = guest.holds(&r.keeper, &r.plane()).await.unwrap();
    let begun = Instant::now();
    let said = guest.check(&r.keeper, &r.plane(), &before).await;
    let said = said.unwrap_err().to_string();
    assert!(said.contains("too long"), "{said}");
    assert!(begun.elapsed() <= ANSWERS_MOST + Duration::from_secs(1));

    let guest = Guest(Ports(vm, Letters::Hangs));
    let seen = r.plane();
    let ends = async {
        sleep(Duration::from_secs(1)).await;
        r.keeper.platform.lock().await.vm_states.clear();
    };
    let (said, ()) = tokio::join!(guest.holds(&r.keeper, &seen), ends);
    let said = said.unwrap_err().to_string();
    assert!(said.contains("went away"), "{said}");
}

/// Customers' calls and letters are for a plane that is `on`, whatever they were told it is.
#[tokio::test(start_paused = true)]
async fn an_ordinary_door_is_shut_while_it_is_upgraded() {
    let (r, vm) = up().await;
    let (plane, ports) = (r.plane(), Ports(vm, Letters::Arrive));
    let id = "shop.mail";
    let up = incarnation(&*r.keeper.platform.lock().await, id).unwrap();
    for (while_it_is, opens) in [(PlaneState::On, false), (PlaneState::Upgrading, true)] {
        let door = Door {
            platform: &r.keeper.platform,
            store: &r.store,
            plane: &plane,
            while_it_is,
            incarnation: up,
            until: Instant::now() + ANSWERS_MOST,
            port: HTTP_PORT,
            connect: &ports,
        };
        let dialled = jkbase_mail_admin::Dial::dial(&door).await;
        assert_eq!(dialled.is_ok(), opens, "{while_it_is:?}");
    }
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
