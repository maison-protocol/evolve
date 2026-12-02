//! The live runtime: genome snapshots, call pinning, swap checks, draining,
//! probation, and the promotion-source reader (RFC 0006).

use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    fmt,
    panic::{AssertUnwindSafe, catch_unwind},
    path::Path,
    sync::{
        Arc, Mutex, MutexGuard, Weak,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use crate::live::{
    cell::SnapshotCell,
    config::{LiveConfig, Origin},
    events::{EventKind, EventSink, Lesson, LessonSink, LessonSite, LineageEvent, now_rfc3339},
    footprint::{contract_hash, footprint_with, short_name},
    frozen::FrozenGenome,
    manifest::{Manifest, major_minor},
    record::{Action, Batch, Params, PromotionRecord, sha256_hex},
};

// ------------------------------------------------------------------ gene code

/// A failure raised by gene code. It becomes a Lesson where the caller records one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Failure {
    pub kind: String,
    pub message: String,
}

impl Failure {
    pub fn new(kind: impl Into<String>, message: impl Into<String>) -> Self {
        Failure {
            kind: kind.into(),
            message: message.into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CallError {
    UnknownGene(String),
    Failed(Failure),
    /// An invariant failed on this call. During probation the runtime has already
    /// reverted the gene when this is returned.
    InvariantViolated {
        gene: String,
        variant: String,
        invariant: String,
    },
}

impl fmt::Display for CallError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CallError::UnknownGene(gene) => write!(f, "no gene named `{gene}`"),
            CallError::Failed(failure) => write!(f, "{}: {}", failure.kind, failure.message),
            CallError::InvariantViolated {
                gene,
                variant,
                invariant,
            } => write!(f, "invariant `{invariant}` of `{gene}` failed on {variant}"),
        }
    }
}

impl std::error::Error for CallError {}

/// The compiled body of one variant. An interpreter, a JIT, or a test provides it.
/// Nested gene calls go through `ctx`, so they resolve through the caller's pin.
pub trait VariantCode<V>: Send + Sync + 'static {
    fn call(&self, ctx: &Ctx<V>, args: V) -> Result<V, Failure>;
}

impl<V, F> VariantCode<V> for F
where
    F: Fn(&Ctx<V>, V) -> Result<V, Failure> + Send + Sync + 'static,
{
    fn call(&self, ctx: &Ctx<V>, args: V) -> Result<V, Failure> {
        self(ctx, args)
    }
}

pub type Code<V> = Arc<dyn VariantCode<V>>;

/// Builds variant code from source fetched from the promotion source (check 11).
/// A panic inside `compile` is caught and refuses the swap.
pub trait Compiler<V>: Send + Sync {
    fn compile(&self, gene: &str, source: &str) -> Result<Code<V>, String>;
}

/// An invariant over one call: `(arguments, result) -> holds`.
pub type Invariant<V> = Arc<dyn Fn(&V, &V) -> bool + Send + Sync>;

/// Monotonic time for probation windows.
pub trait Clock: Send + Sync {
    fn now(&self) -> Duration;
}

pub struct SystemClock(Instant);

impl Default for SystemClock {
    fn default() -> Self {
        SystemClock(Instant::now())
    }
}

impl Clock for SystemClock {
    fn now(&self) -> Duration {
        self.0.elapsed()
    }
}

/// A clock that moves only when told to. For tests.
#[derive(Default)]
pub struct ManualClock(Mutex<Duration>);

impl ManualClock {
    pub fn advance(&self, by: Duration) {
        if let Ok(mut now) = self.0.lock() {
            *now += by;
        }
    }
}

impl Clock for ManualClock {
    fn now(&self) -> Duration {
        self.0.lock().map(|now| *now).unwrap_or_default()
    }
}

// ------------------------------------------------------------------ identity

/// Who this process is, for events and Lessons.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Identity {
    pub project: String,
    pub process: String,
    pub origin: Origin,
}

impl Identity {
    pub fn new(project: impl Into<String>, process: impl Into<String>, origin: Origin) -> Self {
        Identity {
            project: project.into(),
            process: process.into(),
            origin,
        }
    }

    fn runtime_actor(&self) -> String {
        format!("runtime:{}", self.process)
    }
}

/// State a loaded variant needs after the runtime that loaded it is gone.
struct Shared {
    identity: Identity,
    events: Arc<dyn EventSink>,
    epoch: AtomicU64,
}

impl Shared {
    fn event(
        &self,
        kind: EventKind,
        gene: &str,
        variant: &str,
        actor: String,
        reason: Option<String>,
    ) {
        self.events.event(LineageEvent {
            kind,
            gene: gene.to_string(),
            variant: variant.to_string(),
            process: self.identity.process.clone(),
            origin: self.identity.origin,
            epoch: self.epoch.load(Ordering::SeqCst),
            actor,
            reason,
            time: now_rfc3339(),
        });
    }
}

// ------------------------------------------------------------------ snapshots

