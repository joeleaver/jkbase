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
