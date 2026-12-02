//! RFC 0006 test plan, for the runtime core in `evo_runtime::live`.
#![cfg(not(loom))]

use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    thread,
    time::Duration,
};

use ed25519_dalek::SigningKey;
use evo_runtime::live::{
    Action, Approval, Batch, CallError, Code, Compiler, EventKind, FrozenGenome, Gate,
    GeneManifest, Identity, LiveConfig, Manifest, ManualClock, MemoryLog, Origin, PollReport,
    PromotionRecord, Refusal, Runtime, StartError, SwapCheck,
    footprint::{contract_hash, footprint, footprint_with, module_names},
    record::{sha256_hex, to_hex},
};

const GENE: &str = "demo.score";
const MODULE: &str = "\
rates = 2
audit = []

gene def score(x: int) -> int:
    return x * rates
";
const V7: &str = "gene def score(x: int) -> int:\n    return x * rates\n";
const V8: &str = "gene def score(x: int) -> int:\n    return x * rates + 1\n";
const V9: &str = "gene def score(x: int) -> int:\n    return x * rates + 2\n";
const V10: &str = "gene def score(x: int) -> int:\n    return x * rates + 3\n";

// ------------------------------------------------------------------ fixture

#[derive(Default)]
struct TestCompiler {
    codes: Mutex<BTreeMap<String, Code<i64>>>,
}

impl TestCompiler {
    fn add(
        &self,
        source: &str,
        code: impl Fn(&evo_runtime::live::Ctx<i64>, i64) -> Result<i64, evo_runtime::live::Failure>
        + Send
        + Sync
        + 'static,
    ) {
        self.codes
            .lock()
            .unwrap()
            .insert(source.to_string(), Arc::new(code));
    }
}

impl Compiler<i64> for TestCompiler {
    fn compile(&self, _gene: &str, source: &str) -> Result<Code<i64>, String> {
        if source.contains("panic_please") {
            panic!("compiler bug");
        }
        self.codes
            .lock()
            .unwrap()
            .get(source)
            .cloned()
            .ok_or_else(|| "type error: unknown source".to_string())
    }
}

struct Setup {
    config: LiveConfig,
    identity: Identity,
    manifest: Manifest,
}