/// One load of one variant. Snapshots, pinned extents, and retained closures hold it;
/// when the last of them lets go, the code is unloaded and `drained` is recorded.
pub(crate) struct LoadedVariant<V> {
    gene: String,
    id: String,
    source_hash: String,
    params: Params,
    code: Code<V>,
    shared: Arc<Shared>,
}

impl<V> Drop for LoadedVariant<V> {
    fn drop(&mut self) {
        let actor = self.shared.identity.runtime_actor();
        self.shared
            .event(EventKind::Drained, &self.gene, &self.id, actor, None);
    }
}

/// An immutable map from every swappable gene to one loaded variant.
pub(crate) struct Snapshot<V> {
    epoch: u64,
    genes: BTreeMap<String, Arc<LoadedVariant<V>>>,
}

/// A compiled previous incumbent, kept so a revert needs no compile.
struct WarmEntry<V> {
    id: String,
    source_hash: String,
    params: Params,
    code: Code<V>,
}

impl<V> Clone for WarmEntry<V> {
    fn clone(&self) -> Self {
        WarmEntry {
            id: self.id.clone(),
            source_hash: self.source_hash.clone(),
            params: self.params.clone(),
            code: Arc::clone(&self.code),
        }
    }
}

struct Probation<V> {
    variant: String,
    until: Duration,
    previous: WarmEntry<V>,
}

struct GeneState<V> {
    warm: VecDeque<WarmEntry<V>>,
    loaded: Vec<Weak<LoadedVariant<V>>>,
    probation: Option<Probation<V>>,
    sampled_calls: u64,
    approved: BTreeSet<String>,
    extinct: BTreeSet<String>,
}

impl<V> Default for GeneState<V> {
    fn default() -> Self {
        GeneState {
            warm: VecDeque::new(),
            loaded: Vec::new(),
            probation: None,
            sampled_calls: 0,
            approved: BTreeSet::new(),
            extinct: BTreeSet::new(),
        }
    }
}

struct Writer<V> {
    genes: BTreeMap<String, GeneState<V>>,
    /// Source files already handled, by name and content hash.
    seen: BTreeSet<String>,
    source_warned: bool,
}

struct Inner<V> {
    cell: SnapshotCell<Snapshot<V>>,
    writer: Mutex<Writer<V>>,
    config: LiveConfig,
    manifest: Manifest,
    compiler: Arc<dyn Compiler<V>>,
    lessons: Arc<dyn LessonSink>,
    shared: Arc<Shared>,
    clock: Arc<dyn Clock>,
    invariants: BTreeMap<String, Vec<(String, Invariant<V>)>>,
    compiles: AtomicU64,
}

// ------------------------------------------------------------------ swap checks

/// The checks a runtime performs before it accepts a swap, numbered as in RFC 0006
/// "How a swap reaches a process".
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SwapCheck {
    Origin,
    Swappable,
    SourceHash,
    Approval,
    Signature,
    Contract,
    Capabilities,
    Footprint,
    Conserved,
    LanguageVersion,
    Compiles,
}

impl SwapCheck {
    pub const ALL: [SwapCheck; 11] = [
        SwapCheck::Origin,
        SwapCheck::Swappable,
        SwapCheck::SourceHash,
        SwapCheck::Approval,
        SwapCheck::Signature,
        SwapCheck::Contract,
        SwapCheck::Capabilities,
        SwapCheck::Footprint,
        SwapCheck::Conserved,
        SwapCheck::LanguageVersion,
        SwapCheck::Compiles,
    ];

    /// The check's number in the RFC's list.
    pub fn number(self) -> usize {
        Self::ALL.iter().position(|c| *c == self).unwrap_or(0) + 1
    }

    /// The `reason` recorded on `swap_refused`.
    pub fn reason(self) -> &'static str {
        match self {
            SwapCheck::Origin => "origin",
            SwapCheck::Swappable => "swappable",
            SwapCheck::SourceHash => "source_hash",
            SwapCheck::Approval => "approval",
            SwapCheck::Signature => "signature",
            SwapCheck::Contract => "contract",
            SwapCheck::Capabilities => "capabilities",
            SwapCheck::Footprint => "footprint",
            SwapCheck::Conserved => "conserved",
            SwapCheck::LanguageVersion => "language_version",
            SwapCheck::Compiles => "compile",
        }
    }
}

/// Why a swap was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    Check {
        check: SwapCheck,
        gene: String,
        variant: String,
        detail: String,
    },
    /// Too many variants of one gene are draining (`max_draining`).
    RetentionLimit { gene: String, variant: String },
    /// The batch file could not be read as promotion records.
    Malformed { file: String, detail: String },
}

