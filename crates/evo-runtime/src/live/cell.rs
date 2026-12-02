//! The snapshot cell: publication of immutable snapshots, read-copy-update style.
//!
//! Readers clone the current `Arc` and keep it for as long as they need a consistent
//! view (a pinned extent, RFC 0006 "Call pinning"). A writer builds a complete new
//! snapshot and replaces the pointer in one step, so no reader ever sees half of a
//! multi-gene swap. Old snapshots are freed when their last reader drops them.
//!
//! Under `--cfg loom` the cell is built on loom's types, so `tests/loom.rs` can
//! model-check publication and pinning for torn snapshots and use-after-unload.

#[cfg(loom)]
use loom::sync::{Arc, RwLock};
#[cfg(not(loom))]
use std::sync::{Arc, RwLock};

/// Holds the current snapshot.
pub struct SnapshotCell<T> {
    current: RwLock<Arc<T>>,
}

impl<T> SnapshotCell<T> {
    pub fn new(initial: T) -> Self {
        SnapshotCell {
            current: RwLock::new(Arc::new(initial)),
        }
    }

    /// The current snapshot. The caller pins it by holding the returned `Arc`.
    pub fn load(&self) -> Arc<T> {
        // A poisoned lock still holds a complete snapshot: publication is one
        // pointer store, so there is no partial state to protect against.
        match self.current.read() {
            Ok(guard) => Arc::clone(&guard),
            Err(poisoned) => Arc::clone(&poisoned.into_inner()),
        }
    }

    /// Publishes `next` and returns the snapshot it replaced.
    pub fn publish(&self, next: T) -> Arc<T> {
        let next = Arc::new(next);
        let mut guard = match self.current.write() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        std::mem::replace(&mut *guard, next)
    }
}
