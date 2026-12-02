//! Frozen genomes (RFC 0006, "Frozen builds").
//!
//! A frozen genome calls each gene's incumbent directly. It has no snapshot, no pin,
//! no promotion reader, and no method that loads a variant: the type offers no path
//! by which code could change at run time. `~` constants are folded from the
//! embedded manifest, and `Ctx::variant` reports manifest ids for Lessons.

use std::{collections::BTreeMap, sync::Arc};

use crate::live::{
    manifest::Manifest,
    runtime::{CallError, Code, Ctx, StartError, VariantCode},
};

pub struct FrozenGenome<V> {
    inner: Arc<FrozenInner<V>>,
}

struct FrozenInner<V> {
    manifest: Manifest,
    codes: BTreeMap<String, Code<V>>,
}

impl<V> Clone for FrozenGenome<V> {
    fn clone(&self) -> Self {
        FrozenGenome {
            inner: Arc::clone(&self.inner),
        }
    }
}

/// Collects incumbent code for a frozen genome.
pub struct FrozenBuilder<V> {
    manifest: Manifest,
    codes: BTreeMap<String, Code<V>>,
}

impl<V: Clone + Send + Sync + 'static> FrozenBuilder<V> {
    pub fn incumbent(mut self, gene: &str, code: impl VariantCode<V>) -> Self {
        self.codes.insert(gene.to_string(), Arc::new(code));
        self
    }

    /// Requires a manifest built with `--frozen` and code for every gene in it.
    pub fn build(self) -> Result<FrozenGenome<V>, StartError> {
        if !self.manifest.frozen_build {
            return Err(StartError::Frozen);
        }
        if let Some(gene) = self
            .codes
            .keys()
            .find(|g| !self.manifest.genes.contains_key(*g))
        {
            return Err(StartError::UnknownGene(gene.clone()));
        }
        if let Some(gene) = self
            .manifest
            .genes
            .keys()
            .find(|g| !self.codes.contains_key(*g))
        {
            return Err(StartError::MissingCode(gene.clone()));
        }
        Ok(FrozenGenome {
            inner: Arc::new(FrozenInner {
                manifest: self.manifest,
                codes: self.codes,
            }),
        })
    }
}

impl<V: Clone + Send + Sync + 'static> FrozenGenome<V> {
    pub fn builder(manifest: Manifest) -> FrozenBuilder<V> {
        FrozenBuilder {
            manifest,
            codes: BTreeMap::new(),
        }
    }

    /// A direct call to the gene's incumbent.
    pub fn call(&self, gene: &str, args: V) -> Result<V, CallError> {
        let code = self
            .inner
            .codes
            .get(gene)
            .ok_or_else(|| CallError::UnknownGene(gene.to_string()))?;
        let ctx = Ctx::frozen(self.clone(), Some(gene.to_string()));
        code.call(&ctx, args).map_err(CallError::Failed)
    }

    /// The embedded, read-only genome manifest.
    pub fn manifest(&self) -> &Manifest {
        &self.inner.manifest
    }
}
