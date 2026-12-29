//! What whoever has the disks answers of a running VM that isn't moved, or whose copy doesn't count.

/// The guest hung after its disk was moved.
#[derive(Debug)]
pub(crate) struct NoAnswer;

impl std::fmt::Display for NoAnswer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the VM stopped answering after its disk was moved")
    }
}

impl std::error::Error for NoAnswer {}

/// Its guest wasn't well in time, before the move or after it, and nobody says that it hangs.
#[derive(Debug)]
pub(crate) struct SlowAnswer;

impl std::fmt::Display for SlowAnswer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the VM's disk didn't answer in time")
    }
}

impl std::error::Error for SlowAnswer {}

/// Why a running VM isn't moved for now. Nothing failed, and asleep its disk is copied all the same.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Refused {
    /// Until it boots anew.
    Hung,
    /// Nor is any other, until the operator says so.
    Held,
}

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Hung => "the VM stopped answering after an earlier move and didn't boot since",
            Self::Held => "running VMs aren't moved while the file disk-copy-moves-held is there",
        })
    }
}

impl std::error::Error for Refused {}
