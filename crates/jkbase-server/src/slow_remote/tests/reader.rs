use super::*;

async fn moved(tag: &str, data: &[u8]) -> Rig {
    let r = rig(tag, 2).await;
    r.confirm_key();
    r.put_slow("k", data).await;
    assert_eq!(r.move_all().await.moved, 1);
    r
}

/// The first copy altered (one byte), cut short, swapped for another object, or gone:
/// every read is still served whole from the second copy, and counted as a failover.
#[tokio::test]
async fn a_bad_first_copy_falls_over_to_the_second() {
    let data = bytes(300_000);
    let r = moved("read-fallback", &data).await;
    let copies = r.live_copies().await;
    let (i0, key0, _) = copies.iter().find(|c| c.0 == 0).unwrap().clone();
    let original = r.s3[i0].state().only_version(&key0).data.clone().unwrap();
    let (_, key1, _) = copies.iter().find(|c| c.0 == 1).unwrap().clone();
    let other = r.s3[1].state().only_version(&key1).data.clone().unwrap();
    let mut flipped = original.clone();
    flipped[100] ^= 1;
    let damage: [(&str, Option<Vec<u8>>); 4] = [
        ("altered", Some(flipped)),
        ("cut", Some(original[..original.len() - 16].to_vec())),
        ("another object's bytes", Some(other)),
        ("gone", None),
    ];
    let mut failovers = 0;
    for (why, bad) in damage {
        {
            let mut st = r.s3[i0].state();
            match bad {
                Some(b) => st.objects.get_mut(&key0).unwrap()[0].data = Some(b),
                None => {
                    st.objects.remove(&key0);
                }
            }
        }
        assert_eq!(r.read("k").await.unwrap(), data, "{why}");
        assert_eq!(
            r.read_range("k", 70_000, 100).await.unwrap(),
            &data[70_000..70_100],
            "{why}"
        );
        let now = SlowStats::get(&r.stats.read_failovers);
        assert!(now > failovers, "{why}");
        failovers = now;
    }
    assert_eq!(SlowStats::get(&r.stats.read_failures), 0);
}

/// A provider refusing reads is skipped like a bad copy.
#[tokio::test]
async fn a_refusing_provider_falls_over() {
    let data = bytes(10_000);
    let r = moved("read-refused", &data).await;
    r.s3[0].state().refuse_gets = true;
    assert_eq!(r.read("k").await.unwrap(), data);
}

/// No copy readable: an error before any byte (the HTTP layer's 500), counted and logged.
#[tokio::test]
async fn no_readable_copy_is_an_error_before_any_byte() {
    let data = bytes(10_000);
    let r = moved("read-lost", &data).await;
    for f in &r.s3 {
        f.state().objects.clear();
    }
    assert!(r.read("k").await.is_err());
    assert!(r.read_range("k", 5, 5).await.is_err());
    assert_eq!(SlowStats::get(&r.stats.read_failures), 2);
}

/// The meter is told what every copy sent, a copy that then failed included (the provider
/// bills it), with nothing delivered for that one.
#[tokio::test]
async fn bytes_from_a_failed_copy_are_metered() {
    let meter = Arc::new(Seen::default());
    let seen = meter.clone();
    let mut targets = Vec::new();
    let mut fakes = Vec::new();
    for name in ["use", "usw"] {
        let f = fake_s3::FakeS3::start(&format!("jkb-slow-{name}")).await;
        targets.push(Target {
            name: name.into(),
            client: f.client(),
        });
        fakes.push(f);
    }
    let r = rig_metered("read-meter", targets, fakes, Some(meter)).await;
    r.confirm_key();
    let data = bytes(10_000);
    r.put_slow("k", &data).await;
    assert_eq!(r.move_all().await.moved, 1);
    let copies = r.live_copies().await;
    let (i0, key0, _) = copies.iter().find(|c| c.0 == 0).unwrap().clone();
    r.s3[i0].state().objects.get_mut(&key0).unwrap()[0]
        .data
        .as_mut()
        .unwrap()[100] ^= 1;
    seen.fetches.lock().unwrap().clear();
    assert_eq!(r.read("k").await.unwrap(), data);
    let sealed = jkbase_seal::sealed_len(data.len() as u64).unwrap()
        - (jkbase_seal::sealed_len(0).unwrap() - jkbase_seal::layout::TAG);
    assert_eq!(
        *seen.fetches.lock().unwrap(),
        vec![(sealed, 0), (sealed, data.len() as u64)]
    );

    // A read the meter refuses fails before anything is fetched.
    seen.fetches.lock().unwrap().clear();
    seen.refuse.store(true, std::sync::atomic::Ordering::SeqCst);
    let err = r.read("k").await.unwrap_err();
    assert_eq!(err.to_string(), crate::slow_remote::reader::QUOTA_REFUSED);
    assert!(seen.fetches.lock().unwrap().is_empty());
    assert_eq!(
        *seen.admitted.lock().unwrap().last().unwrap(),
        data.len() as u64
    );
}

/// A meter that records what it is told and refuses on demand.
#[derive(Default)]
struct Seen {
    fetches: std::sync::Mutex<Vec<(u64, u64)>>,
    admitted: std::sync::Mutex<Vec<u64>>,
    refuse: std::sync::atomic::AtomicBool,
}

impl crate::slow_remote::reader::ReadMeter for Seen {
    fn admit(&self, len: u64) -> bool {
        self.admitted.lock().unwrap().push(len);
        !self.refuse.load(std::sync::atomic::Ordering::SeqCst)
    }

    fn fetched(&self, fetched: u64, delivered: u64) {
        self.fetches.lock().unwrap().push((fetched, delivered));
    }
}

/// One project's parallel reads hold at most its share of provider requests at once.
#[tokio::test]
async fn a_project_holds_a_bounded_number_of_provider_requests() {
    let data = bytes(4 << 20);
    let r = moved("read-cap", &data).await;
    r.s3[0].state().slow_gets = Some(std::time::Duration::from_millis(30));
    let reads = (0..24u64).map(|i| r.read_range("k", i * 100_000, 10));
    for got in futures_util::future::join_all(reads).await {
        assert_eq!(got.unwrap().len(), 10);
    }
    let max = r.s3[0].state().max_gets_in_flight;
    assert!(
        (2..=crate::slow_remote::reader::GETS_PER_PROJECT).contains(&max),
        "{max} requests at once"
    );
}