struct Fx {
    rt: Runtime<i64>,
    log: Arc<MemoryLog>,
    compiler: Arc<TestCompiler>,
    clock: Arc<ManualClock>,
    dir: PathBuf,
    next: AtomicUsize,
}

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir()
        .join("evo-runtime-tests")
        .join(format!("{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn gene_manifest(module: &str, gene: &str, incumbent_src: &str, id: &str) -> GeneManifest {
    GeneManifest {
        incumbent: id.to_string(),
        source_hash: sha256_hex(incumbent_src.as_bytes()),
        params: BTreeMap::new(),
        contract_hash: contract_hash(module, gene).unwrap(),
        capabilities: BTreeSet::from(["clock".to_string()]),
        footprint: footprint(module, gene).unwrap(),
        module_names: module_names(module).unwrap(),
        frozen: false,
    }
}

fn base_manifest() -> Manifest {
    Manifest {
        language_version: "0.6.2".to_string(),
        frozen_build: false,
        conserved: BTreeMap::from([("billing.charge".to_string(), "c0ffee".to_string())]),
        genes: BTreeMap::from([(
            GENE.to_string(),
            gene_manifest(MODULE, GENE, V7, &id(7, V7)),
        )]),
    }
}

fn id(generation: u32, source: &str) -> String {
    format!(
        "{GENE}@gen-{generation}#{}",
        &sha256_hex(source.as_bytes())[..6]
    )
}

fn fixture(name: &str, tweak: impl FnOnce(&mut Setup)) -> Fx {
    let dir = scratch(name);
    let mut setup = Setup {
        config: LiveConfig {
            source: Some(dir.clone()),
            ..LiveConfig::default()
        },
        identity: Identity::new("demo", "ingest-7f2c", Origin::Dev),
        manifest: base_manifest(),
    };
    tweak(&mut setup);
    let log = Arc::new(MemoryLog::new());
    let compiler = Arc::new(TestCompiler::default());
    let clock = Arc::new(ManualClock::default());
    let mut builder = Runtime::builder(
        setup.config,
        setup.identity,
        setup.manifest.clone(),
        compiler.clone(),
    )
    .events(log.clone())
    .lessons(log.clone())
    .clock(clock.clone());
    for gene in setup.manifest.genes.keys() {
        builder = builder.incumbent(gene, |_: &evo_runtime::live::Ctx<i64>, x: i64| Ok(x * 2));
    }
    builder = builder.invariant(GENE, "result >= 0", |x, r| *x < 0 || *r >= 0);
    let rt = builder.start().expect("runtime starts");
    Fx {
        rt,
        log,
        compiler,
        clock,
        dir,
        next: AtomicUsize::new(0),
    }
}

/// A valid promotion record for `demo.score`, approved by a human.
fn promote(generation: u32, source: &str) -> PromotionRecord {
    let manifest = base_manifest();
    let gm = &manifest.genes[GENE];
    let variant = id(generation, source);
    PromotionRecord {
        action: Action::Promote,
        gene: GENE.to_string(),
        variant: variant.clone(),
        source: source.to_string(),
        source_hash: sha256_hex(source.as_bytes()),
        params: BTreeMap::new(),
        approval: Some(Approval {
            variant,
            gate: Gate::Human,
            actor: "human:tristan".to_string(),
            time: "2026-12-02T09:00:00Z".to_string(),
        }),
        contract_hash: gm.contract_hash.clone(),
        capabilities: BTreeSet::new(),
        footprint: footprint_with(source, GENE, &gm.module_names).unwrap_or_default(),
        conserved: manifest.conserved.clone(),
        language_version: "0.6.0".to_string(),
        signature: None,
    }
}

impl Fx {
    fn publish(&self, records: Vec<PromotionRecord>) -> PollReport {
        let n = self.next.fetch_add(1, Ordering::SeqCst);
        write_batch(&self.dir, &format!("{n:04}.json"), records);
        self.rt.poll_source()
    }

    fn events(&self, kind: EventKind) -> Vec<evo_runtime::live::LineageEvent> {
        self.log
            .events()
            .into_iter()
            .filter(|e| e.kind == kind)
            .collect()
    }
}

fn write_batch(dir: &Path, name: &str, records: Vec<PromotionRecord>) {
    let text = serde_json::to_string_pretty(&Batch { records }).unwrap();
    std::fs::write(dir.join(name), text).unwrap();
}

fn refusal(report: &PollReport) -> &Refusal {
    assert!(report.applied.is_empty(), "{report:?}");
    &report.refused.first().expect("a refusal").1
}

// ------------------------------------------------------------------ swapping basics

#[test]
fn a_promotion_swaps_without_a_restart() {
    let fx = fixture("swap", |_| {});
    fx.compiler.add(V8, |_, x| Ok(x * 2 + 1));
    assert_eq!(fx.rt.call(GENE, 5), Ok(10));
    let report = fx.publish(vec![promote(8, V8)]);
    assert_eq!(report.applied.len(), 1, "{report:?}");
    assert_eq!(fx.rt.epoch(), 1);
    assert_eq!(fx.rt.call(GENE, 5), Ok(11));
    assert_eq!(fx.rt.incumbent(GENE), Some(id(8, V8)));
    let swapped = fx.events(EventKind::Swapped);
    assert_eq!(swapped.len(), 1);
    assert_eq!((swapped[0].epoch, swapped[0].origin), (1, Origin::Dev));
    assert_eq!(swapped[0].process, "ingest-7f2c");
    // A file already handled is not applied twice.
    assert!(fx.rt.poll_source().applied.is_empty());
}

#[test]
fn pinning_keeps_a_recursive_call_on_one_variant() {
    let fx = fixture("pinning", |_| {});
    let seen: Arc<Mutex<Vec<(i64, String)>>> = Arc::default();
    let rt_cell: Arc<OnceLock<Runtime<i64>>> = Arc::default();
    let swapped = Arc::new(AtomicBool::new(false));
    let dir = fx.dir.clone();
    let recursive = |seen: Arc<Mutex<Vec<(i64, String)>>>,
                     rt: Arc<OnceLock<Runtime<i64>>>,
                     swapped: Arc<AtomicBool>,
                     dir: PathBuf| {
        move |ctx: &evo_runtime::live::Ctx<i64>, n: i64| {
            seen.lock().unwrap().push((n, ctx.variant().unwrap()));
            if n == 2 && !swapped.swap(true, Ordering::SeqCst) {
                // Mid-recursion: a promotion arrives and the process applies it.
                write_batch(&dir, "mid.json", vec![promote(8, V8)]);
                let report = rt.get().unwrap().poll_source();
                assert_eq!(report.applied.len(), 1, "{report:?}");
            }
            if n == 0 {
                Ok(0)
            } else {
                ctx.call(GENE, n - 1)
                    .map_err(|e| evo_runtime::live::Failure::new("Nested", e.to_string()))
            }
        }
    };
    // Make gen-7 recursive by swapping it in first, then promote gen-8 mid-recursion.
    fx.compiler.add(
        V9,
        recursive(seen.clone(), rt_cell.clone(), swapped.clone(), dir.clone()),
    );
    fx.compiler.add(
        V8,
        recursive(
            seen.clone(),
            rt_cell.clone(),
            Arc::new(AtomicBool::new(true)),
            dir.clone(),
        ),
    );
    assert!(fx.publish(vec![promote(9, V9)]).refused.is_empty());
    let _ = rt_cell.set(fx.rt.clone());
    seen.lock().unwrap().clear();

    fx.rt.call(GENE, 4).unwrap();
    let first: Vec<_> = seen.lock().unwrap().drain(..).collect();
    assert_eq!(first.len(), 5);
    assert!(first.iter().all(|(_, v)| *v == id(9, V9)), "{first:?}");
    assert_eq!(fx.rt.incumbent(GENE), Some(id(8, V8)));

    fx.rt.call(GENE, 1).unwrap();
    let second: Vec<_> = seen.lock().unwrap().drain(..).collect();
    assert!(second.iter().all(|(_, v)| *v == id(8, V8)), "{second:?}");
}

#[test]
fn spawned_tasks_inherit_the_pin() {
    let fx = fixture("inherit", |_| {});
    fx.compiler.add(V8, |_, x| Ok(x * 2 + 1));
    let ctx = fx.rt.pin();
    fx.publish(vec![promote(8, V8)]);
    let handle = thread::spawn(move || ctx.call(GENE, 5));
    assert_eq!(
        handle.join().unwrap(),
        Ok(10),
        "the task runs on its parent's pin"
    );
    assert_eq!(fx.rt.call(GENE, 5), Ok(11));
}

#[test]
fn a_multi_gene_swap_is_atomic_under_load() {
    let module =
        "gene def a(x: int) -> int:\n    return x\n\ngene def b(x: int) -> int:\n    return x\n";
    let src =
        |gene: &str, k: i64| format!("gene def {gene}(x: int) -> int:\n    return x * 0 + {k}\n");
    let fx = fixture("atomic", |s| {
        s.manifest.genes = BTreeMap::from([
            (
                "demo.a".to_string(),
                gene_manifest(module, "demo.a", &src("a", 0), "demo.a@gen-0"),
            ),
            (
                "demo.b".to_string(),
                gene_manifest(module, "demo.b", &src("b", 0), "demo.b@gen-0"),
            ),
        ]);
        s.config.max_draining = 1_000;
    });
    let record = |gene: &str, k: i64| {
        let source = src(&gene[5..], k);
        let mut r = promote(1, &source);
        r.gene = gene.to_string();
        r.variant = format!("{gene}@gen-{k}");
        r.approval.as_mut().unwrap().variant = r.variant.clone();
        r.contract_hash = contract_hash(module, gene).unwrap();
        r.footprint = BTreeSet::new();
        r
    };
    const ROUNDS: i64 = 40;
    for k in 1..=ROUNDS {
        fx.compiler.add(&src("a", k), move |_, _| Ok(k));
        fx.compiler.add(&src("b", k), move |_, _| Ok(k));
    }
    let stop = Arc::new(AtomicBool::new(false));
    let readers: Vec<_> = (0..4)
        .map(|_| {
            let rt = fx.rt.clone();
            let stop = stop.clone();
            thread::spawn(move || {
                let mut checked = 0u64;
                while !stop.load(Ordering::SeqCst) {
                    let ctx = rt.pin();
                    let (a, b) = (
                        ctx.call("demo.a", 0).unwrap(),
                        ctx.call("demo.b", 0).unwrap(),
                    );
                    assert_eq!(a, b, "a call saw one new gene and one old");
                    checked += 1;
                }
                checked
            })
        })
        .collect();
    for k in 1..=ROUNDS {
        let report = fx.publish(vec![record("demo.a", k), record("demo.b", k)]);
        assert_eq!(report.applied.len(), 1, "{report:?}");
    }
    stop.store(true, Ordering::SeqCst);
    let checked: u64 = readers.into_iter().map(|r| r.join().unwrap()).sum();
    assert!(checked > 0);
    assert_eq!(fx.rt.epoch(), ROUNDS as u64);
}

#[test]
fn one_bad_record_refuses_the_whole_batch() {
    let fx = fixture("batch", |_| {});
    fx.compiler.add(V8, |_, x| Ok(x * 2 + 1));
    let mut bad = promote(9, V9);
    bad.source_hash = "0".repeat(64);
    let report = fx.publish(vec![promote(8, V8), bad]);
    assert_eq!(
        refusal(&report).check(),
        Some(SwapCheck::Swappable),
        "same gene twice"
    );
    let mut other = promote(8, V8);
    other.gene = "demo.missing".to_string();
    let report = fx.publish(vec![promote(8, V8), other]);
    assert_eq!(refusal(&report).check(), Some(SwapCheck::Swappable));
    assert_eq!(fx.rt.epoch(), 0);
    assert_eq!(fx.rt.incumbent(GENE), Some(id(7, V7)));
}

// ------------------------------------------------------------------ draining and retention

#[test]
fn a_retained_closure_keeps_old_behavior_until_dropped() {
    let fx = fixture("draining", |_| {});
    let holder: Arc<Mutex<Option<evo_runtime::live::VariantHandle<i64>>>> = Arc::default();
    let h = holder.clone();
    let once = Arc::new(AtomicBool::new(false));
    // gen-8 creates a closure (a retained handle) the first time it runs, and only then.
    fx.compiler.add(V8, move |ctx, x| {
        if !once.swap(true, Ordering::SeqCst) {
            *h.lock().unwrap() = ctx.retain();
        }
        Ok(x * 2 + 1)
    });
    fx.compiler.add(V9, |_, x| Ok(x * 2 + 2));
    fx.publish(vec![promote(8, V8)]);
    assert_eq!(fx.rt.call(GENE, 5), Ok(11));
    fx.publish(vec![promote(9, V9)]);
    assert_eq!(fx.rt.call(GENE, 5), Ok(12));
    let handle = holder.lock().unwrap().take().unwrap();
    assert_eq!(handle.id(), id(8, V8));
    assert_eq!(handle.call(5), Ok(11), "the closure still runs gen-8");
    assert_eq!(fx.rt.draining(GENE), 1);
    let drained_gen8 = |fx: &Fx| {
        fx.events(EventKind::Drained)
            .into_iter()
            .filter(|e| e.variant == id(8, V8))
            .count()
    };
    assert_eq!(drained_gen8(&fx), 0);
    drop(handle);
    assert_eq!(fx.rt.draining(GENE), 0);
    assert_eq!(
        drained_gen8(&fx),
        1,
        "unloaded once the last reference went away"
    );
}

#[test]
fn exceeding_max_draining_refuses_and_keeps_the_snapshot() {
    let fx = fixture("retention", |s| s.config.max_draining = 2);
    let holders: Arc<Mutex<Vec<evo_runtime::live::VariantHandle<i64>>>> = Arc::default();
    for (src, k) in [(V8, 1), (V9, 2), (V10, 3)] {
        let holders = holders.clone();
        fx.compiler.add(src, move |ctx, x| {
            holders.lock().unwrap().push(ctx.retain().unwrap());
            Ok(x * 2 + k)
        });
    }
    assert!(fx.publish(vec![promote(8, V8)]).refused.is_empty());
    fx.rt.call(GENE, 1).unwrap(); // gen-8 retains itself
    assert!(fx.publish(vec![promote(9, V9)]).refused.is_empty());
    fx.rt.call(GENE, 1).unwrap(); // gen-9 retains itself
    assert_eq!(fx.rt.draining(GENE), 1);
    // gen-10 would leave gen-8 and gen-9 draining: 1 + 1 = 2 is still allowed.
    assert!(fx.publish(vec![promote(10, V10)]).refused.is_empty());
    fx.rt.call(GENE, 1).unwrap();
    assert_eq!(fx.rt.draining(GENE), 2);
    let epoch = fx.rt.epoch();
    let report = fx.publish(vec![promote(8, V8)]);
    assert_eq!(
        refusal(&report),
        &Refusal::RetentionLimit {
            gene: GENE.into(),
            variant: id(8, V8)
        }
    );
    assert_eq!(fx.rt.epoch(), epoch);
    assert_eq!(fx.rt.incumbent(GENE), Some(id(10, V10)));
    let refused = fx.events(EventKind::SwapRefused);
    assert_eq!(
        refused.last().unwrap().reason.as_deref(),
        Some("retention_limit")
    );
    holders.lock().unwrap().clear();
    assert_eq!(fx.rt.draining(GENE), 0);
}

// ------------------------------------------------------------------ the eleven checks

type Case = Box<dyn Fn(&mut Setup, &mut PromotionRecord, &TestCompiler)>;

fn check_cases() -> BTreeMap<SwapCheck, Case> {
    let mut cases: BTreeMap<SwapCheck, Case> = BTreeMap::new();
    cases.insert(
        SwapCheck::Origin,
        Box::new(|s, _, _| s.identity.origin = Origin::Staging),
    );
    cases.insert(
        SwapCheck::Swappable,
        Box::new(|s, _, _| {
            s.manifest.genes.get_mut(GENE).unwrap().frozen = true;
        }),
    );
    cases.insert(
        SwapCheck::SourceHash,
        Box::new(|_, r, _| r.source_hash = sha256_hex(b"something else")),
    );
    cases.insert(
        SwapCheck::Approval,
        Box::new(|_, r, _| r.approval.as_mut().unwrap().gate = Gate::Auto),
    );
    cases.insert(
        SwapCheck::Signature,
        Box::new(|s, _, _| {
            s.identity.origin = Origin::Staging;
            s.config.origins.insert(Origin::Staging);
        }),
    );
    cases.insert(
        SwapCheck::Contract,
        Box::new(|_, r, c| {
            // The record repeats the binary's contract hash, but the source changes the type.
            let source = "gene def score(x: float) -> int:\n    return 1\n";
            c.add(source, |_, _| Ok(1));
            r.source = source.into();
            r.source_hash = sha256_hex(source.as_bytes());
        }),
    );
    cases.insert(
        SwapCheck::Capabilities,
        Box::new(|_, r, _| {
            r.capabilities.insert("net(evil.example)".into());
        }),
    );
    cases.insert(
        SwapCheck::Footprint,
        Box::new(|_, r, c| {
            let source =
                "gene def score(x: int) -> int:\n    audit.append(x)\n    return x * rates\n";
            c.add(source, |_, x| Ok(x));
            r.source = source.into();
            r.source_hash = sha256_hex(source.as_bytes());
            r.footprint = BTreeSet::from(["audit".into(), "rates".into()]);
        }),
    );
    cases.insert(
        SwapCheck::Conserved,
        Box::new(|_, r, _| {
            r.conserved
                .insert("billing.charge".into(), "tampered".into());
        }),
    );
    cases.insert(
        SwapCheck::LanguageVersion,
        Box::new(|_, r, _| r.language_version = "0.7.0".into()),
    );
    cases.insert(
        SwapCheck::Compiles,
        Box::new(|_, r, c| {
            c.codes.lock().unwrap().remove(&r.source);
        }),
    );
    cases
}

/// The numbered checks in RFC 0006, "How a swap reaches a process".
fn rfc_checks() -> Vec<String> {
    let rfc = std::fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../rfcs/0006-live-swapping.md"),
    )
    .unwrap();
    let start = rfc
        .find("the runtime checks, and refuses on any failure:")
        .expect("the check list");
    rfc[start..]
        .lines()
        .skip(1)
        .take_while(|l| {
            l.trim_start()
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_digit())
        })
        .map(str::to_string)
        .collect()
}

