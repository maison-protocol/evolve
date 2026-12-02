//! Live swapping and frozen genomes: the runtime half of RFC 0006 (draft).
//!
//! - [`Runtime`] holds the genome snapshot. [`Runtime::call`] is an outermost gene
//!   call: it pins the current snapshot, and every nested call through [`Ctx::call`]
//!   resolves through that pin.
//! - [`Runtime::poll_source`] pulls promotion records from `[live] source`, runs the
//!   eleven swap checks ([`SwapCheck`]), and publishes a batch in one snapshot or
//!   refuses all of it. Every refusal records `swap_refused` and a Lesson.
//! - Old variants drain while anything still references them; `max_draining` bounds
//!   them and `retain_warm` keeps previous incumbents compiled for instant reverts.
//! - After a swap, invariants are checked on every call during `probation` and on a
//!   sample afterwards; a violation during probation reverts on its own.
//! - [`FrozenGenome`] is a frozen build's genome: direct calls, no swap path.
//!
//! Not here yet, because the pieces they need don't exist: JIT specialization caches,
//! codegen for frozen builds (inlining, folding, symbol checks), an HTTPS promotion
//! source, and populations.

//!
//! Under `--cfg loom` only the snapshot cell is compiled, on loom's types, so that
//! `tests/loom.rs` can model-check it.

mod cell;
#[cfg(not(loom))]
pub mod config;
#[cfg(not(loom))]
pub mod events;
#[cfg(not(loom))]
pub mod footprint;
#[cfg(not(loom))]
mod frozen;
#[cfg(not(loom))]
pub mod manifest;
#[cfg(not(loom))]
pub mod record;
#[cfg(not(loom))]
mod runtime;

#[doc(hidden)]
pub use cell::SnapshotCell;
#[cfg(not(loom))]
pub use config::{Gate, LiveConfig, Origin};
#[cfg(not(loom))]
pub use events::{EventKind, EventSink, JsonlLog, Lesson, LessonSink, LineageEvent, MemoryLog};
#[cfg(not(loom))]
pub use frozen::{FrozenBuilder, FrozenGenome};
#[cfg(not(loom))]
pub use manifest::{GeneManifest, Manifest};
#[cfg(not(loom))]
pub use record::{Action, Approval, Batch, Params, PromotionRecord};
#[cfg(not(loom))]
pub use runtime::{
    CallError, Clock, Code, Compiler, Ctx, Failure, Identity, Invariant, ManualClock, PollReport,
    Refusal, Runtime, RuntimeBuilder, StartError, SwapCheck, SystemClock, VariantCode,
    VariantHandle,
};
