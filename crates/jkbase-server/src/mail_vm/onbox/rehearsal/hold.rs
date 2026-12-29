//! Step 5: from the server's first start with a restored disk until the steps after a restore are through.

use super::{GONE, ID, LONG, Pass, client::User, ports, vmm};
use serde_json::{Value, json};
use std::time::{Duration, Instant};

/// What a client is told instead of a welcome, at the port for reading and at the one for sending.
pub(super) fn told_at_the_ports(p: &Pass, user: &User) -> [String; 2] {
    let imap = p.signs_in(user).err();
    // Two connections a round, and the ports take 60 a minute.
    std::thread::sleep(Duration::from_secs(1));
    let smtp = ports::tls(p.data, &p.host_of(user), ports::dial(p.ports[1]));
    let smtp = ports::may_submit(smtp, user).err();
    [imap, smtp].map(|said| said.unwrap_or_else(|| "signed in".into()))
}

/// A round of the copy job found the shop's disk due and did `outcome` with it. No copy's snapshot was there, or
/// it would say whose is in the way. The other project's disk isn't due.
fn assert_round(round: &Value, outcome: &str, what: &str) {
    let done = round["done"].as_array().unwrap().iter();
    let ours: Vec<_> = done.filter(|d| d[0] == ID).collect();
    assert_eq!(ours, [&json!([ID, outcome])], "{what}: {round}");
    let rest = (&round["failed"], &round["in_the_way"]);
    assert_eq!(rest, (&json!([]), &Value::Null), "{what}");
}

pub(super) fn nothing_out(edge: &Value) {
    assert_eq!((&edge["sent"], &edge["gate"]), (&json!([]), &json!([])));
}

/// The server is killed in the steps; the next one, which this returns, begins them anew. With it the last
/// copy, as the owner was told of it all through the hold: another has been due since.
pub(super) fn until_through<'a>(mut pass: Pass<'a>, jo: &User) -> (Pass<'a>, Value) {
    // The first one is asked little: the steps are short. The next one's job finds the copy due when it starts.
    pass.server.does("backup a day later shop");
    let copied = pass.backup()["last_copy"].clone();
    assert_eq!(pass.server.ask("edge held"), 250);
    assert_eq!(pass.edge()["waiting"], 1, "it went in");
    pass.server.does("die in the steps");
    let saw = pass.server.answers.recv_timeout(LONG);
    let saw = saw.expect("a queue gone through");
    pass.server.ended();
    println!("the server was killed in the steps; it saw {saw}");
    assert_eq!(
        (&saw["plane"], &saw["through"]),
        (&json!("starting"), &Value::Null),
        "too late"
    );
    nothing_out(&saw);

    let mut pass = pass.next();
    let begun = Instant::now();
    let mut with_its_vm = 0;
    loop {
        let up = vmm().is_some();
        // The server dies of it if the row is gone.
        pass.server.ask(&format!("row {GONE}"));
        let [imap, smtp] = told_at_the_ports(&pass, jo);
        let round = pass.server.ask("backup round");
        let (backup, edge) = (pass.backup(), pass.edge());
        // Asked last: if they aren't through now, all of the above was in the hold.
        let now = pass.restored();
        if !now["through_unix"].is_null() {
            break;
        }
        assert_round(&round, "Skipped(InBetween)", "a copy in the hold");
        assert!(imap.starts_with("* BYE"), "IMAP: {imap}");
        assert!(smtp.starts_with("421"), "submission: {smtp}");
        assert_eq!(edge["waiting"], 1, "a letter was let in, or lost");
        nothing_out(&edge);
        assert_eq!(backup["state"], "on-hold");
        assert_eq!(backup["last_copy"], copied, "a copy came through");
        with_its_vm += usize::from(up);
        assert!(begun.elapsed() < 3 * LONG, "the steps don't end: {now}");
    }
    println!("TIME steps after the kill: {:.1?}", begun.elapsed());
    println!("looked at {with_its_vm} times in the hold with its VM up");
    assert!(with_its_vm > 0, "over before it was looked at");
    // It was the hold alone that kept the copy from being made. The server's own job looks again a tick later.
    let round = pass.server.ask("backup round");
    assert_round(&round, "Skipped(Stopping)", "not due after the hold");
    (pass, copied)
}
