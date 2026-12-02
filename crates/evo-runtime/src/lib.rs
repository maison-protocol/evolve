//! Evolve runtime core.
//!
//! Today this crate holds [`live`]: the runtime half of
//! [RFC 0006](../../../rfcs/0006-live-swapping.md) (draft), live swapping of gene
//! variants and frozen genomes. It does not depend on a compiler or an interpreter:
//! gene bodies are [`live::VariantCode`] values that a future interpreter, JIT, or test
//! supplies, and new variants are built through a [`live::Compiler`].

pub mod live;
