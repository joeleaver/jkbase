//! The whole loop on a paused clock, against apps that wedge on schedule.

use super::decide::{FIRST_BACKOFF, MAX_BACKOFF};
use super::probe::ProbeOutcome;
use super::*;
use std::cell::RefCell;
use std::collections::BTreeMap;

const MINUTE: Duration = Duration::from_secs(60);
const HOUR: Duration = Duration::from_secs(60 * 60);
/// Within this of wedging, an app that was well is being restarted: the misses it takes, the
/// round they start in, and a new VM's grace.
const PROMPTLY: Duration = Duration::from_secs(5 * 60);

struct App {
    /// How long each new VM answers before it wedges for good.
    wedges_after: Duration,
    /// Slept through, as time since the start of the test.
    asleep: Vec<(Duration, Duration)>,
    booted: Instant,
    incarnation: u64,
    /// When the watchdog restarted it, and for how long it had been wedged.
    restarts: Vec<(Instant, Duration)>,
}

impl App {
    fn wedging_after(wedges_after: Duration) -> Self {
        Self {
            wedges_after,
            asleep: Vec::new(),
            booted: Instant::now(),
            incarnation: 1,
            restarts: Vec::new(),
        }
    }

    /// The waits between one restart and the next.
    fn gaps(&self) -> Vec<Duration> {
        (self.restarts.windows(2))
            .map(|w| w[1].0 - w[0].0)
            .collect()
    }
}

struct Fake {
    start: Instant,
    /// Listed in the order of their names.
    apps: RefCell<BTreeMap<String, App>>,
}

impl Host for Fake {
    async fn running(&self) -> Vec<Target> {
        let at = self.start.elapsed();
        (self.apps.borrow().iter())
            .filter(|(_, app)| {
                !app.asleep
                    .iter()
                    .any(|(from, to)| (*from..*to).contains(&at))
            })
            .map(|(id, app)| Target {
                cgroup: PathBuf::new(),
                id: id.clone(),
                ip: String::new(),
                // Waking makes a new incarnation, as a restart does.
                incarnation: app.incarnation * 1000
                    + app.asleep.iter().filter(|(_, to)| *to <= at).count() as u64,
                fc_pid: None,
                console_log: PathBuf::new(),
            })
            .collect()
    }

    async fn probe(&self, t: &Target) -> ProbeOutcome {
        let wedged = {
            let app = &self.apps.borrow()[&t.id];
            app.booted.elapsed() >= app.wedges_after
        };
        if !wedged {
            return ProbeOutcome::Healthy;
        }
        tokio::time::sleep(probe::PROBE_BUDGET).await;
        ProbeOutcome::NoAnswer
    }

    async fn report(&self, _: &Target, probes: &[String]) {
        assert!(!probes.is_empty());
    }

    async fn still_current(&self, _: &Target) -> bool {
        true
    }

    fn restart(&self, id: &str) {
        let mut apps = self.apps.borrow_mut();
        let app = apps.get_mut(id).unwrap();
        let wedged = app.booted.elapsed() - app.wedges_after;
        app.restarts.push((Instant::now(), wedged));
        app.booted = Instant::now();
        app.incarnation += 1;
    }
}

/// Watch `apps` for `during`.
async fn watch(
    apps: impl IntoIterator<Item = (String, App)>,
    during: Duration,
) -> BTreeMap<String, App> {
    let host = Fake {
        start: Instant::now(),
        apps: RefCell::new(apps.into_iter().collect()),
    };
    let _ = tokio::time::timeout(during, watchdog_loop(&host)).await;
    host.apps.into_inner()
}

async fn watch_one(app: App, during: Duration) -> App {
    watch([("p".to_string(), app)], during)
        .await
        .remove("p")
        .unwrap()
}

