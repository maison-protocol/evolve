//! RFC 0006 test plan, "Concurrency model test": snapshot publication and pinning,
//! model-checked with loom for torn snapshots, use-after-unload, and leaks.
//!
//! RUSTFLAGS="--cfg loom" cargo test -p evo-runtime --test loom --release
#![cfg(loom)]

use evo_runtime::live::SnapshotCell;
use loom::{
    sync::{Arc, Mutex},
    thread,
};

/// A two-gene snapshot. Both genes always carry the same generation, so a reader that
/// sees them differ has seen a torn snapshot.
struct Genome {
    generation: u64,
    a: u64,
    b: u64,
    unloaded: Arc<Mutex<Vec<u64>>>,
}

impl Drop for Genome {
    fn drop(&mut self) {
        self.unloaded.lock().unwrap().push(self.generation);
    }
}

fn genome(generation: u64, unloaded: &Arc<Mutex<Vec<u64>>>) -> Genome {
    Genome {
        generation,
        a: generation,
        b: generation,
        unloaded: unloaded.clone(),
    }
}

#[test]
fn publication_is_atomic_and_pinned_snapshots_outlive_swaps() {
    loom::model(|| {
        let unloaded = Arc::new(Mutex::new(Vec::new()));
        let cell = Arc::new(SnapshotCell::new(genome(0, &unloaded)));

        let writer = {
            let (cell, unloaded) = (cell.clone(), unloaded.clone());
            thread::spawn(move || {
                drop(cell.publish(genome(1, &unloaded)));
                drop(cell.publish(genome(2, &unloaded)));
            })
        };
        let reader = {
            let (cell, unloaded) = (cell.clone(), unloaded.clone());
            thread::spawn(move || {
                let pinned = cell.load();
                assert_eq!(pinned.a, pinned.b, "torn snapshot");
                thread::yield_now();
                // Still pinned: its genome must not have been unloaded.
                assert!(!unloaded.lock().unwrap().contains(&pinned.generation));
                assert_eq!(pinned.a, pinned.generation);
                pinned.generation
            })
        };
        writer.join().unwrap();
        let seen = reader.join().unwrap();
        assert!(seen <= 2);
        assert_eq!(cell.load().generation, 2, "the last publication wins");

        drop(cell);
        let mut unloaded = unloaded.lock().unwrap().clone();
        unloaded.sort_unstable();
        assert_eq!(unloaded, [0, 1, 2], "every snapshot unloaded exactly once");
    });
}
