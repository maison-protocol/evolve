//! Promotion records: what `evo promote` and `evo revert` publish to `[live] source`.
//!
//! A batch file holds one or more records that a process applies in **one** snapshot
//! or not at all (RFC 0006, "Genome snapshot and epochs").
//!
//! Signing format (RFC 0006 unresolved question 1 is still open): an Ed25519
//! signature, as hex, over [`PromotionRecord::signing_bytes`], which is the record
//! serialized as JSON with the `signature` field empty, fields in declaration order.

use std::collections::{BTreeMap, BTreeSet};

use ed25519_dalek::{Signature, Signer, SigningKey, Verifier, VerifyingKey};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::live::config::Gate;

/// Parameter values of `~` constants, by name.
pub type Params = BTreeMap<String, f64>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Action {
    Promote,
    Revert,
}

/// The approval lineage event a record carries (RFC 0004).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Approval {
    pub variant: String,
    pub gate: Gate,
    /// `human:<handle>` or `runner:<name>`.
    pub actor: String,
    pub time: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PromotionRecord {
    pub action: Action,
    /// Fully qualified gene name, e.g. `billing.parse_price`.
    pub gene: String,
    /// Variant id, e.g. `billing.parse_price@gen-8#3f9a1c`.
    pub variant: String,
    /// The variant's source: its `gene def` clause or clauses.
    pub source: String,
    /// SHA-256 of `source`, as lowercase hex.
    pub source_hash: String,
    #[serde(default)]
    pub params: Params,
    pub approval: Option<Approval>,
    pub contract_hash: String,
    #[serde(default)]
    pub capabilities: BTreeSet<String>,
    #[serde(default)]
    pub footprint: BTreeSet<String>,
    #[serde(default)]
    pub conserved: BTreeMap<String, String>,
    /// The language version that evaluated the variant, `major.minor.patch`.
    pub language_version: String,
    #[serde(default)]
    pub signature: Option<String>,
}

/// A file in the promotion source.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Batch {
    pub records: Vec<PromotionRecord>,
}

impl PromotionRecord {
    /// The bytes a signature covers.
    pub fn signing_bytes(&self) -> Vec<u8> {
        let unsigned = PromotionRecord {
            signature: None,
            ..self.clone()
        };
        serde_json::to_vec(&unsigned).expect("a promotion record always serializes")
    }

    pub fn sign(&mut self, key: &SigningKey) {
        self.signature = None;
        let signature = key.sign(&self.signing_bytes());
        self.signature = Some(to_hex(&signature.to_bytes()));
    }

    /// True when the record carries a valid signature by one of `trusted`.
    pub fn signed_by_any(&self, trusted: &[VerifyingKey]) -> bool {
        let Some(bytes) = self.signature.as_deref().and_then(from_hex) else {
            return false;
        };
        let Ok(bytes) = <[u8; 64]>::try_from(bytes) else {
            return false;
        };
        let signature = Signature::from_bytes(&bytes);
        let message = self.signing_bytes();
        trusted
            .iter()
            .any(|key| key.verify(&message, &signature).is_ok())
    }
}

pub fn sha256_hex(data: &[u8]) -> String {
    to_hex(&Sha256::digest(data))
}

pub fn to_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn from_hex(text: &str) -> Option<Vec<u8>> {
    if text.len() % 2 != 0 || !text.is_ascii() {
        return None;
    }
    (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&text[i..i + 2], 16).ok())
        .collect()
}