#[test]
fn every_rfc_check_has_a_variant_and_a_test() {
    let listed = rfc_checks();
    assert_eq!(
        listed.len(),
        SwapCheck::ALL.len(),
        "RFC 0006 lists {listed:#?}"
    );
    let tested: BTreeSet<_> = check_cases().into_keys().collect();
    assert_eq!(tested, SwapCheck::ALL.into_iter().collect::<BTreeSet<_>>());
    for (n, check) in SwapCheck::ALL.iter().enumerate() {
        assert_eq!(check.number(), n + 1);
    }
}

#[test]
fn each_failed_check_refuses_records_and_keeps_the_incumbent() {
    for (check, case) in check_cases() {
        let mut record = promote(8, V8);
        let scratch_compiler = TestCompiler::default();
        let fx = fixture(&format!("check-{}", check.reason()), |s| {
            case(s, &mut record, &scratch_compiler);
        });
        // Move the codes the case registered into the runtime's compiler.
        fx.compiler.add(V8, |_, x| Ok(x * 2 + 1));
        for (src, code) in scratch_compiler.codes.lock().unwrap().iter() {
            fx.compiler
                .codes
                .lock()
                .unwrap()
                .insert(src.clone(), code.clone());
        }
        if check == SwapCheck::Compiles {
            fx.compiler.codes.lock().unwrap().remove(V8);
        }
        let report = fx.publish(vec![record]);
        let refused = refusal(&report);
        assert_eq!(refused.check(), Some(check), "{check:?}: {refused}");
        assert_eq!(fx.rt.epoch(), 0, "{check:?}");
        assert_eq!(fx.rt.incumbent(GENE), Some(id(7, V7)), "{check:?}");
        assert_eq!(
            fx.rt.call(GENE, 5),
            Ok(10),
            "{check:?}: the incumbent keeps running"
        );
        let events = fx.events(EventKind::SwapRefused);
        assert_eq!(events.len(), 1, "{check:?}");
        assert_eq!(events[0].reason.as_deref(), Some(check.reason()));
        let lessons = fx.log.lessons();
        assert_eq!(lessons.len(), 1, "{check:?}");
        assert_eq!(lessons[0].kind, "live.swap_refused");
        assert_eq!(lessons[0].origin, fx_origin(check));
    }
}

