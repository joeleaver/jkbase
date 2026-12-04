//! Progressive release: a job's worst-case admission goes back to the budget part by part as
//! its targets finish, so a long fan-out doesn't keep another tenant waiting for its end.

use super::*;
use crate::build_disk_budget::{BuildDiskBudget, DiskSample, FixedProbe};
use crate::build_orchestrator::host_writes::{TargetScratch, VmPool};
use crate::build_orchestrator::workspace::{BLOCK, JobDisk, TargetWrites, ops};
use crate::fair_admission::Want;

/// A budget of exactly `bytes`, re-sampled often (its probe never changes).
fn budget_of(bytes: u64) -> Arc<BuildDiskBudget> {
    Arc::new(BuildDiskBudget::with_resample(
        Arc::new(FixedProbe(Ok(DiskSample {
            free_bytes: bytes,
            reserve_bytes: 0,
        }))),
        Duration::from_secs(600),
        Duration::from_millis(20),
    ))
}

/// A 64-target job admitted at one VM, on a budget it fills: as in `run`/`vm_build`, each
/// target takes the slot, links its build input (capped at a link pass), stages a small
/// artifact (capped at its output drive), and has its scratch deleted. Its holdings shrink with
/// every target, and another tenant's deploy, which can't fit while the job holds its worst
/// case, is admitted long before the job ends.
#[tokio::test]
async fn a_long_fan_out_gives_back_as_it_goes_and_admits_a_waiting_tenant() {
    const TARGETS: u64 = 64;
    let (per_vm, out_t, pass) = (10 * BLOCK, 20 * BLOCK, 2 * BLOCK);
    // Two roots, then each target's link pass and output drive.
    let files = 2 * BLOCK + TARGETS * (pass + out_t);
    let budget = budget_of(files + per_vm);
    let dir = scratch_dir("jkb-release-fanout");
    let job = JobDisk::for_test_with(&dir, &budget, files, None);
    let disk = budget.reserve_now("tenant:test", per_vm).unwrap();
    let pool = VmPool::new(job.clone(), disk, per_vm, 1, TARGETS as usize);
    job.settle(TARGETS * (pass + out_t));
    assert_eq!(budget.held(), files + per_vm, "nothing is free");

    let other = {
        let budget = budget.clone();
        tokio::spawn(async move {
            budget
                .reserve("tenant:other", Want::exact(100 * BLOCK))
                .await
        })
    };
    while budget.queued() == 0 {
        tokio::task::yield_now().await;
    }

    let mut admitted_after = None;
    let mut last = budget.held();
    for t in 0..TARGETS {
        let ws = job.workspace().to_path_buf();
        let input_dir = ws.join(format!("t{t}.input"));
        let scratch = TargetScratch::new(pool.acquire().await.unwrap(), vec![input_dir.clone()]);
        let mut input = TargetWrites::new(job.clone(), pass);
        ops::create_dir(&mut input, &input_dir, 0o755).unwrap();
        let mut out = TargetWrites::new(job.clone(), out_t);
        ops::write_file(
            &mut out,
            &job.staged().join(format!("t{t}/app")),
            b"artifact",
        )
        .unwrap();
        drop(out);
        assert!(scratch.finish().await, "the scratch is deleted");
        input.deleted();

        let ours = job.held() + pool.held();
        let theirs = budget.held() - ours;
        assert!(
            ours < last,
            "target {t}: the job's holdings shrink ({ours} !< {last})"
        );
        last = ours;
        if admitted_after.is_none() {
            tokio::time::sleep(Duration::from_millis(5)).await;
            if other.is_finished() || theirs > 0 {
                admitted_after = Some(t);
            }
        }
    }
    let t = admitted_after.expect("the other tenant is admitted while the job runs");
    assert!(
        t < TARGETS - 1,
        "admitted after target {t}, before the job's end"
    );
    let held_by_other = other.await.unwrap().unwrap();
    assert_eq!(held_by_other.units(), 100 * BLOCK);
    // What is left: the staged artifacts (a directory and a file each), and the roots.
    assert_eq!(job.held(), 2 * BLOCK + TARGETS * 2 * BLOCK);
    assert_eq!(
        pool.held(),
        0,
        "the last slot went back with the last target"
    );
    drop((pool, job, held_by_other));
    assert_eq!(budget.held(), 0);
    let _ = std::fs::remove_dir_all(&dir);
}
