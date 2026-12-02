//! The genome manifest a binary carries: what it was built with, gene by gene.
//!
//! Swap checks 2 and 6 to 10 compare a promotion record with this manifest, never with
//! claims in the record itself (RFC 0006, "How a swap reaches a process"). A frozen
//! build embeds the same manifest read-only.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::live::record::Params;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GeneManifest {
    /// Variant id of the incumbent this binary was built with.
    pub incumbent: String,
    pub source_hash: String,
    #[serde(default)]
    pub params: Params,
    pub contract_hash: String,
    /// The gene's capability grant (RFC 0004).
    #[serde(default)]
    pub capabilities: BTreeSet<String>,
    /// The incumbent's state footprint (RFC 0006, "State footprint").
    #[serde(default)]
    pub footprint: BTreeSet<String>,
    /// Module-level names of the gene's module at build time, so the runtime can
    /// recompute a variant's footprint instead of trusting the record.
    #[serde(default)]
    pub module_names: BTreeSet<String>,
    /// `@frozen`: evolves offline, never swapped in this binary.
    #[serde(default)]
    pub frozen: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Manifest {
    /// The language version of this runtime, `major.minor.patch`.
    pub language_version: String,
    /// True for a binary built with `--frozen`.
    #[serde(default)]
    pub frozen_build: bool,
    /// Hashes of `@conserved` items (RFC 0004).
    #[serde(default)]
    pub conserved: BTreeMap<String, String>,
    pub genes: BTreeMap<String, GeneManifest>,
}

impl Manifest {
    /// The printable form a build shows and embeds.
    pub fn to_json(&self) -> String {
        serde_json::to_string_pretty(self).expect("a manifest always serializes")
    }

    pub fn from_json(text: &str) -> Result<Self, serde_json::Error> {
        serde_json::from_str(text)
    }
}

/// `major.minor` of a `major.minor.patch` version string.
pub(crate) fn major_minor(version: &str) -> Option<(u64, u64)> {
    let mut parts = version.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    Some((major, minor))
}