impl Refusal {
    /// The `reason` recorded on `swap_refused`.
    pub fn reason(&self) -> &'static str {
        match self {
            Refusal::Check { check, .. } => check.reason(),
            Refusal::RetentionLimit { .. } => "retention_limit",
            Refusal::Malformed { .. } => "malformed",
        }
    }

    pub fn check(&self) -> Option<SwapCheck> {
        match self {
            Refusal::Check { check, .. } => Some(*check),
            _ => None,
        }
    }
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Refusal::Check {
                check,
                gene,
                variant,
                detail,
            } => write!(
                f,
                "swap of {gene} to {variant} refused by check {} ({}): {detail}",
                check.number(),
                check.reason()
            ),
            Refusal::RetentionLimit { gene, variant } => write!(
                f,
                "swap of {gene} to {variant} refused: too many variants are still draining (max_draining)"
            ),
            Refusal::Malformed { file, detail } => {
                write!(f, "promotion file {file} is not a valid batch: {detail}")
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StartError {
    /// The build is frozen: use [`FrozenGenome`], which has no swap machinery.
    Frozen,
    MissingCode(String),
    UnknownGene(String),
}

impl fmt::Display for StartError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            StartError::Frozen => f.write_str(
                "this build is frozen ([build] frozen = true or a --frozen manifest): it has no live runtime",
            ),
            StartError::MissingCode(gene) => write!(f, "no incumbent code for gene `{gene}`"),
            StartError::UnknownGene(gene) => write!(f, "`{gene}` is not in the manifest"),
        }
    }
}

impl std::error::Error for StartError {}

/// What one poll of the promotion source did.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct PollReport {
    /// Files applied, with the epoch each published.
    pub applied: Vec<(String, u64)>,
    pub refused: Vec<(String, Refusal)>,
    /// The source could not be read; the snapshot is unchanged.
    pub unreachable: bool,
}

// ------------------------------------------------------------------ the runtime

/// A live genome. Cheap to clone; all clones share one process genome.
pub struct Runtime<V> {
    inner: Arc<Inner<V>>,
}

impl<V> Clone for Runtime<V> {
    fn clone(&self) -> Self {
        Runtime {
            inner: Arc::clone(&self.inner),
        }
    }
}

pub struct RuntimeBuilder<V> {
    config: LiveConfig,
    identity: Identity,
    manifest: Manifest,
    compiler: Arc<dyn Compiler<V>>,
    codes: BTreeMap<String, Code<V>>,
    invariants: BTreeMap<String, Vec<(String, Invariant<V>)>>,
    events: Arc<dyn EventSink>,
    lessons: Arc<dyn LessonSink>,
    clock: Arc<dyn Clock>,
}

struct NullLog;
impl EventSink for NullLog {
    fn event(&self, _: LineageEvent) {}
}
impl LessonSink for NullLog {
    fn lesson(&self, _: Lesson) {}
}

impl<V: Clone + Send + Sync + 'static> RuntimeBuilder<V> {
    /// The incumbent code for `gene`, as compiled into this binary.
    pub fn incumbent(mut self, gene: &str, code: impl VariantCode<V>) -> Self {
        self.codes.insert(gene.to_string(), Arc::new(code));
        self
    }

    /// An invariant from the gene's fitness block (RFC 0003), checked on every call
    /// during probation and on a sample of calls afterwards.
    pub fn invariant(
        mut self,
        gene: &str,
        name: &str,
        holds: impl Fn(&V, &V) -> bool + Send + Sync + 'static,
    ) -> Self {
        self.invariants
            .entry(gene.to_string())
            .or_default()
            .push((name.to_string(), Arc::new(holds)));
        self
    }

    pub fn events(mut self, sink: Arc<dyn EventSink>) -> Self {
        self.events = sink;
        self
    }

    pub fn lessons(mut self, sink: Arc<dyn LessonSink>) -> Self {
        self.lessons = sink;
        self
    }

    pub fn clock(mut self, clock: Arc<dyn Clock>) -> Self {
        self.clock = clock;
        self
    }

    pub fn start(self) -> Result<Runtime<V>, StartError> {
        if self.config.frozen || self.manifest.frozen_build {
            return Err(StartError::Frozen);
        }
        if let Some(gene) = self
            .codes
            .keys()
            .find(|g| !self.manifest.genes.contains_key(*g))
        {
            return Err(StartError::UnknownGene(gene.clone()));
        }
        let shared = Arc::new(Shared {
            identity: self.identity,
            events: self.events,
            epoch: AtomicU64::new(0),
        });
        let mut genes = BTreeMap::new();
        let mut states = BTreeMap::new();
        for (name, gm) in &self.manifest.genes {
            let code = self
                .codes
                .get(name)
                .cloned()
                .ok_or_else(|| StartError::MissingCode(name.clone()))?;
            let loaded = Arc::new(LoadedVariant {
                gene: name.clone(),
                id: gm.incumbent.clone(),
                source_hash: gm.source_hash.clone(),
                params: gm.params.clone(),
                code,
                shared: Arc::clone(&shared),
            });
            let mut state = GeneState::default();
            state.loaded.push(Arc::downgrade(&loaded));
            state.approved.insert(gm.incumbent.clone());
            states.insert(name.clone(), state);
            genes.insert(name.clone(), loaded);
        }
        Ok(Runtime {
            inner: Arc::new(Inner {
                cell: SnapshotCell::new(Snapshot { epoch: 0, genes }),
                writer: Mutex::new(Writer {
                    genes: states,
                    seen: BTreeSet::new(),
                    source_warned: false,
                }),
                config: self.config,
                manifest: self.manifest,
                compiler: self.compiler,
                lessons: self.lessons,
                shared,
                clock: self.clock,
                invariants: self.invariants,
                compiles: AtomicU64::new(0),
            }),
        })
    }
}