fn fx_origin(check: SwapCheck) -> Origin {
    match check {
        SwapCheck::Origin | SwapCheck::Signature => Origin::Staging,
        _ => Origin::Dev,
    }
}

#[test]
fn a_compiler_panic_refuses_the_swap() {
    let fx = fixture("panic", |_| {});
    let source = "gene def score(x: int) -> int:\n    return panic_please(x)\n";
    let report = fx.publish(vec![promote(8, source)]);
    let refused = refusal(&report);
    assert_eq!(refused.check(), Some(SwapCheck::Compiles));
    assert!(refused.to_string().contains("panicked"));
    assert_eq!(fx.rt.call(GENE, 5), Ok(10));
}

#[test]
fn auto_approval_is_never_valid_in_prod() {
    let fx = fixture("auto-prod", |s| {
        s.identity.origin = Origin::Prod;
        s.config.origins.insert(Origin::Prod);
        s.config.gates.insert(GENE.into(), Gate::Auto);
    });
    fx.compiler.add(V8, |_, x| Ok(x));
    let mut record = promote(8, V8);
    record.approval.as_mut().unwrap().gate = Gate::Auto;
    // Signature first would also fail; approval is check 4, before it.
    let report = fx.publish(vec![record]);
    assert_eq!(refusal(&report).check(), Some(SwapCheck::Approval));
}

