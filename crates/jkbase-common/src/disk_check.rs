//! The health check for a VM's data disk, as the agent answers it: `GET /_jkbase/health?disk=<number>`
//! has the agent write and sync one block, and puts a [`DiskAnswer`] under [`DISK_FIELD`] of the
//! health answer. An agent from before it, and a VM without a data disk, leave the field out.
//! `docs/hung-guest-design.md`.
//!
//! The answer comes at once, so the host asks again with the same number until [`DiskAnswer::last`]
//! has it. Any number but the last one done is a new question, a smaller one too: **the host picks
//! them at random**, or an old answer, or one that a guest had made beforehand, could pass for a new one.
//! One asker at a time per VM: two with different numbers would each undo the other's answer.

use serde::{Deserialize, Serialize};

/// Where the health answer has the [`DiskAnswer`].
pub const DISK_FIELD: &str = "disk";

/// [`Finished::error`] has at most this many bytes from an honest agent. The host cuts it itself: the
/// guest is not to be trusted.
pub const DISK_ERROR_MAX: usize = 200;

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiskAnswer {
    /// The write that ended last, well or with an error. `None` before the first.
    pub last: Option<Finished>,
    /// The write that hasn't ended yet. Until it has, no other is begun, whatever is asked.
    pub open: Option<Open>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Finished {
    pub number: u64,
    pub took_ms: u64,
    /// Why the block isn't written: the disk is full, read-only, … Left out if it is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// `error` came before anything was asked of the disk, as when the check's file name is taken by
    /// something else: it says neither that the disk is well nor that it hangs. Left out if false.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub untried: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Open {
    pub number: u64,
    pub waited_ms: u64,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What agents in running VMs say doesn't change with the server.
    #[test]
    fn the_format_stays() {
        let (number, took_ms) = (u64::MAX, 4);
        let failed = Finished {
            number,
            took_ms,
            error: Some("full".into()),
            untried: false,
        };
        let untried = Finished {
            error: Some("taken".into()),
            untried: true,
            ..failed.clone()
        };
        let done = Finished {
            error: None,
            ..failed.clone()
        };
        let open = Open {
            number: 0,
            waited_ms: 9,
        };
        let full = r#"{"number":18446744073709551615,"took_ms":4,"error":"full"}"#;
        let taken = r#"{"number":18446744073709551615,"took_ms":4,"error":"taken","untried":true}"#;
        for (last, open, json) in [
            (None, None, r#"{"last":null,"open":null}"#.to_string()),
            (
                Some(done),
                Some(open),
                r#"{"last":{"number":18446744073709551615,"took_ms":4},"open":{"number":0,"waited_ms":9}}"#.into(),
            ),
            (Some(failed), None, format!(r#"{{"last":{full},"open":null}}"#)),
            (Some(untried), None, format!(r#"{{"last":{taken},"open":null}}"#)),
        ] {
            let answer = DiskAnswer { last, open };
            assert_eq!(serde_json::to_string(&answer).unwrap(), json);
            assert_eq!(serde_json::from_str::<DiskAnswer>(&json).unwrap(), answer);
        }
    }
}