#[tokio::test(start_paused = true)]
async fn an_app_that_wedges_now_and_then_is_always_restarted_promptly() {
    // Every 90 minutes is past the longest wait anyway; every 30 is well within it.
    for every in [90 * MINUTE, 30 * MINUTE] {
        let app = watch_one(App::wedging_after(every), 48 * HOUR).await;
        assert!(
            app.restarts.len() >= 30,
            "{every:?}: {}",
            app.restarts.len()
        );
        for (_, wedged) in &app.restarts {
            assert!(*wedged <= PROMPTLY, "every {every:?}: down for {wedged:?}");
        }
    }
}

#[tokio::test(start_paused = true)]
async fn an_app_that_wedges_at_boot_backs_off_to_the_cap() {
    let app = watch_one(App::wedging_after(Duration::ZERO), 24 * HOUR).await;
    let gaps = app.gaps();
    let round = PROBE_EVERY + probe::PROBE_BUDGET;
    let waits = [FIRST_BACKOFF, 2 * FIRST_BACKOFF, 4 * FIRST_BACKOFF];
    for (i, gap) in gaps.iter().enumerate() {
        let wait = *waits.get(i).unwrap_or(&MAX_BACKOFF);
        assert!(
            (wait..=wait + round).contains(gap),
            "gap {i}: {gap:?}, not {wait:?}"
        );
    }
    assert!((22..=26).contains(&gaps.len()), "{gaps:?}");
}

/// Well for ten minutes after each restart: not long enough to count as recovered.
#[tokio::test(start_paused = true)]
async fn an_app_that_wedges_soon_after_boot_backs_off_too() {
    let app = watch_one(App::wedging_after(10 * MINUTE), 24 * HOUR).await;
    assert!(
        app.gaps()[3..].iter().all(|gap| *gap >= MAX_BACKOFF),
        "{:?}",
        app.gaps()
    );
}

#[tokio::test(start_paused = true)]
async fn a_sleep_is_neither_health_nor_a_hang() {
    let mut app = App::wedging_after(Duration::ZERO);
    // Restarted a few times, then asleep for ten hours.
    app.asleep = vec![(3 * HOUR, 13 * HOUR)];
    let start = Instant::now();
    let app = watch_one(app, 24 * HOUR).await;
    assert!(
        !app.restarts
            .iter()
            .any(|(at, _)| (3 * HOUR..13 * HOUR).contains(&(*at - start))),
        "restarted asleep"
    );
    // Awake and still wedged, it is restarted once, and then held off for as long as before.
    let after: Vec<Instant> = (app.restarts.iter().map(|(at, _)| *at))
        .filter(|at| *at - start >= 13 * HOUR)
        .collect();
    assert!(after.len() >= 2);
    assert!(
        after.windows(2).all(|w| w[1] - w[0] >= MAX_BACKOFF),
        "{after:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn many_wedged_at_once_are_restarted_a_few_at_a_time_and_newcomers_first() {
    // Thirty that wedge at every boot, all in step; one that wedges for the first time as the
    // others' restarts fall due again, and is listed after them all.
    let mut apps: BTreeMap<String, App> = (0..30)
        .map(|i| (format!("bad{i}"), App::wedging_after(Duration::ZERO)))
        .collect();
    let newcomer = 13 * MINUTE;
    apps.insert("newcomer".into(), App::wedging_after(newcomer));
    let apps = watch(apps, 24 * HOUR).await;

    let mut at: HashMap<Instant, usize> = HashMap::new();
    for (restarted, _) in apps.values().flat_map(|app| &app.restarts) {
        *at.entry(*restarted).or_default() += 1;
    }
    assert!(at.values().all(|n| *n <= RESTARTS_PER_ROUND), "{at:?}");
    for (id, app) in &apps {
        assert!(app.restarts.len() >= 10, "{id}: {}", app.restarts.len());
    }
    // In the round of its last miss: it waited for none of them.
    let misses = decide::MISSES_TO_ACT * PROBE_EVERY;
    assert!(
        apps["newcomer"].restarts[0].1 <= misses,
        "{:?}",
        apps["newcomer"].restarts[0].1
    );
}