impl<V: Clone + Send + Sync + 'static> Runtime<V> {
    pub fn builder(
        config: LiveConfig,
        identity: Identity,
        manifest: Manifest,
        compiler: Arc<dyn Compiler<V>>,
    ) -> RuntimeBuilder<V> {
        RuntimeBuilder {
            config,
            identity,
            manifest,
            compiler,
            codes: BTreeMap::new(),
            invariants: BTreeMap::new(),
            events: Arc::new(NullLog),
            lessons: Arc::new(NullLog),
            clock: Arc::new(SystemClock::default()),
        }
    }

    /// An outermost gene call: pins the current snapshot for its whole extent.
    pub fn call(&self, gene: &str, args: V) -> Result<V, CallError> {
        self.pin().call(gene, args)
    }

    /// The context an outermost gene call gets: the current snapshot, pinned for as
    /// long as the context (or a clone of it) lives. Clones sent to spawned tasks keep
    /// the same pin, as RFC 0006 requires.
    pub fn pin(&self) -> Ctx<V> {
        Ctx {
            dispatch: Dispatch::Live {
                rt: self.clone(),
                snap: self.inner.cell.load(),
                current: None,
            },
        }
    }

    pub fn epoch(&self) -> u64 {
        self.inner.cell.load().epoch
    }

    /// The live variant id of `gene` in the newest snapshot.
    pub fn incumbent(&self, gene: &str) -> Option<String> {
        self.inner.cell.load().genes.get(gene).map(|v| v.id.clone())
    }

    pub fn manifest(&self) -> &Manifest {
        &self.inner.manifest
    }

    /// How many variants of `gene` other than the live one are still loaded.
    pub fn draining(&self, gene: &str) -> usize {
        let mut writer = self.writer();
        let current = self.inner.cell.load();
        self.count_draining(&mut writer, &current, gene)
    }

    /// Variant ids of `gene` marked extinct in this process.
    pub fn extinct(&self, gene: &str) -> BTreeSet<String> {
        self.writer()
            .genes
            .get(gene)
            .map(|g| g.extinct.clone())
            .unwrap_or_default()
    }

    /// How many times the compiler has run (parametric swaps and warm reverts don't).
    pub fn compile_count(&self) -> u64 {
        self.inner.compiles.load(Ordering::SeqCst)
    }

    /// Reads `[live] source` and applies every batch file it has not seen yet, in file
    /// name order. This is the only way a process takes on a new variant: it pulls
    /// records, compiles source it fetched and hashed itself, and never accepts code
    /// pushed to it.
    pub fn poll_source(&self) -> PollReport {
        let mut report = PollReport::default();
        let Some(dir) = self.inner.config.source.clone() else {
            return report;
        };
        let entries = match list_batches(&dir) {
            Ok(entries) => entries,
            Err(detail) => {
                report.unreachable = true;
                let mut writer = self.writer();
                if !writer.source_warned {
                    writer.source_warned = true;
                    drop(writer);
                    self.lesson(
                        "live.source_unreachable",
                        "warn",
                        format!(
                            "promotion source {} is unreachable ({detail}); keeping the current snapshot and retrying",
                            dir.display()
                        ),
                        None,
                        None,
                    );
                }
                return report;
            }
        };
        self.writer().source_warned = false;
        for (name, text) in entries {
            let key = format!("{name}#{}", sha256_hex(text.as_bytes()));
            if self.writer().seen.contains(&key) {
                continue;
            }
            let outcome = match serde_json::from_str::<Batch>(&text) {
                Ok(batch) => self.apply(&batch),
                Err(e) => {
                    let refusal = Refusal::Malformed {
                        file: name.clone(),
                        detail: e.to_string(),
                    };
                    self.lesson(
                        "live.swap_refused",
                        "error",
                        refusal.to_string(),
                        None,
                        None,
                    );
                    Err(refusal)
                }
            };
            self.writer().seen.insert(key);
            match outcome {
                Ok(epoch) => report.applied.push((name, epoch)),
                Err(refusal) => report.refused.push((name, refusal)),
            }
        }
        report
    }

    // -------------------------------------------------------------- internals

    fn writer(&self) -> MutexGuard<'_, Writer<V>> {
        // A panic while holding the lock leaves no partial snapshot: publication is a
        // single pointer store. Keep going with the state as it is.
        self.inner
            .writer
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn lesson(
        &self,
        kind: &str,
        severity: &'static str,
        message: String,
        gene: Option<&str>,
        variant: Option<&str>,
    ) {
        let identity = &self.inner.shared.identity;
        let site = match gene {
            Some(gene) => LessonSite {
                module: gene
                    .rsplit_once('.')
                    .map_or("main", |(module, _)| module)
                    .to_string(),
                function: short_name(gene).to_string(),
                gene: Some(gene.to_string()),
                variant: variant.map(str::to_string),
            },
            None => LessonSite {
                module: "evo.runtime.live".to_string(),
                function: "poll_source".to_string(),
                gene: None,
                variant: None,
            },
        };
        self.inner.lessons.lesson(Lesson::new(
            &identity.project,
            identity.origin,
            kind,
            severity,
            message,
            site,
        ));
    }

    fn refuse(&self, refusal: &Refusal) {
        let (gene, variant) = match refusal {
            Refusal::Check { gene, variant, .. } | Refusal::RetentionLimit { gene, variant } => {
                (gene.as_str(), variant.as_str())
            }
            Refusal::Malformed { .. } => return,
        };
        self.inner.shared.event(
            EventKind::SwapRefused,
            gene,
            variant,
            self.inner.shared.identity.runtime_actor(),
            Some(refusal.reason().to_string()),
        );
        self.lesson(
            "live.swap_refused",
            "error",
            refusal.to_string(),
            Some(gene),
            Some(variant),
        );
    }

    /// Applies a batch in one snapshot, or refuses all of it.
    fn apply(&self, batch: &Batch) -> Result<u64, Refusal> {
        let mut writer = self.writer();
        let current = self.inner.cell.load();
        let mut staged = Vec::new();
        let mut genes_in_batch = BTreeSet::new();
        for record in &batch.records {
            let result = if genes_in_batch.insert(record.gene.clone()) {
                self.check(&writer, &current, record)
            } else {
                Err(Refusal::Check {
                    check: SwapCheck::Swappable,
                    gene: record.gene.clone(),
                    variant: record.variant.clone(),
                    detail: "the batch names this gene twice".to_string(),
                })
            };
            match result {
                Ok(entry) => staged.push((record, entry)),
                Err(refusal) => {
                    self.refuse(&refusal);
                    return Err(refusal);
                }
            }
        }
        for (record, _) in &staged {
            let draining = self.count_draining(&mut writer, &current, &record.gene);
            // The outgoing incumbent may keep draining after the swap: count it.
            if draining + 1 > self.inner.config.max_draining {
                let refusal = Refusal::RetentionLimit {
                    gene: record.gene.clone(),
                    variant: record.variant.clone(),
                };
                self.refuse(&refusal);
                return Err(refusal);
            }
        }
        let changes = staged
            .iter()
            .map(|(record, entry)| (record.gene.clone(), entry.clone()))
            .collect::<Vec<_>>();
        let epoch = self.publish(&mut writer, &current, changes);
        for (record, _) in &staged {
            let state = writer.genes.entry(record.gene.clone()).or_default();
            state.approved.insert(record.variant.clone());
            state.extinct.remove(&record.variant);
            self.inner.shared.event(
                EventKind::Swapped,
                &record.gene,
                &record.variant,
                self.inner.shared.identity.runtime_actor(),
                None,
            );
        }
        drop(current);
        Ok(epoch)
    }

    /// Publishes a snapshot with `changes` applied. Must hold the writer lock.
    /// Starts probation for every changed gene.
    fn publish(
        &self,
        writer: &mut Writer<V>,
        current: &Arc<Snapshot<V>>,
        changes: Vec<(String, WarmEntry<V>)>,
    ) -> u64 {
        let epoch = current.epoch + 1;
        let mut genes = current.genes.clone();
        let now = self.inner.clock.now();
        for (gene, entry) in changes {
            let loaded = Arc::new(LoadedVariant {
                gene: gene.clone(),
                id: entry.id.clone(),
                source_hash: entry.source_hash.clone(),
                params: entry.params.clone(),
                code: Arc::clone(&entry.code),
                shared: Arc::clone(&self.inner.shared),
            });
            let state = writer.genes.entry(gene.clone()).or_default();
            state.loaded.push(Arc::downgrade(&loaded));
            if let Some(old) = genes.insert(gene.clone(), loaded) {
                let previous = WarmEntry {
                    id: old.id.clone(),
                    source_hash: old.source_hash.clone(),
                    params: old.params.clone(),
                    code: Arc::clone(&old.code),
                };
                state
                    .warm
                    .retain(|w| w.id != previous.id && w.id != entry.id);
                state.warm.push_front(previous.clone());
                state.warm.truncate(self.inner.config.retain_warm);
                state.probation = Some(Probation {
                    variant: entry.id.clone(),
                    until: now + self.inner.config.probation,
                    previous,
                });
                state.sampled_calls = 0;
            }
        }
        self.inner.shared.epoch.store(epoch, Ordering::SeqCst);
        // The replaced snapshot is freed here unless a pinned extent still holds it.
        drop(self.inner.cell.publish(Snapshot { epoch, genes }));
        epoch
    }

    fn count_draining(&self, writer: &mut Writer<V>, current: &Snapshot<V>, gene: &str) -> usize {
        let Some(state) = writer.genes.get_mut(gene) else {
            return 0;
        };
        state.loaded.retain(|w| w.strong_count() > 0);
        let live = current.genes.get(gene).map(Arc::as_ptr);
        state
            .loaded
            .iter()
            .filter(|w| Some(w.as_ptr()) != live)
            .count()
    }

    /// Checks 1 to 11. Returns the code to load.
    fn check(
        &self,
        writer: &Writer<V>,
        current: &Snapshot<V>,
        record: &PromotionRecord,
    ) -> Result<WarmEntry<V>, Refusal> {
        let config = &self.inner.config;
        let manifest = &self.inner.manifest;
        let origin = self.inner.shared.identity.origin;
        let refuse = |check: SwapCheck, detail: String| Refusal::Check {
            check,
            gene: record.gene.clone(),
            variant: record.variant.clone(),
            detail,
        };

        // 1. This process's origin accepts swaps.
        if !config.origins.contains(&origin) {
            return Err(refuse(
                SwapCheck::Origin,
                format!("origin `{origin}` is not listed in [live] origins"),
            ));
        }
        // 2. The gene is swappable in this binary.
        let Some(gm) = manifest.genes.get(&record.gene) else {
            return Err(refuse(
                SwapCheck::Swappable,
                "the gene is not in this binary".into(),
            ));
        };
        if gm.frozen || manifest.frozen_build {
            return Err(refuse(
                SwapCheck::Swappable,
                "the gene is @frozen in this binary".into(),
            ));
        }
        // 3. The source hashes to source_hash.
        let actual = sha256_hex(record.source.as_bytes());
        if actual != record.source_hash {
            return Err(refuse(
                SwapCheck::SourceHash,
                format!(
                    "source hashes to {actual}, record says {}",
                    record.source_hash
                ),
            ));
        }
        // 4. An approval from a gate evo.toml allows for this origin. A revert to a
        //    variant this process already ran needs no new gate.
        let state = writer.genes.get(&record.gene);
        let already_approved = record.action == Action::Revert
            && state.is_some_and(|s| s.approved.contains(&record.variant));
        if !already_approved {
            let allowed = config.allowed_gates(&record.gene, origin);
            match &record.approval {
                None => {
                    return Err(refuse(
                        SwapCheck::Approval,
                        "the record has no approval".into(),
                    ));
                }
                Some(a) if a.variant != record.variant => {
                    return Err(refuse(
                        SwapCheck::Approval,
                        format!("the approval is for {}, not this variant", a.variant),
                    ));
                }
                Some(a) if !allowed.contains(&a.gate) => {
                    return Err(refuse(
                        SwapCheck::Approval,
                        format!(
                            "gate `{:?}` is not allowed for this gene at origin `{origin}`",
                            a.gate
                        )
                        .to_lowercase(),
                    ));
                }
                Some(_) => {}
            }
        }
        // 5. Signed by a trusted key in staging and prod. A signature that is present
        //    but invalid is refused everywhere.
        let signed = record.signed_by_any(&config.trust);
        if origin.requires_signature() && !signed {
            return Err(refuse(
                SwapCheck::Signature,
                format!("origin `{origin}` requires a record signed by a key in [live] trust"),
            ));
        }
        if record.signature.is_some() && !signed {
            return Err(refuse(
                SwapCheck::Signature,
                "the signature does not verify".into(),
            ));
        }
        // 6. The contract matches the binary, as claimed and as recomputed.
        if record.contract_hash != gm.contract_hash {
            return Err(refuse(
                SwapCheck::Contract,
                "the record's contract hash differs from this binary's".into(),
            ));
        }
        match contract_hash(&record.source, &record.gene) {
            Ok(hash) if hash == gm.contract_hash => {}
            Ok(_) => {
                return Err(refuse(
                    SwapCheck::Contract,
                    "the variant source changes the gene's signature".into(),
                ));
            }
            Err(e) => return Err(refuse(SwapCheck::Contract, e.to_string())),
        }
        // 7. Capabilities within the binary's grant.
        let extra: Vec<_> = record
            .capabilities
            .difference(&gm.capabilities)
            .cloned()
            .collect();
        if !extra.is_empty() {
            return Err(refuse(
                SwapCheck::Capabilities,
                format!(
                    "capabilities beyond this binary's grant: {}",
                    extra.join(", ")
                ),
            ));
        }
        // 8. The footprint, recomputed from source, within the incumbent's.
        let footprint = footprint_with(&record.source, &record.gene, &gm.module_names)
            .map_err(|e| refuse(SwapCheck::Footprint, e.to_string()))?;
        let wider: Vec<_> = footprint.difference(&gm.footprint).cloned().collect();
        if !wider.is_empty() {
            return Err(refuse(
                SwapCheck::Footprint,
                format!(
                    "the variant reaches module-level names the incumbent never touched: {}",
                    wider.join(", ")
                ),
            ));
        }
        if record.footprint != footprint {
            return Err(refuse(
                SwapCheck::Footprint,
                "the record's footprint does not match its source".into(),
            ));
        }
        // 9. Conserved hashes match the binary's.
        if record.conserved != manifest.conserved {
            return Err(refuse(
                SwapCheck::Conserved,
                "conserved hashes differ from this binary's".into(),
            ));
        }
        // 10. Same language major and minor version.
        let ours = major_minor(&manifest.language_version);
        if ours.is_none() || major_minor(&record.language_version) != ours {
            return Err(refuse(
                SwapCheck::LanguageVersion,
                format!(
                    "evaluated with language {}, this runtime is {}",
                    record.language_version, manifest.language_version
                ),
            ));
        }
        // 11. The variant compiles. Code already loaded for the same source (the live
        //     variant or a warm one) is reused: parametric swaps and warm reverts
        //     don't compile.
        let known = current
            .genes
            .get(&record.gene)
            .filter(|v| v.source_hash == record.source_hash)
            .map(|v| Arc::clone(&v.code))
            .or_else(|| {
                state.and_then(|s| {
                    s.warm
                        .iter()
                        .find(|w| w.source_hash == record.source_hash)
                        .map(|w| Arc::clone(&w.code))
                })
            });
        let code = match known {
            Some(code) => code,
            None => {
                self.inner.compiles.fetch_add(1, Ordering::SeqCst);
                let compiler = Arc::clone(&self.inner.compiler);
                match catch_unwind(AssertUnwindSafe(|| {
                    compiler.compile(&record.gene, &record.source)
                })) {
                    Ok(Ok(code)) => code,
                    Ok(Err(e)) => return Err(refuse(SwapCheck::Compiles, e)),
                    Err(_) => {
                        return Err(refuse(SwapCheck::Compiles, "the compiler panicked".into()));
                    }
                }
            }
        };
        Ok(WarmEntry {
            id: record.variant.clone(),
            source_hash: record.source_hash.clone(),
            params: record.params.clone(),
            code,
        })
    }

    /// Whether this call must check invariants, and whether it is under probation.
    fn check_mode(&self, gene: &str, variant: &str) -> Option<bool> {
        if !self.inner.invariants.contains_key(gene) {
            return None;
        }
        let now = self.inner.clock.now();
        let mut writer = self.writer();
        let state = writer.genes.get_mut(gene)?;
        if let Some(p) = &state.probation {
            if now >= p.until {
                state.probation = None;
            } else if p.variant == variant {
                return Some(true);
            }
        }
        let rate = self.inner.config.invariant_sampling;
        if rate <= 0.0 {
            return None;
        }
        let period = (1.0 / rate).round().max(1.0) as u64;
        state.sampled_calls += 1;
        (state.sampled_calls % period == 0).then_some(false)
    }

    /// An invariant failed on `variant`. During probation, revert to the previous
    /// incumbent and mark the variant extinct for this process.
    fn violation(&self, gene: &str, variant: &str, invariant: &str, probation: bool) {
        self.lesson(
            "live.invariant_violation",
            "error",
            format!("invariant `{invariant}` of `{gene}` failed on {variant}"),
            Some(gene),
            Some(variant),
        );
        if !probation || !self.inner.config.auto_revert {
            return;
        }
        let mut writer = self.writer();
        let Some(state) = writer.genes.get_mut(gene) else {
            return;
        };
        // Another call may have reverted already.
        let Some(p) = state.probation.take_if(|p| p.variant == variant) else {
            return;
        };
        state.extinct.insert(variant.to_string());
        let previous = p.previous;
        let current = self.inner.cell.load();
        self.publish(
            &mut writer,
            &current,
            vec![(gene.to_string(), previous.clone())],
        );
        // Reverting to an approved variant starts no new probation.
        if let Some(state) = writer.genes.get_mut(gene) {
            state.probation = None;
        }
        let actor = self.inner.shared.identity.runtime_actor();
        self.inner
            .shared
            .event(EventKind::Reverted, gene, &previous.id, actor.clone(), None);
        self.inner.shared.event(
            EventKind::Extinct,
            gene,
            variant,
            actor,
            Some(format!("invariant `{invariant}` failed during probation")),
        );
    }
}

