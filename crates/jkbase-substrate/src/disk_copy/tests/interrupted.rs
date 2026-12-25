//! A frozen device whose table was to be swapped for the failing one, by a call that a signal or a
//! crash cut off between the two ioctls.

use super::*;

#[test]
#[ignore = "on-box: needs root + device mapper"]
fn a_table_left_waiting_does_not_keep_the_view() {
    after("waiting", |lab, d| {
        let sectors = dm::lookup(&d.frozen_name).unwrap().unwrap().target.sectors;
        dm::load(&d.frozen_name, &dm::failing(sectors), true).unwrap();
        // It would bar every later step.
        assert!(dm::lookup(&d.frozen_name).is_err());
        d.drop_frozen().unwrap();
        assert!(dm::lookup(&d.frozen_name).unwrap().is_none());
        assert!(!lab.place.area(&lab.id).exists());
    })
    .unwrap_err();
}
