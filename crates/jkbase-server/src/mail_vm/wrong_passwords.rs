//! Hears from the mail VMs who gave them a wrong password at the mail ports (design §4.3), for
//! [`Standings`] to count. The host passes those sessions on unread, so it can't see one itself. It
//! also ends the sessions of a refused address that go on trying: the mail server's own limit on a
//! session starts anew when a client signs out in it.
//!
//! The VM isn't trusted. What it says is counted for the VM that was asked, by the host's own name
//! for it, and only if it is still the one that runs there; it may shut addresses out of itself.
//! Its answer is bounded in size and time, and all are asked side by side, so none holds up the
//! others' by more than that time.
//!
//! What a server start forgets: all of it. What the VMs told the server before isn't counted again.
//! What a VM's cold start forgets: what it hadn't been asked for yet, and what it notes before it is
//! first asked again, each at most a round's worth.

use crate::agent_client::agent_json;
use crate::platform::{PlatformState, VmLifecycle};
use crate::vm_identity::{VmRole, split_vm_id};
use futures_util::future::join_all;
use jkbase_common::mailbox::WrongPasswords;
use jkbase_proxy::mail_ports::AddressKey;
use jkbase_proxy::mail_ports::sessions::MailSessions;
use jkbase_proxy::mail_ports::standing::Standings;
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex;
use tokio::time::Instant;

/// An address may try a little more than it should in this time.
const EVERY: Duration = Duration::from_secs(2);
/// The agent's are half as long.
const LONGEST_BOOT_ID: usize = 64;

pub(crate) async fn run(
    platform: Arc<Mutex<PlatformState>>,
    standings: Arc<Standings>,
    sessions: Arc<MailSessions>,
) {
    let mut heard = Heard::default();
    loop {
        tokio::time::sleep(EVERY).await;
        heard.round(&platform, &standings, &sessions).await;
    }
}

/// How far each VM has been heard.
#[derive(Default)]
struct Heard(HashMap<String, Mark>);

#[derive(Debug, Clone, PartialEq, Eq)]
struct Mark {
    boot_id: String,
    seq: u64,
}

/// A mail VM to ask: its id, its address, which start of it this is.
type Running = (String, String, u64);

impl Heard {
    async fn round(
        &mut self,
        platform: &Mutex<PlatformState>,
        standings: &Standings,
        sessions: &MailSessions,
    ) {
        let running = {
            let plat = platform.lock().await;
            // One that sleeps keeps its mark: its agent goes on where it was.
            self.0.retain(|id, _| plat.vm_states.contains_key(id));
            running(&plat)
        };
        let answers = join_all(running.iter().map(|(id, ip, _)| {
            let since = self.0.get(id).map_or(0, |mark| mark.seq);
            let path = format!("/_jkbase/wrong-passwords?since={since}");
            async move { agent_json::<WrongPasswords>(ip, &path).await }
        }))
        .await;
        for ((id, _, incarnation), answer) in running.iter().zip(answers) {
            let Some(answer) = answer else { continue };
            // Asked without the lock: by now the address may be another VM's.
            let same = platform
                .lock()
                .await
                .vm_incarnations
                .is_current(id, *incarnation);
            if !same {
                continue;
            }
            let (now, clients) = (Instant::now(), self.news(id, answer));
            let mut times = HashMap::<AddressKey, u32>::new();
            for client in &clients {
                *times.entry(client.ip().into()).or_default() += 1;
            }
            for (who, times) in times {
                standings.wrong_passwords(id, who, times, now);
            }
            for client in clients {
                if standings.known(id, client.ip().into(), now).is_err() {
                    sessions.cut_client(id, client);
                }
            }
        }
    }

    /// Who is new in `answer`, once for each wrong password.
    fn news(&mut self, id: &str, answer: WrongPasswords) -> Vec<SocketAddr> {
        let WrongPasswords { boot_id, mut rows } = answer;
        let mut new = Vec::new();
        if boot_id.len() > LONGEST_BOOT_ID {
            return new;
        }
        rows.truncate(WrongPasswords::MAX_ROWS);
        let last = rows.iter().map(|r| r.seq).max().unwrap_or(0);
        match self.0.get_mut(id) {
            Some(mark) if mark.boot_id == boot_id => {
                let unheard = rows.iter().filter(|r| r.seq > mark.seq);
                new.extend(unheard.map(|r| r.client));
                mark.seq = mark.seq.max(last);
            }
            // It started anew and counts from 1: asked again in the next round, from there.
            Some(mark) => *mark = Mark { boot_id, seq: 0 },
            // Whatever is there may be from long ago, and counted by the server before this one.
            None => {
                self.0.insert(id.to_string(), Mark { boot_id, seq: last });
            }
        }
        new
    }
}

