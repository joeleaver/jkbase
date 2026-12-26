//! Whose memory snapshot is on its way to the disk. A copy that reads a disk stops meanwhile, or the
//! sleep, for which the VM is paused, takes longer.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};

/// Shared by all its clones, and read without the platform lock.
#[derive(Clone, Default)]
pub(crate) struct Writing(Arc<Mutex<HashMap<String, usize>>>);

/// One snapshot being written. Held by whoever may still write it, a thread that nobody waits for any
/// more included; the id is out of the set when the last one has gone, a panic's unwinding too, though that
/// leaves an adopted Firecracker alive, which may still be writing.
#[derive(Clone)]
pub(crate) struct Writer(#[allow(dead_code)] Arc<Entry>);

struct Entry {
    all: Writing,
    id: String,
}

impl Writing {
    pub(crate) fn begin(&self, id: &str) -> Writer {
        *self.ids().entry(id.to_string()).or_default() += 1;
        Writer(Arc::new(Entry {
            all: self.clone(),
            id: id.to_string(),
        }))
    }

    /// The ids of those VMs.
    // The copy job is its caller, once it is there: this then says that it can go.
    #[cfg_attr(not(test), expect(dead_code))]
    pub(crate) fn now(&self) -> Vec<String> {
        self.ids().keys().cloned().collect()
    }

    /// Never held while anything waits.
    fn ids(&self) -> MutexGuard<'_, HashMap<String, usize>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl Drop for Entry {
    fn drop(&mut self) {
        let mut ids = self.all.ids();
        // One that was called off may be on its last bytes when the VM's next sleep begins.
        if let Some(n) = ids.get_mut(&self.id) {
            *n -= 1;
            if *n == 0 {
                ids.remove(&self.id);
            }
        }
    }
}
