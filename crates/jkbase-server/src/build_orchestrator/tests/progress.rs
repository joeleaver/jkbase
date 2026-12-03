//! Build-record progress: the combined log tail.

use super::*;

#[test]
fn log_tail_caps_at_limit() {
    let mut tail = String::new();
    append_log_tail(&mut tail, "x", &vec![b'a'; LOG_TAIL_CAP * 2]);
    assert!(tail.len() <= LOG_TAIL_CAP);
}
