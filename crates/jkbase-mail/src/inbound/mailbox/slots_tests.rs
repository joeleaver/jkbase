use super::*;
use crate::inbound::schedule::SERVER_REST;

const S: Duration = Duration::from_secs(1);

struct Bench {
    s: Slots,
    now: Instant,
    n: u32,
}

fn to(vm: &str, mailbox: &str) -> MailboxTarget {
    MailboxTarget {
        mbx_id: vm.into(),
        mailbox_id: mailbox.into(),
    }
}

impl Bench {
    fn new() -> Self {
        Self {
            s: Slots::default(),
            now: Instant::now(),
            n: 0,
        }
    }

    /// `letters` for each of the first `mailboxes` of a VM.
    fn mail(&mut self, tenant: &str, vm: &str, mailboxes: usize, letters: usize) {
        for m in 0..mailboxes {
            for _ in 0..letters {
                self.n += 1;
                let (id, m) = (format!("in_{:05}", self.n), format!("m{m}"));
                self.s.add_missing(&id, &to(vm, &m), tenant.into(), 5);
            }
        }
    }

    fn pick(&mut self) -> Option<Claim> {
        self.s.pick(self.now, 10)
    }

    fn all(&mut self) -> Vec<Claim> {
        std::iter::from_fn(|| self.pick()).collect()
    }

    fn done(&mut self, c: &Claim) {
        self.s
            .finish(c, Outcome::settled(Server::Answered), self.now);
    }

    /// Slow, and due again at once.
    fn hung(&mut self, c: &Claim, rest: Duration) {
        let out = Outcome::requeue(5, rest, Server::Silent);
        self.s.finish(c, out, self.now);
    }
}

fn firsts(claims: &[Claim]) -> usize {
    claims.iter().filter(|c| c.first).count()
}

fn vms(claims: &[Claim]) -> Vec<&str> {
    claims.iter().map(|c| c.mailbox.mbx_id.as_str()).collect()
}

/// Whatever 31 VMs take, alone or as one tenant's, the next one's first slot is free.
#[test]
fn a_first_slot_is_nobody_elses() {
    for one_tenant in [false, true] {
        let mut b = Bench::new();
        for i in 0..FIRST - 1 {
            let t = if one_tenant { 0 } else { i };
            b.mail(&format!("t{t}"), &format!("vm{i}"), 5, 3);
        }
        let out = b.all();
        assert_eq!(firsts(&out), FIRST - 1);
        let extra = if one_tenant { EXTRA_PER_TENANT } else { EXTRA };
        assert_eq!(out.len(), FIRST - 1 + extra);
        b.mail("t0", "well", 2, 1);
        let c = b.pick().unwrap();
        assert!(c.first && c.mailbox.mbx_id == "well");
        assert!(b.pick().is_none(), "no further one is left");
    }
}

#[test]
fn a_vm_and_a_tenant_have_only_so_many() {
    let mut b = Bench::new();
    b.mail("t", "a", 5, 2);
    let mut out = b.all();
    assert_eq!((out.len(), firsts(&out)), (PER_VM, 1));
    let mailboxes: BTreeSet<_> = out.iter().map(|c| c.mailbox.clone()).collect();
    assert_eq!(mailboxes.len(), PER_VM, "one message a mailbox");
    b.mail("t", "b", 5, 2);
    let more = b.all();
    assert_eq!(
        (more.len(), firsts(&more)),
        (1, 1),
        "the tenant's two are out"
    );
    // Its first done and further ones still out, a VM's next is a first again.
    let first = out.iter().position(|c| c.first).unwrap();
    b.done(&out.remove(first));
    let next = b.all();
    assert_eq!((next.len(), firsts(&next)), (1, 1));
    b.done(&out.remove(0));
    assert_eq!(b.all().len(), 1);
}

#[test]
fn one_mailbox_gets_one_message_at_a_time() {
    let mut b = Bench::new();
    b.mail("t", "a", 1, 3);
    for n in 1..=3 {
        let out = b.all();
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].in_id, format!("in_{n:05}"));
        // Known, in flight or queued.
        b.s.add_missing(&out[0].in_id, &out[0].mailbox, "t".into(), 5);
        b.done(&out[0]);
    }
    assert!(b.pick().is_none() && b.s.idle());
    b.s.forget(b.now);
    assert!(b.s.vms.is_empty() && b.s.tenants.is_empty());
}