fn list_batches(dir: &Path) -> Result<Vec<(String, String)>, String> {
    let mut files = Vec::new();
    for entry in std::fs::read_dir(dir).map_err(|e| e.to_string())? {
        let path = entry.map_err(|e| e.to_string())?.path();
        if path.extension().is_some_and(|x| x == "json") {
            let name = path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            let text = std::fs::read_to_string(&path).map_err(|e| e.to_string())?;
            files.push((name, text));
        }
    }
    files.sort();
    Ok(files)
}

// ------------------------------------------------------------------ call context

enum Dispatch<V> {
    Live {
        rt: Runtime<V>,
        snap: Arc<Snapshot<V>>,
        current: Option<Arc<LoadedVariant<V>>>,
    },
    Frozen {
        genome: FrozenGenome<V>,
        current: Option<String>,
    },
}

/// What gene code sees: the pin it runs under and the variant it belongs to.
pub struct Ctx<V> {
    dispatch: Dispatch<V>,
}

impl<V> Clone for Ctx<V> {
    fn clone(&self) -> Self {
        let dispatch = match &self.dispatch {
            Dispatch::Live { rt, snap, current } => Dispatch::Live {
                rt: rt.clone(),
                snap: Arc::clone(snap),
                current: current.clone(),
            },
            Dispatch::Frozen { genome, current } => Dispatch::Frozen {
                genome: genome.clone(),
                current: current.clone(),
            },
        };
        Ctx { dispatch }
    }
}