#[test]
fn signed_records_go_live_in_staging_and_tampering_is_caught() {
    let key = SigningKey::from_bytes(&[7; 32]);
    let fx = fixture("signed", |s| {
        s.identity.origin = Origin::Staging;
        s.config.origins.insert(Origin::Staging);
        s.config.trust.push(key.verifying_key());
    });
    fx.compiler.add(V8, |_, x| Ok(x * 2 + 1));
    fx.compiler.add(V9, |_, x| Ok(x * 2 + 2));
    let mut tampered = promote(9, V9);
    tampered.sign(&key);
    tampered.params.insert("tolerance".into(), 0.5);
    let report = fx.publish(vec![tampered]);
    assert_eq!(refusal(&report).check(), Some(SwapCheck::Signature));
    let mut good = promote(8, V8);
    good.sign(&key);
    assert_eq!(fx.publish(vec![good]).applied.len(), 1);
    assert_eq!(fx.rt.call(GENE, 5), Ok(11));
}

// ------------------------------------------------------------------ probation

#[test]
fn an_invariant_violation_during_probation_reverts_within_one_call() {
    let fx = fixture("probation", |_| {});
    fx.compiler
        .add(V8, |_, x| Ok(if x == 13 { -1 } else { x * 2 + 1 }));
    fx.publish(vec![promote(8, V8)]);
    assert_eq!(fx.rt.call(GENE, 5), Ok(11));
    let err = fx.rt.call(GENE, 13).unwrap_err();
    assert!(
        matches!(err, CallError::InvariantViolated { ref invariant, .. } if invariant == "result >= 0")
    );
    assert_eq!(fx.rt.incumbent(GENE), Some(id(7, V7)));
    assert_eq!(fx.rt.call(GENE, 13), Ok(26), "the next call runs gen-7");
    assert!(fx.rt.extinct(GENE).contains(&id(8, V8)));
    let reverted = fx.events(EventKind::Reverted);
    assert_eq!(reverted.len(), 1);
    assert_eq!(reverted[0].actor, "runtime:ingest-7f2c");
    assert_eq!(reverted[0].variant, id(7, V7));
    let extinct = fx.events(EventKind::Extinct);
    assert_eq!(extinct[0].variant, id(8, V8));
    assert_eq!(fx.rt.compile_count(), 1, "the revert used warm code");
    assert!(
        fx.log
            .lessons()
            .iter()
            .any(|l| l.kind == "live.invariant_violation")
    );
}