#[test]
fn a_mailbox_with_a_pile_lets_the_others_of_its_vm_by() {
    let mut b = Bench::new();
    b.mail("t", "a", 1, 50);
    let out = b.all();
    b.done(&out[0]);
    b.s.add_missing("in_x", &to("a", "new"), "t".into(), 9);
    let ids: Vec<_> = b.all().into_iter().map(|c| c.in_id).collect();
    assert_eq!(ids[0], "in_x");
}

/// After a hang the VM rests, not its tenant; after a fast failure of the server's, the tenant.
#[test]
fn who_rests() {
    let mut b = Bench::new();
    b.mail("t", "a", 1, 2);
    b.mail("t", "b", 1, 4);
    let out = b.all();
    b.now += 80 * S;
    let hung = out.iter().position(|c| c.mailbox.mbx_id == "a").unwrap();
    b.hung(&out[hung], 80 * S);
    b.done(&out[1 - hung]);
    let next = b.all();
    assert_eq!(vms(&next), ["b"]);
    let down = Outcome::requeue(5, SERVER_REST, Server::Down);
    let now = b.now;
    b.s.finish(&next[0], down, now);
    b.mail("other", "c", 1, 1);
    assert!(b.pick().is_none(), "the gate");
    assert_eq!(b.s.next_start(now, 10), Some(now + GATE_BASE));
    b.now += GATE_BASE;
    let probe = b.all();
    assert_eq!(vms(&probe), ["c"], "and `b`'s tenant rests");
    b.done(&probe[0]);
    assert!(b.pick().is_none());
    assert_eq!(b.s.next_start(b.now, 10), Some(now + SERVER_REST));
    b.now = now + SERVER_REST;
    assert_eq!(vms(&b.all()), ["b"]);
    b.now = now + 80 * S;
    assert_eq!(vms(&b.all()), ["a"]);
}

/// A server that is back is probed with a letter to a VM that hangs: the rest of the mail doesn't
/// wait for that.
#[test]
fn a_hanging_probe_opens_the_gate() {
    let mut b = Bench::new();
    b.mail("x", "x", 1, 1);
    let c = b.pick().unwrap();
    let down = Outcome::requeue(5, SERVER_REST, Server::Down);
    b.s.finish(&c, down, b.now);
    for i in 0..5 {
        b.mail(&format!("t{i}"), &format!("vm{i}"), 1, 1);
    }
    b.now += GATE_BASE;
    let probe = b.all();
    assert_eq!(probe.len(), 1);
    assert_eq!(b.s.next_start(b.now, 10), Some(b.now + FAST_FAIL));
    b.now += FAST_FAIL;
    assert_eq!(b.all().len(), 4);
    // Failing late, it is no news.
    b.hung(&probe[0], S);
    b.mail("y", "y", 1, 1);
    assert_eq!(vms(&b.all()), ["y"]);
}

/// More VMs hang than there are first slots: the next to come free is a well one's.
#[test]
fn past_the_first_slots_least_used_goes_first() {
    let mut b = Bench::new();
    for i in 0..2 * FIRST {
        b.mail(&format!("t{i}"), &format!("vm{i}"), 1, 9);
    }
    let out = b.all();
    assert_eq!(out.len(), FIRST);
    b.now += 80 * S;
    for c in &out {
        b.hung(c, 80 * S);
    }
    let mut out = b.all();
    assert_eq!(out.len(), FIRST, "the other half");
    b.now += 80 * S;
    b.mail("well", "well", 1, 2);
    assert!(b.pick().is_none());
    for _ in 0..2 {
        let one = out.pop().unwrap();
        b.hung(&one, 80 * S);
        let next = b.pick().unwrap();
        assert_eq!(next.mailbox.mbx_id, "well");
        b.done(&next);
    }
}

/// Nothing is due, resting or not, and what a wrong clock put off is.
#[test]
fn due_times() {
    let mut b = Bench::new();
    assert!(b.pick().is_none() && b.s.next_start(b.now, 10).is_none());
    b.s.add_missing("in_1", &to("a", "m"), "t".into(), 70);
    b.s.add_missing("in_2", &to("a", "n"), "t".into(), 9_000);
    assert!(b.pick().is_none());
    assert_eq!(b.s.next_start(b.now, 10), Some(b.now + 60 * S));
    b.s.mend(1_000, 10);
    let ids: Vec<_> = b.all().into_iter().map(|c| c.in_id).collect();
    assert_eq!(ids, ["in_2"]);
}
