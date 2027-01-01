//! When a VM that an earlier release started is replaced by one started as all are now: the whole of it,
//! and nothing but it. It goes when the last such VM has gone.
//!
//! All of them are replaced within [`REPLACED_WITHIN`] of this host's first start of a server that does
//! so: each as it falls asleep, and what never did by then with a restart. The operator can put that off
//! for a project, and nobody else can.
//!
//! Times are unix seconds by the host's clock, since they outlive the server. One that went back only
//! makes things later, never earlier.

/// From the first start to the end of them all.
pub(crate) const REPLACED_WITHIN: u64 = 3 * 86_400;
/// Nothing is replaced before: the operator first says whose can't be.
pub(crate) const FIRST_QUIET: u64 = 3_600;
/// What one gets that is restored after the end, once, so that what its RAM holds isn't lost.
pub(crate) const LATE_TERM: u64 = 3_600;

/// What the operator said of the VM's project.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Deferral {
    None,
    Until(u64),
    /// There is one, and nobody knows what it says.
    Unreadable,
}

/// All that counts for one VM of the earlier kind.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Facts {
    pub(crate) now: u64,
    /// The host's first start of a server that replaces them. `None`: it couldn't be read.
    pub(crate) since: Option<u64>,
    /// New VMs are of the earlier kind too: the operator's switch.
    pub(crate) switch: bool,
    pub(crate) deferral: Deferral,
    /// It was restored late, and may run until then.
    pub(crate) term: Option<u64>,
}

/// Why a VM is let be.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LetBe {
    SinceUnknown,
    FirstHour { until: u64 },
    Deferred { until: u64 },
    DeferralUnreadable,
    Switch,
}

impl std::fmt::Display for LetBe {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::SinceUnknown => write!(f, "the time of the first start can't be read"),
            Self::FirstHour { until } => {
                write!(
                    f,
                    "none is replaced in the first hour, which ends at {until} (unix time)"
                )
            }
            Self::Deferred { until } => write!(f, "it is deferred until {until} (unix time)"),
            Self::DeferralUnreadable => {
                write!(f, "its deferral can't be read; clear it or set it anew")
            }
            Self::Switch => write!(f, "the server runs with --earlier-launch"),
        }
    }
}

impl Facts {
    /// Whether it may be stopped for being idle. The switch doesn't matter to that: it says what is
    /// started next, and a host can't keep every idle VM in memory until it is off again.
    pub(crate) fn may_sleep(&self) -> Result<(), LetBe> {
        match self.deferral {
            Deferral::Until(until) if self.now < until => return Err(LetBe::Deferred { until }),
            Deferral::Unreadable => return Err(LetBe::DeferralUnreadable),
            Deferral::Until(_) | Deferral::None => {}
        }
        let since = self.since.ok_or(LetBe::SinceUnknown)?;
        let until = since.saturating_add(FIRST_QUIET);
        match self.now < until {
            true => Err(LetBe::FirstHour { until }),
            false => Ok(()),
        }
    }

    /// Whether it may be replaced now, whatever it does.
    pub(crate) fn may_move(&self) -> Result<(), LetBe> {
        match self.switch {
            true => Err(LetBe::Switch),
            false => self.may_sleep(),
        }
    }

    /// When it is replaced whatever it does, if nothing changes until then.
    pub(crate) fn end(&self) -> Option<u64> {
        let all = self.since?.saturating_add(REPLACED_WITHIN);
        let deferred = match self.deferral {
            Deferral::Until(until) => until,
            Deferral::None => 0,
            Deferral::Unreadable => return None,
        };
        Some(all.max(deferred).max(self.term.unwrap_or(0)))
    }

    pub(crate) fn must_move(&self) -> bool {
        self.may_move().is_ok() && self.end().is_some_and(|end| self.now >= end)
    }
}