impl<V: Clone + Send + Sync + 'static> Ctx<V> {
    pub(crate) fn frozen(genome: FrozenGenome<V>, current: Option<String>) -> Self {
        Ctx {
            dispatch: Dispatch::Frozen { genome, current },
        }
    }

    /// A gene call inside this extent: resolves through the same pinned snapshot.
    pub fn call(&self, gene: &str, args: V) -> Result<V, CallError> {
        match &self.dispatch {
            Dispatch::Live { rt, snap, .. } => {
                let variant = snap
                    .genes
                    .get(gene)
                    .cloned()
                    .ok_or_else(|| CallError::UnknownGene(gene.to_string()))?;
                let ctx = Ctx {
                    dispatch: Dispatch::Live {
                        rt: rt.clone(),
                        snap: Arc::clone(snap),
                        current: Some(Arc::clone(&variant)),
                    },
                };
                let mode = rt.check_mode(gene, &variant.id);
                let saved = mode.map(|_| args.clone());
                let result = variant.code.call(&ctx, args).map_err(CallError::Failed)?;
                if let (Some(probation), Some(args)) = (mode, saved) {
                    for (name, holds) in rt.inner.invariants.get(gene).into_iter().flatten() {
                        if !holds(&args, &result) {
                            rt.violation(gene, &variant.id, name, probation);
                            return Err(CallError::InvariantViolated {
                                gene: gene.to_string(),
                                variant: variant.id.clone(),
                                invariant: name.clone(),
                            });
                        }
                    }
                }
                Ok(result)
            }
            Dispatch::Frozen { genome, .. } => genome.call(gene, args),
        }
    }

    /// The epoch of the pinned snapshot. `None` in a frozen build, which has none.
    pub fn epoch(&self) -> Option<u64> {
        match &self.dispatch {
            Dispatch::Live { snap, .. } => Some(snap.epoch),
            Dispatch::Frozen { .. } => None,
        }
    }

    /// The id of the variant this code belongs to (`site.variant` for its Lessons).
    pub fn variant(&self) -> Option<String> {
        match &self.dispatch {
            Dispatch::Live { current, .. } => current.as_ref().map(|v| v.id.clone()),
            Dispatch::Frozen { genome, current } => current
                .as_deref()
                .and_then(|gene| genome.manifest().genes.get(gene))
                .map(|g| g.incumbent.clone()),
        }
    }

    /// The value of a `~` constant of the current variant: loaded from the snapshot in
    /// a swappable build, folded from the manifest in a frozen one.
    pub fn param(&self, name: &str) -> Option<f64> {
        match &self.dispatch {
            Dispatch::Live { current, .. } => current.as_ref()?.params.get(name).copied(),
            Dispatch::Frozen { genome, current } => genome
                .manifest()
                .genes
                .get(current.as_deref()?)?
                .params
                .get(name)
                .copied(),
        }
    }

    /// A handle to the current variant, for a closure the variant creates: it keeps
    /// running this variant's code, under this pin, until it is dropped.
    pub fn retain(&self) -> Option<VariantHandle<V>> {
        match &self.dispatch {
            Dispatch::Live { current, .. } => current.as_ref().map(|variant| VariantHandle {
                variant: Arc::clone(variant),
                ctx: self.clone(),
            }),
            Dispatch::Frozen { .. } => None,
        }
    }
}

/// Keeps one variant loaded and callable (RFC 0006, "State created by the old variant").
pub struct VariantHandle<V> {
    variant: Arc<LoadedVariant<V>>,
    ctx: Ctx<V>,
}

impl<V: Clone + Send + Sync + 'static> VariantHandle<V> {
    pub fn id(&self) -> &str {
        &self.variant.id
    }

    pub fn call(&self, args: V) -> Result<V, CallError> {
        self.variant
            .code
            .call(&self.ctx, args)
            .map_err(CallError::Failed)
    }
}
