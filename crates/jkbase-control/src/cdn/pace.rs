//! How fast a budget is being used, from the provider's figures.
//!
//! The figures come late and in steps. **One that stands still says nothing about the traffic**, so
//! it is never read as a speed of 0: without figures that moved lately there is no speed at all.

use crate::store::CdnFigure;
use jkbase_common::cdn::CdnPace;

/// The speed is taken over this long.
const WINDOW_SECS: u64 = 1800;
/// Figures that haven't moved for longer than this tell no speed.
const FRESH_SECS: u64 = 1800;
/// Over less than this, one late step would look like a flood.
const LEAST_SECS: u64 = 300;

/// Note what was just read. A lower figure is a new month's.
pub fn note(figures: &mut Vec<CdnFigure>, delivered: u64, spent: u64, now: u64) {
    match figures.last_mut() {
        Some(last) if last.delivered == delivered => {
            last.until_unix = last.until_unix.max(now);
            return;
        }
        Some(last) if last.delivered > delivered || last.from_unix >= now => figures.clear(),
        _ => {}
    }
    figures.push(CdnFigure {
        from_unix: now,
        until_unix: now,
        delivered,
        spent,
    });
    let first = (figures.iter()).position(|f| f.until_unix.saturating_add(WINDOW_SECS) >= now);
    figures.drain(..first.unwrap_or(0));
}

/// `left`: bytes of the budget not used. An end past `month_end` is none.
pub fn pace(figures: &[CdnFigure], left: u64, now: u64, month_end: u64) -> CdnPace {
    // The first one is where we began to look, or last month's end: it didn't move then.
    let moved = figures.get(1..).and_then(|f| f.last());
    let none = CdnPace::NoFreshFigures {
        since_unix: moved.map(|m| m.from_unix),
    };
    let (Some(first), Some(last)) = (figures.first(), moved) else {
        return none;
    };
    if now.saturating_sub(last.from_unix) > FRESH_SECS {
        return none;
    }
    // One that stood since long before: the traffic began when it was seen last.
    let from = match first.from_unix.saturating_add(WINDOW_SECS) >= last.from_unix {
        true => first.from_unix,
        false => first.until_unix,
    };
    let secs = last.from_unix.saturating_sub(from);
    let bytes = last.spent.saturating_sub(first.spent);
    if secs < LEAST_SECS || bytes == 0 {
        return none;
    }
    let ends = u128::from(left) * u128::from(secs) / u128::from(bytes);
    let ends = u64::try_from(ends + u128::from(last.from_unix)).ok();
    CdnPace::Measured {
        bytes_per_hour: u64::try_from(u128::from(bytes) * 3600 / u128::from(secs))
            .unwrap_or(u64::MAX),
        as_of_unix: last.from_unix,
        ends_unix: ends.filter(|e| *e < month_end),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use jkbase_common::cdn::GB;

    const T: u64 = 1_790_000_000;
    const END: u64 = T + 10 * 86400;

    /// Reads once a minute, minute 0 first.
    fn read(gb: impl IntoIterator<Item = u64>) -> Vec<CdnFigure> {
        let mut f = Vec::new();
        for (minute, gb) in (0u64..).zip(gb) {
            note(&mut f, gb * GB, gb * GB, T + minute * 60);
        }
        f
    }

    #[test]
    fn a_steady_flow_gives_its_speed_and_the_end() {
        // 1 GB a minute, reported every minute or in steps of five.
        for step in [1, 5] {
            let f = read((0..=20).map(|m| m / step * step));
            let CdnPace::Measured {
                bytes_per_hour,
                ends_unix,
                as_of_unix,
            } = pace(&f, 120 * GB, T + 1200, END)
            else {
                panic!("step {step}");
            };
            assert_eq!((bytes_per_hour, as_of_unix), (60 * GB, T + 1200));
            assert_eq!(ends_unix, Some(T + 1200 + 7200));
            // It lasts the month.
            let long = pace(&f, u64::MAX, T + 1200, END);
            assert!(matches!(
                long,
                CdnPace::Measured {
                    ends_unix: None,
                    ..
                }
            ));
        }
    }

    #[test]
    fn figures_that_stand_still_are_no_speed() {
        let none = |f: &[CdnFigure], now| match pace(f, GB, now, END) {
            CdnPace::NoFreshFigures { since_unix } => since_unix,
            p => panic!("{p:?}"),
        };
        assert_eq!(none(&[], T), None);
        // All zero, for hours.
        assert_eq!(none(&read([0; 200]), T + 200 * 60), None);
        // A flow, then nothing new.
        let f = read((0..=10).chain([10; 60]));
        assert_eq!(none(&f, T + 70 * 60), Some(T + 600));
        // Two readings a minute apart.
        assert_eq!(none(&read([0, 5]), T + 60), Some(T + 60));
    }

    #[test]
    fn a_launch_after_a_quiet_time_isnt_averaged_away() {
        let f = read([7; 600].into_iter().chain((1..=10).map(|m| 7 + 10 * m)));
        let CdnPace::Measured { bytes_per_hour, .. } = pace(&f, GB, T + 609 * 60, END) else {
            panic!();
        };
        assert_eq!(bytes_per_hour, 600 * GB);
        assert!(f.len() < 40);
    }

    #[test]
    fn a_new_month_starts_over() {
        let mut f = read(0..=20);
        note(&mut f, 0, 0, T + 21 * 60);
        assert_eq!(f.len(), 1);
        // The clock went back.
        note(&mut f, GB, GB, T);
        assert_eq!((f.len(), f[0].from_unix), (1, T));
    }
}