/// Until when a VM may run that is restored now from a snapshot of the earlier kind, if it comes later
/// than the others' end. Also where nobody knows when that is: it may turn out to be over.
pub(crate) fn late_term(now: u64, since: Option<u64>) -> Option<u64> {
    let late = since.is_none_or(|since| now >= since.saturating_add(REPLACED_WITHIN));
    late.then(|| now.saturating_add(LATE_TERM))
}

#[cfg(test)]
mod tests {
    use super::*;

    const START: u64 = 1_800_000_000;
    const END: u64 = START + REPLACED_WITHIN;

    fn at(now: u64) -> Facts {
        Facts {
            now,
            since: Some(START),
            switch: false,
            deferral: Deferral::None,
            term: None,
        }
    }

    #[test]
    fn nothing_moves_in_the_first_hour_and_all_has_moved_after_three_days() {
        let first_hour = Err(LetBe::FirstHour {
            until: START + FIRST_QUIET,
        });
        for (now, may, must) in [
            (START, first_hour, false),
            (START + FIRST_QUIET - 1, first_hour, false),
            (START + FIRST_QUIET, Ok(()), false),
            (END - 1, Ok(()), false),
            (END, Ok(()), true),
            (u64::MAX, Ok(()), true),
            // The clock went back, if only by a little.
            (START - 1, first_hour, false),
            (0, first_hour, false),
        ] {
            let f = at(now);
            assert_eq!((f.may_sleep(), f.may_move()), (may, may), "{now}");
            assert_eq!(f.must_move(), must, "{now}");
        }
    }

    /// A store that doesn't say since when is no reason to restart anybody.
    #[test]
    fn nothing_moves_while_the_first_start_is_unknown() {
        let f = Facts {
            since: None,
            ..at(u64::MAX)
        };
        assert_eq!(f.may_sleep(), Err(LetBe::SinceUnknown));
        assert!(!f.must_move());
        assert_eq!(f.end(), None);
    }

    #[test]
    fn a_deferral_holds_back_the_idle_stop_and_the_move_until_it_ends() {
        let until = END + 10;
        let deferred = |now| Facts {
            deferral: Deferral::Until(until),
            ..at(now)
        };
        for now in [START + FIRST_QUIET, END, until - 1] {
            let f = deferred(now);
            assert_eq!(f.may_sleep(), Err(LetBe::Deferred { until }));
            assert!(f.may_move().is_err() && !f.must_move());
            assert_eq!(f.end(), Some(until));
        }
        assert!(deferred(until).must_move());
        // One that ends early brings nothing forward.
        let early = Facts {
            deferral: Deferral::Until(START + FIRST_QUIET),
            ..at(END - 1)
        };
        assert!(early.may_sleep().is_ok() && !early.must_move());
        let unreadable = Facts {
            deferral: Deferral::Unreadable,
            ..at(u64::MAX)
        };
        assert_eq!(unreadable.may_sleep(), Err(LetBe::DeferralUnreadable));
        assert!(!unreadable.must_move());
    }

    #[test]
    fn one_restored_after_the_end_has_an_hour() {
        assert_eq!(late_term(END - 1, Some(START)), None);
        // It may be past the end, and the store says so later.
        assert_eq!(late_term(END, None), Some(END + LATE_TERM));
        let term = late_term(END, Some(START));
        assert_eq!(term, Some(END + LATE_TERM));
        let late = |now| Facts { term, ..at(now) };
        assert!(!late(END + LATE_TERM - 1).must_move());
        assert!(late(END + LATE_TERM - 1).may_sleep().is_ok(), "if idle");
        assert!(late(END + LATE_TERM).must_move());
    }

    /// Moving would only start another of the same kind. Off again, the end is where it was.
    #[test]
    fn under_the_switch_they_sleep_but_dont_move() {
        let on = Facts {
            switch: true,
            ..at(END)
        };
        assert_eq!(on.may_move(), Err(LetBe::Switch));
        assert!(!on.must_move());
        assert!(on.may_sleep().is_ok());
        assert!(at(END).must_move());
    }
}