#[test]
fn after_probation_invariants_are_sampled_and_do_not_revert() {
    let fx = fixture("sampling", |s| s.config.invariant_sampling = 1.0);
    fx.compiler.add(V8, |_, x| Ok(if x == 13 { -1 } else { x }));
    fx.publish(vec![promote(8, V8)]);
    fx.clock.advance(Duration::from_secs(31 * 60));
    assert!(matches!(
        fx.rt.call(GENE, 13),
        Err(CallError::InvariantViolated { .. })
    ));
    assert_eq!(
        fx.rt.incumbent(GENE),
        Some(id(8, V8)),
        "no automatic revert after probation"
    );
    assert!(fx.events(EventKind::Reverted).is_empty());
}

#[test]
fn auto_revert_can_be_turned_off() {
    let fx = fixture("no-auto-revert", |s| s.config.auto_revert = false);
    fx.compiler.add(V8, |_, _| Ok(-1));
    fx.publish(vec![promote(8, V8)]);
    assert!(fx.rt.call(GENE, 1).is_err());
    assert_eq!(fx.rt.incumbent(GENE), Some(id(8, V8)));
}

// ------------------------------------------------------------------ reverts and parametric swaps

#[test]
fn a_revert_to_a_warm_variant_needs_no_compile_and_no_gate() {
    let fx = fixture("revert", |_| {});
    fx.compiler.add(V8, |_, x| Ok(x * 2 + 1));
    fx.publish(vec![promote(8, V8)]);
    assert_eq!(fx.rt.compile_count(), 1);
    let mut revert = promote(7, V7);
    revert.action = Action::Revert;
    revert.approval = None;
    let report = fx.publish(vec![revert]);
    assert_eq!(report.applied.len(), 1, "{report:?}");
    assert_eq!(fx.rt.compile_count(), 1, "warm: no compile");
    assert_eq!(fx.rt.call(GENE, 5), Ok(10));
    // A revert to something this process never ran still needs an approval.
    let mut unknown = promote(9, V9);
    unknown.action = Action::Revert;
    unknown.approval = None;
    assert_eq!(
        refusal(&fx.publish(vec![unknown])).check(),
        Some(SwapCheck::Approval)
    );
}

