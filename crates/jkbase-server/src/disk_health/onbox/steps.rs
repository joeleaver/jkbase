//! What is done after a "guest", against a real microVM: a frozen disk gets the steps and no restart.

use super::super::left::NoSteps;
use super::super::steps::{self, Step, Went};
use super::super::{Shared, ledger};
use super::*;

/// That the steps are taken, that none is taken twice for one hang, that the second ends a copy under its
/// reader and brings the VM back to its loop, and that nothing else happens to the VM.
///
///   As `a_real_disk_that_hangs_is_told_from_a_slow_one`, in a run of its own; as root:
///   tools/onbox-ns.sh <test-bin> --ignored --nocapture a_guest_that_hangs_on_its_disk_gets_its_steps
#[tokio::test(flavor = "multi_thread")]
#[ignore = "on-box: needs KVM + root + a static busybox + the musl agent + dmsetup + a netns"]
async fn a_guest_that_hangs_on_its_disk_gets_its_steps() {
    with_a_vm(|run| async move {
        if !run.tried("the boot", up()).await {
            return;
        }
        run.part("the first step", run.first_step()).await;
        // Else it is the same hang, which had its steps.
        run.by_signals.hang_is_over(ID).await;
        run.part("copied, with steps", run.copied(true)).await;
    })
    .await;
}

impl Run {
    /// Frozen, it isn't healed by a pause and resume, and there is no second step for it.
    async fn first_step(&self) {
        // What was written before is on the device by then, or it would look slow.
        app_does("sync").await;
        tokio::time::sleep(WRITTEN_BACK).await;
        app_does("fsfreeze --freeze /data").await;
        let o = asked(&self.by_signals, "frozen").await;
        if !o.is_quiet {
            self.note(&format!("frozen: not quiet{}", signs(&o)));
        }
        let went = self.steps_after("frozen", o).await;
        assert_eq!(went.steps, [Step::PauseAndResume]);
        let again = self.by_signals.no_steps(ID, self.incarnation).await;
        assert_eq!(again, Some(NoSteps::Ever(ledger::HAD_THEM)));
    }

    /// Frozen on the copy's device: both steps.
    pub(super) async fn comes_off_the_copy(&self, checks: &Shared) {
        // As the server's own steps have it: the look after the way back waits for them.
        let _turn = checks.turns.take(ID).await;
        let o = asked(&self.by_signals, "frozen on the copy's device").await;
        let went = self.steps_after("frozen on the copy's device", o).await;
        assert_eq!(went.steps, [Step::PauseAndResume, Step::OffTheCopy]);
    }

    /// The steps after `o`, a "guest", none of which heals a frozen disk.
    async fn steps_after(&self, when: &str, o: Outcome) -> Went {
        self.expect(when, &o, o.verdict == Verdict::Guest, "the guest");
        let vms = &self.by_signals;
        let path = report::write(vms.clone(), ID.into(), self.incarnation, o.clone()).await;
        let path = path.expect("a report");
        let hands = vms.clone().hands(ID, path.clone());
        let went = steps::run(&hands, ID, self.incarnation, &o).await;
        println!("[check] steps: {:?}", went.steps);
        let report = std::fs::read_to_string(path).unwrap();
        println!("{report}");
        assert_eq!(went.healed_by, None);
        assert_eq!(went.last.as_ref().unwrap().verdict, Verdict::Guest);
        assert!(report.contains("no step helped"));
        went
    }
}