fn running(plat: &PlatformState) -> Vec<Running> {
    let mail = plat
        .vm_states
        .iter()
        .filter(|(id, state)| **state == VmLifecycle::Running && split_vm_id(id).1 == VmRole::Mail);
    mail.filter_map(|(id, _)| {
        let slot = plat.store.get_vm_allocation(id).ok()??;
        Some((id.clone(), slot.ip, plat.vm_incarnations.current(id)?))
    })
    .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use jkbase_common::mailbox::WrongPassword;
    use jkbase_control::store::Store;
    use std::net::IpAddr;
    use std::sync::Mutex as StdMutex;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::sync::watch;

    const SHOP: &str = "shop.mail";
    const BLOG: &str = "blog.mail";

    /// An agent that says whatever it is told to, once it is.
    struct Agent {
        addr: String,
        says: watch::Sender<Option<String>>,
        asked: Arc<StdMutex<Vec<String>>>,
    }

    impl Agent {
        async fn start() -> Agent {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap().to_string();
            let (says, told) = watch::channel(None);
            let agent = Agent {
                addr,
                says,
                asked: Arc::default(),
            };
            let asked = agent.asked.clone();
            tokio::spawn(async move {
                while let Ok((mut s, _)) = listener.accept().await {
                    let (mut told, asked) = (told.clone(), asked.clone());
                    tokio::spawn(async move {
                        let mut head = Vec::new();
                        while !head.ends_with(b"\r\n\r\n") {
                            head.push(s.read_u8().await.unwrap());
                        }
                        let head = String::from_utf8(head).unwrap();
                        let target = head.split(' ').nth(1).unwrap();
                        let path = &target[target.find("/_jkbase").unwrap()..];
                        asked.lock().unwrap().push(path.to_string());
                        let body: String = match told.wait_for(|b| b.is_some()).await {
                            Ok(body) => body.clone().unwrap(),
                            Err(_) => return,
                        };
                        let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {}", body.len());
                        let _ = s
                            .write_all(format!("{head}\r\n\r\n{body}").as_bytes())
                            .await;
                    });
                }
            });
            agent
        }

        /// Rows `seqs`, all of `address`.
        fn says(&self, boot_id: &str, seqs: impl IntoIterator<Item = u64>, address: &str) {
            let answer = answer(boot_id, seqs, address);
            self.says
                .send_replace(Some(serde_json::to_string(&answer).unwrap()));
        }

        fn last_asked(&self) -> String {
            self.asked
                .lock()
                .unwrap()
                .last()
                .cloned()
                .unwrap_or_default()
        }
    }

    fn answer(boot_id: &str, seqs: impl IntoIterator<Item = u64>, address: &str) -> WrongPasswords {
        let client = SocketAddr::new(address.parse().unwrap(), 4000);
        let rows = seqs.into_iter().map(|seq| WrongPassword { seq, client });
        WrongPasswords {
            boot_id: boot_id.into(),
            rows: rows.collect(),
        }
    }

    struct World {
        _dir: tempfile::TempDir,
        plat: Mutex<PlatformState>,
        standings: Standings,
        sessions: Arc<MailSessions>,
        heard: Heard,
    }

    impl World {
        /// These VMs run, at these agents.
        fn new(vms: &[(&str, &Agent)]) -> World {
            let dir = tempfile::tempdir().unwrap();
            let store = Store::open(&dir.path().join("s.redb")).unwrap();
            for (id, agent) in vms {
                let slot = |o: u8| (format!("tap{o}"), agent.addr.clone(), format!("m{o}"));
                store.allocate_vm(id, "", &slot).unwrap();
            }
            let mut plat = PlatformState::for_test(dir.path(), store);
            for (id, _) in vms {
                plat.vm_states.insert(id.to_string(), VmLifecycle::Running);
                plat.vm_incarnations.commit(id);
            }
            World {
                _dir: dir,
                plat: Mutex::new(plat),
                standings: Standings::new(&Default::default()),
                sessions: MailSessions::new(),
                heard: Heard::default(),
            }
        }

        async fn round(&mut self) {
            let (standings, sessions) = (&self.standings, &self.sessions);
            self.heard.round(&self.plat, standings, sessions).await;
        }

        async fn state(&self, id: &str, state: VmLifecycle) {
            self.plat.lock().await.vm_states.insert(id.into(), state);
        }

        /// How many more wrong passwords shut `address` out of `id`; 0: it is. Shuts it.
        fn left(&self, id: &str, address: &str) -> u32 {
            let (who, now) = (address.parse::<IpAddr>().unwrap().into(), Instant::now());
            let mut left = 0;
            while self.standings.known(id, who, now).is_ok() {
                self.standings.wrong_passwords(id, who, 1, now);
                left += 1;
            }
            left
        }
    }

    const A: &str = "192.0.2.7";

    #[tokio::test]
    async fn each_is_counted_once_and_for_the_vm_that_was_asked() {
        let (shop, blog) = (Agent::start().await, Agent::start().await);
        let mut w = World::new(&[(SHOP, &shop), (BLOG, &blog)]);
        shop.says("b", [], A);
        blog.says("b", [], A);
        w.round().await;
        assert_eq!(shop.last_asked(), "/_jkbase/wrong-passwords?since=0");
        shop.says("b", 1..=12, A);
        w.round().await;
        // An agent that says the old ones again, and one new.
        shop.says("b", 1..=13, A);
        w.round().await;
        w.round().await;
        assert_eq!(shop.last_asked(), "/_jkbase/wrong-passwords?since=13");
        assert_eq!(w.left(BLOG, A), 20);
        assert_eq!(w.left(SHOP, "192.0.2.8"), 20);
        assert_eq!(w.left(SHOP, A), 7);
    }

    #[tokio::test]
    async fn addresses_of_one_ipv6_range_are_one() {
        let shop = Agent::start().await;
        let mut w = World::new(&[(SHOP, &shop)]);
        shop.says("b", [], A);
        w.round().await;
        let mut both = answer("b", 1..=10, "2001:db8::1");
        both.rows
            .extend(answer("b", 11..=20, "2001:db8::ffff:2").rows);
        shop.says
            .send_replace(Some(serde_json::to_string(&both).unwrap()));
        w.round().await;
        assert_eq!(w.left(SHOP, "2001:db8::3"), 0);
        assert_eq!(w.left(SHOP, "2001:db8:0:1::3"), 20);
    }

    /// A new server doesn't know what the one before it counted; a new start of the VM counts anew.
    #[tokio::test]
    async fn restarts_of_either_side_count_nothing_twice() {
        let shop = Agent::start().await;
        let mut w = World::new(&[(SHOP, &shop)]);
        shop.says("b", 1..=19, A);
        w.round().await;
        shop.says("b", 1..=20, A);
        w.round().await;
        // Asleep, then awake from its snapshot: its agent goes on.
        w.state(SHOP, VmLifecycle::Hibernated).await;
        w.round().await;
        w.state(SHOP, VmLifecycle::Running).await;
        shop.says("b", 20..=22, A);
        w.round().await;
        // Its rows from 1 on are new ones, also those under the old mark.
        shop.says("c", 1..=4, A);
        w.round().await;
        w.round().await;
        assert_eq!(shop.last_asked(), "/_jkbase/wrong-passwords?since=0");
        assert_eq!(w.left(SHOP, A), 20 - 3 - 4);
    }

    #[tokio::test]
    async fn only_running_mail_vms_are_asked_and_the_gone_are_forgotten() {
        let (shop, app) = (Agent::start().await, Agent::start().await);
        let mut w = World::new(&[(SHOP, &shop), ("shop", &app)]);
        shop.says("b", [], A);
        w.round().await;
        assert!(app.last_asked().is_empty());
        assert_eq!(w.heard.0.len(), 1);
        for state in [
            VmLifecycle::Hibernated,
            VmLifecycle::Waking,
            VmLifecycle::Hibernating,
        ] {
            w.state(SHOP, state).await;
            w.round().await;
        }
        assert_eq!(shop.asked.lock().unwrap().len(), 1);
        assert_eq!(w.heard.0.len(), 1);
        w.plat.lock().await.vm_states.remove(SHOP);
        w.round().await;
        assert!(w.heard.0.is_empty());
    }

    /// A session can sign in, sign out and guess on, and the mail server never ends it.
    #[tokio::test]
    async fn a_session_that_goes_on_trying_ends_and_its_neighbours_stay() {
        let shop = Agent::start().await;
        let mut w = World::new(&[(SHOP, &shop)]);
        let client = |port| SocketAddr::new(A.parse().unwrap(), port);
        let guesses = w.sessions.open(SHOP, client(4000), 9, 9).unwrap();
        let neighbour = w.sessions.open(SHOP, client(4001), 9, 9).unwrap();
        let elsewhere = w.sessions.open(BLOG, client(4000), 9, 9).unwrap();
        shop.says("b", [], A);
        w.round().await;
        shop.says("b", 1..=19, A);
        w.round().await;
        assert!(!guesses.cut.is_cancelled(), "not refused yet");
        shop.says("b", 20..=20, A);
        w.round().await;
        assert!(guesses.cut.is_cancelled());
        // One more of those open since before: a single try is enough now.
        let late = w.sessions.open(SHOP, client(4000), 9, 9).unwrap();
        shop.says("b", 21..=21, A);
        w.round().await;
        assert!(late.cut.is_cancelled());
        assert!(!neighbour.cut.is_cancelled() && !elsewhere.cut.is_cancelled());
    }

    /// The address may be another VM's by the time the answer is there.
    #[tokio::test]
    async fn the_answer_of_a_vm_that_was_replaced_is_dropped() {
        let shop = Agent::start().await;
        let mut w = World::new(&[(SHOP, &shop)]);
        shop.says("b", [], A);
        w.round().await;
        shop.says.send_replace(None);
        let (plat, heard) = (&w.plat, &mut w.heard);
        let asked = shop.asked.clone();
        let replace = async {
            while asked.lock().unwrap().len() < 2 {
                tokio::task::yield_now().await;
            }
            plat.lock().await.vm_incarnations.commit(SHOP);
            shop.says("b", 1..=20, A);
        };
        // The one asked gets its answer only now: the agent holds it until it is replaced.
        tokio::join!(heard.round(plat, &w.standings, &w.sessions), replace);
        assert_eq!(w.left(SHOP, A), 20);
    }

    #[tokio::test]
    async fn a_silent_or_lying_vm_is_its_own_trouble() {
        let (shop, blog) = (Agent::start().await, Agent::start().await);
        let mut w = World::new(&[(SHOP, &shop), (BLOG, &blog)]);
        blog.says("b", [], A);
        shop.says("b", [], A);
        w.round().await;
        blog.says("b", 1..=5, A);
        let huge = format!(
            "{{\"boot_id\":\"b\",\"rows\":[{{\"seq\":9,\"client\":\"{A}:4000\"}}],\"x\":\"{}\"}}",
            "x".repeat(70_000)
        );
        let lies = [None, Some(String::new()), Some("[]".into()), Some(huge)];
        for lie in lies {
            shop.says.send_replace(lie);
            w.round().await;
        }
        let nothing = Mark {
            boot_id: "b".into(),
            seq: 0,
        };
        assert_eq!(w.heard.0[SHOP], nothing);
        assert_eq!(w.left(BLOG, A), 15);
    }

    #[test]
    fn what_a_vm_can_say_is_bounded() {
        let mut heard = Heard::default();
        let long = "b".repeat(LONGEST_BOOT_ID + 1);
        assert!(heard.news(SHOP, answer(&long, [1], A)).is_empty());
        assert!(heard.0.is_empty(), "not kept");
        assert!(heard.news(SHOP, answer("b", [], A)).is_empty());
        let news = heard.news(SHOP, answer("b", 1..=600, A));
        assert_eq!(news.len(), 512);
        // Going back doesn't make the old ones new.
        assert!(heard.news(SHOP, answer("b", [1], A)).is_empty());
        assert!(heard.news(SHOP, answer("b", [2, 512], A)).is_empty());
        // The end of the numbers: nothing more is heard of it until it starts anew.
        assert_eq!(heard.news(SHOP, answer("b", [u64::MAX], A)).len(), 1);
        assert!(heard.news(SHOP, answer("b", [u64::MAX, 0], A)).is_empty());
    }
}