#[test]
fn a_parametric_swap_reuses_compiled_code() {
    let fx = fixture("parametric", |_| {});
    fx.compiler.add(
        V8,
        |ctx, x| Ok(x + ctx.param("bonus").unwrap_or(0.0) as i64),
    );
    let mut first = promote(8, V8);
    first.params.insert("bonus".into(), 1.0);
    fx.publish(vec![first]);
    assert_eq!(fx.rt.call(GENE, 5), Ok(6));
    let mut second = promote(9, V8);
    second.params.insert("bonus".into(), 3.0);
    assert_eq!(fx.publish(vec![second]).applied.len(), 1);
    assert_eq!(fx.rt.call(GENE, 5), Ok(8));
    assert_eq!(fx.rt.compile_count(), 1, "parameters only: no compile");
}

// ------------------------------------------------------------------ the promotion source

#[test]
fn an_unreachable_source_keeps_the_program_running_and_warns_once() {
    let fx = fixture("unreachable", |s| {
        s.config.source = Some(std::env::temp_dir().join("evo-runtime-tests/does-not-exist"));
    });
    assert!(fx.rt.poll_source().unreachable);
    assert!(fx.rt.poll_source().unreachable);
    assert_eq!(fx.rt.call(GENE, 5), Ok(10));
    let warnings: Vec<_> = fx
        .log
        .lessons()
        .into_iter()
        .filter(|l| l.kind == "live.source_unreachable")
        .collect();
    assert_eq!(warnings.len(), 1);
    assert_eq!(warnings[0].severity, "warn");
}

#[test]
fn records_outside_the_source_are_never_applied() {
    let fx = fixture("outside", |_| {});
    fx.compiler.add(V8, |_, x| Ok(x * 2 + 1));
    let elsewhere = scratch("outside-fossils");
    write_batch(&elsewhere, "0000.json", vec![promote(8, V8)]);
    let report = fx.rt.poll_source();
    assert!(report.applied.is_empty() && report.refused.is_empty());
    assert_eq!(fx.rt.call(GENE, 5), Ok(10));
}

#[test]
fn a_malformed_batch_is_refused_with_a_lesson() {
    let fx = fixture("malformed", |_| {});
    std::fs::write(fx.dir.join("0000.json"), "{ not json").unwrap();
    let report = fx.rt.poll_source();
    assert!(matches!(refusal(&report), Refusal::Malformed { .. }));
    assert_eq!(fx.log.lessons()[0].kind, "live.swap_refused");
}

// ------------------------------------------------------------------ frozen builds

fn frozen_manifest() -> Manifest {
    let mut manifest = base_manifest();
    manifest.frozen_build = true;
    manifest
        .genes
        .get_mut(GENE)
        .unwrap()
        .params
        .insert("bonus".into(), 2.0);
    manifest
}

#[test]
fn a_frozen_build_has_no_live_runtime() {
    let compiler = Arc::new(TestCompiler::default());
    let result = Runtime::<i64>::builder(
        LiveConfig::default(),
        Identity::new("demo", "p", Origin::Prod),
        frozen_manifest(),
        compiler.clone(),
    )
    .incumbent(GENE, |_: &evo_runtime::live::Ctx<i64>, x: i64| Ok(x))
    .start();
    assert!(matches!(result, Err(StartError::Frozen)));
    let config = LiveConfig {
        frozen: true,
        ..LiveConfig::default()
    };
    let result = Runtime::<i64>::builder(
        config,
        Identity::new("demo", "p", Origin::Prod),
        base_manifest(),
        compiler,
    )
    .incumbent(GENE, |_: &evo_runtime::live::Ctx<i64>, x: i64| Ok(x))
    .start();
    assert!(matches!(result, Err(StartError::Frozen)));
}

#[test]
fn a_frozen_genome_calls_incumbents_directly_with_folded_params() {
    let genome = FrozenGenome::builder(frozen_manifest())
        .incumbent(GENE, |ctx: &evo_runtime::live::Ctx<i64>, x: i64| {
            assert_eq!(ctx.epoch(), None, "no snapshot in a frozen build");
            assert_eq!(ctx.variant(), Some(id(7, V7)));
            assert!(ctx.retain().is_none());
            Ok(x + ctx.param("bonus").unwrap() as i64)
        })
        .build()
        .unwrap();
    assert_eq!(genome.call(GENE, 5), Ok(7));
    assert!(matches!(
        genome.call("demo.nope", 1),
        Err(CallError::UnknownGene(_))
    ));
    assert!(
        genome
            .manifest()
            .to_json()
            .contains("\"frozen_build\": true")
    );
    assert!(matches!(
        FrozenGenome::<i64>::builder(base_manifest()).build(),
        Err(StartError::Frozen)
    ));
    assert!(matches!(
        FrozenGenome::<i64>::builder(frozen_manifest()).build(),
        Err(StartError::MissingCode(_))
    ));
}

// ------------------------------------------------------------------ Lessons and config

#[test]
fn lessons_conform_to_the_lesson_schema() {
    let schema: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../spec/lesson.schema.json"),
        )
        .unwrap(),
    )
    .unwrap();
    let validator = jsonschema::validator_for(&schema).unwrap();
    let fx = fixture("schema", |s| {
        s.config.source = Some(PathBuf::from("/nonexistent/evo"))
    });
    fx.rt.poll_source();
    let fx2 = fixture("schema2", |_| {});
    let mut bad = promote(8, V8);
    bad.language_version = "9.9.9".into();
    fx2.publish(vec![bad]);
    let lessons: Vec<_> = fx
        .log
        .lessons()
        .into_iter()
        .chain(fx2.log.lessons())
        .collect();
    assert_eq!(lessons.len(), 2);
    for lesson in lessons {
        let value = serde_json::to_value(&lesson).unwrap();
        let errors: Vec<String> = validator
            .iter_errors(&value)
            .map(|e| e.to_string())
            .collect();
        assert!(errors.is_empty(), "{value:#}\n{errors:#?}");
    }
}

#[test]
fn live_config_reads_evo_toml() {
    let dir = scratch("config");
    let key = SigningKey::from_bytes(&[9; 32]);
    std::fs::create_dir_all(dir.join("keys")).unwrap();
    std::fs::write(
        dir.join("keys/promoters.pub"),
        to_hex(key.verifying_key().as_bytes()),
    )
    .unwrap();
    let text = r#"
[project]
name = "demo"

[live]
origins = ["dev", "staging", "prod"]
source = "promotions"
trust = ["keys/promoters.pub"]
probation = "10 min"
max_draining = 2

[gates]
"demo.score" = "tests"

[build]
frozen = false
"#;
    let config = LiveConfig::from_toml(text, &dir).unwrap();
    assert_eq!(config.origins.len(), 3);
    assert_eq!(config.source, Some(dir.join("promotions")));
    assert_eq!(config.trust, vec![key.verifying_key()]);
    assert_eq!(config.probation, Duration::from_secs(600));
    assert_eq!((config.max_draining, config.retain_warm), (2, 1));
    assert_eq!(
        config.allowed_gates(GENE, Origin::Prod),
        BTreeSet::from([Gate::Human, Gate::Tests])
    );
    assert!(
        LiveConfig::from_toml("[live]\nprobaton = \"1 min\"\n", &dir).is_err(),
        "typos fail closed"
    );
    assert!(LiveConfig::from_toml("[live]\nprobation = \"soon\"\n", &dir).is_err());
    assert!(LiveConfig::from_toml("[live]\ninvariant_sampling = 2.0\n", &dir).is_err());
    let defaults = LiveConfig::from_toml("", &dir).unwrap();
    assert_eq!(defaults.origins, BTreeSet::from([Origin::Dev]));
    assert!(defaults.auto_revert);
}

#[test]
fn jsonl_log_appends_and_never_fails_the_program() {
    use evo_runtime::live::{EventSink, JsonlLog};
    let dir = scratch("jsonl");
    let log = Arc::new(JsonlLog::new(
        dir.join("events.jsonl"),
        dir.join("lessons.jsonl"),
    ));
    let fx = {
        let mut builder = Runtime::builder(
            LiveConfig {
                source: Some(dir.join("src")),
                ..LiveConfig::default()
            },
            Identity::new("demo", "p", Origin::Dev),
            base_manifest(),
            Arc::new(TestCompiler::default()) as Arc<dyn Compiler<i64>>,
        )
        .incumbent(GENE, |_: &evo_runtime::live::Ctx<i64>, x: i64| Ok(x));
        builder = builder.events(log.clone()).lessons(log.clone());
        builder.start().unwrap()
    };
    fx.poll_source();
    assert_eq!(
        std::fs::read_to_string(dir.join("lessons.jsonl"))
            .unwrap()
            .lines()
            .count(),
        1
    );
    let broken = JsonlLog::new(
        "/nonexistent/dir/events.jsonl",
        "/nonexistent/dir/lessons.jsonl",
    );
    broken.event(evo_runtime::live::LineageEvent {
        kind: EventKind::Swapped,
        gene: GENE.into(),
        variant: "v".into(),
        process: "p".into(),
        origin: Origin::Dev,
        epoch: 1,
        actor: "a".into(),
        reason: None,
        time: "t".into(),
    });
}
