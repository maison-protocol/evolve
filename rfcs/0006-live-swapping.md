---
rfc: 0006
title: Live swapping and frozen builds
status: draft
authors: [maison-protocol]
created: 2026-11-21
phase: Branch → Bloom
requires: [0001, 0002, 0003, 0004]
spec: []
---

# RFC 0006: Live swapping and frozen builds

## Summary

Defines how a **promoted** gene variant (RFC 0003, RFC 0004) replaces the incumbent inside a **running, compiled** Evolve program without a restart, and how a program opts out of that with a **frozen build**. It specifies swap points, the genome snapshot that calls are pinned to, what happens to in-flight calls and to state the old variant created, JIT caching rules, the probation period with automatic revert, the checks a runtime performs before it accepts a swap, and the `--frozen` build mode with its `@frozen` per-gene form.

## Motivation

The README describes an Evolve program as [a compiled body that keeps growing](../README.md#-a-compiled-body-that-keeps-growing): most of the program is compiled ahead of time and never changes at runtime, while its genes can take on a new, approved variant while it runs. RFC 0003 defines what an incumbent is and RFC 0004 defines how a variant earns promotion, but neither says how a promotion reaches a process that is already running. Today the only path would be a rebuild and a restart.

That path is too slow for the cases Evolve exists for:

- 🛠️ **Self-healing data pipelines** ([use case 1](../docs/use-cases.md)): a long-running ingestion process hits schema drift at 3 a.m. The healed parser is approved in minutes, but a restart drops in-memory windows and reprocesses hours of input.
- 🔗 **Resilient API integrations** (use case 3): an adapter for a third-party API should change when the API changes, not at the next deploy train.
- 🕸️ **Agent-to-agent systems** ([mission](../docs/vision.md)): a society of agents holds long-lived conversations and protocol sessions. Restarting every agent to change one gene breaks sessions that a conserved protocol promised would stay up.

The opposite need is just as real. Hard real-time loops, certified devices, and builds that must be reproducible bit for bit must **not** change at runtime ([use cases, "not a fit"](../docs/use-cases.md)). They still benefit from evolution offline, but they need a build mode with no swap machinery at all.

Open question 4 in the README asks where evolution happens and what a live swap does to in-flight calls, JIT caches, and state. This RFC answers it.

## Guide-level explanation

### Growth points and the body

In a normal release build, every `gene def` is a **growth point**: calls to it go through a swap point, so a newly promoted variant can take over without a restart. Everything else (plain `def`s, `@conserved` code, modules) is the **body**, compiled ahead of time and unchanged until the next build.

```evo
@heal(strategies=[retry, mutate, ask_agent], approve="human")
gene def parse_price(raw: str) -> Money:         # growth point: swappable while the program runs
    tolerance = ~0.01 in 0.0..=0.05
    return Money.parse(raw.strip(), currency="USD", tolerance=tolerance)

@frozen                                          # evolves offline; changes only in a release build
gene def tick_score(t: Tick) -> float:
    weight = ~0.5 in 0.0..=1.0
    return t.volume * weight
```

`@frozen` keeps a gene evolvable but takes it off the live clock: its variants are evaluated and promoted as usual, and the promotion takes effect at the next build.

### What a swap looks like

A pipeline process is running `parse_price@gen-7`. A heal cycle produces `gen-8`, and a person approves it:

```bash
evo promote billing.parse_price@gen-8
# diff, fitness report, Lessons fixed …  approve? [y/N] y
# promoted   billing.parse_price@gen-8#3f9a1c
# swapped    ingest-7f2c (prod)   epoch 41 → 42   compiled in 38 ms
# probation  30 min: invariants checked on every call, auto-revert on
```

Nothing restarts. Calls that were already inside `parse_price` finish on gen-7. The next call uses gen-8. For the next 30 minutes every call to gen-8 also checks the gene's invariants, and a violation reverts the process to gen-7 on its own.

Live swapping is off in production until the deployment opts in:

```toml
# evo.toml
[live]
origins = ["dev", "staging", "prod"]   # where processes accept swaps; default ["dev"]
source  = "/srv/evo/promotions"       # read-only: a directory or an HTTPS URL
trust   = ["keys/promoters.pub"]       # required for staging and prod
probation = "30 min"
```

### Frozen builds

```bash
evo build --release --frozen
# frozen 12 genes at their incumbents; genome manifest embedded
```

A frozen binary compiles every gene at its current incumbent, lets the compiler inline across genes, and contains no code that can load a variant. Lessons still flow to the fossil record, so the program still teaches; it just doesn't change until the next release.

## Reference-level explanation

### Swap points

- In a swappable build, every method declared with `gene def` is reached through a **swap point**: one indirect call through the current **genome snapshot**.
- Multiple dispatch (RFC 0001) is unchanged. A gene's contract (parameter names, types, return type) is fixed for all its variants (RFC 0003), so method selection never depends on which variant is live, and dispatch caches never need invalidation on a swap. The swap point sits *after* method selection.
- The compiler never inlines a gene body into a caller across a swap point. Calls *inside* a gene body may be inlined as usual.
- Plain `def`s, `@conserved` items, and `@frozen` genes have no swap point.

### Genome snapshot and epochs

- A **genome snapshot** is an immutable map from every swappable gene in the process to one loaded variant, plus that variant's `~` parameter values. Each snapshot has an **epoch**, a per-process counter that increases by one with each published snapshot.
- A swap publishes a new snapshot atomically (read-copy-update). Several genes promoted together (`evo promote a@gen-4 b@gen-9`, which extends RFC 0004's single-variant form) are published in **one** snapshot, so no call can observe one new and one old.
- A snapshot is only published after every variant in it has compiled and passed the swap checks below. A compile or check failure publishes nothing.

### Call pinning

- When a task enters its **outermost** gene call (no gene call active on that task), it pins the current snapshot. Every gene call nested in that call's dynamic extent, on the same task, resolves through the pinned snapshot. The pin is released when the outermost gene call returns or raises.
- Consequences:
  - A call already in flight when a swap is published finishes entirely on the variants it started with, including its recursive calls.
  - A long-running loop in plain code (an event loop, a pipeline driver) picks up the new epoch at its next gene call. Unlike Julia's world age, no return to top level is required.
  - A Lesson raised in a pinned extent records the variant that actually ran in `site.variant` (RFC 0002).
- Tasks spawned inside a pinned extent inherit the pin. This is a requirement on the future concurrency RFC, which must preserve it.

```evo
gene def size(node: Node) -> int:
    return 1 + sum(size(c) for c in node.children)

def total(forest: list[Node]) -> int:
    return sum(size(t) for t in forest)            # each tree is one pinned extent
```

If `size` is swapped while `total` runs, the tree being measured finishes on the old variant, and the next tree uses the new one.

### State created by the old variant

| State | Rule |
|---|---|
| Values returned by the old variant | Remain valid. They have contract types, which no variant can change. |
| Closures, and later generators and coroutines, created by the old variant | Keep running the old variant's code until they are dropped. The old variant stays loaded while anything references its code. |
| Module-level objects the gene reads or mutates | Allowed only through the gene's **state footprint** (below). |
| Rebinding module-level names | Not possible today: `global` and `nonlocal` are deferred (RFC 0001). The scoping RFC must either forbid them in gene bodies or mark such genes `@frozen` automatically. |

**State footprint.** The footprint of a variant is the set of module-level names its body references, computed statically from the CST. A variant's footprint must be a **subset** of the incumbent's. A variant that reaches for a module-level object the incumbent never touched is rejected at proposal time, like a contract change (RFC 0003). Widening a footprint is a human source change, like widening capabilities (RFC 0004).

```evo
rates = {"EUR": 1.08}

gene def to_usd(m: Money) -> Money:
    return m * rates[m.currency]                   # footprint: {rates}
```

The footprint stops a variant from quietly sharing new state with the rest of the program. It does not prove that old and new variants agree on the *format* of state they both touch; invariants and probation are the guard there (see unresolved question 2).

### Draining and retention

- A variant that is no longer in the newest snapshot is **draining** while any pinned extent, snapshot, closure, or other code reference still points at it. When the last reference is dropped, the runtime unloads its code and records a `drained` lineage event.
- At most `max_draining` variants (default 4) of one gene may be draining at once. A swap that would exceed it is refused (fail closed) and recorded as `swap_refused` with reason `retention_limit`.
- The runtime keeps the `retain_warm` most recent previous incumbents (default 1) compiled and loaded, even after they drain, so that a revert to them needs no compile.

### JIT caches and parametric swaps

- JIT specializations of a gene body are keyed by `(variant id, argument types)`. A swap never invalidates another variant's specializations, and draining variants keep theirs until unloaded.
- In a swappable build, `~` constants compile to loads from the snapshot, not to immediates. A **parametric** variant (same source, new parameter values) therefore reuses the incumbent's compiled code and swaps without compiling.
- In a frozen build, `~` constants are folded to the incumbent's values.

### How a swap reaches a process

- A process never accepts code pushed to it. It **pulls promotion records** from one read-only location named by `[live] source`: a directory or an HTTPS URL. The fossil record stays local to each machine (RFC 0002), so it is not the delivery path.
- `evo promote` and `evo revert` write a **promotion record** for each change: gene, variant id, variant source text, `source_hash`, the approval event, contract hash, capabilities, footprint, conserved hashes, and the language version that evaluated it. In `staging` and `prod` the record is signed (check 5). How records are published to the source (a shared directory, an object store behind HTTPS) is a deployment choice.
- The runtime reads records for the genes it contains, compiles the variant source with its own compiler, and writes its own `swapped`, `swap_refused`, and `drained` events to its **local** fossil store, where existing export (RFC 0002) can collect them.
- If the source is unreachable, the process keeps its current snapshot, records a warning once, and retries. An unreachable source never stops the program.
- Before it publishes a snapshot, the runtime checks, and refuses on any failure:
  1. The process's `origin` (RFC 0002) is listed in `[live] origins`.
  2. The gene is swappable in this binary: present, not `@frozen`, and the build is not frozen.
  3. The variant source in the record hashes to `source_hash`.
  4. The record holds an `approved` event for this variant from a gate allowed by `evo.toml` **for this process's origin** (RFC 0004: an `auto` approval is never valid in `prod`).
  5. In `staging` and `prod`, the promotion record is signed by a key listed in `[live] trust`.
  6. The contract hash equals the one compiled into the binary.
  7. Capabilities are a subset of the gene's grant **in this binary's manifest**, not in the promotion record.
  8. The state footprint is a subset of the binary's incumbent footprint.
  9. Conserved hashes in the promotion record match the binary's manifest.
  10. The language version that evaluated the variant matches the runtime's major and minor version.
  11. The variant compiles.
- Each refusal records a `swap_refused` lineage event with the failed check, records a Lesson with `origin` set to the process's origin, and leaves the current snapshot in place.
- `[live]` settings come only from `evo.toml` and deployment config, never from source a mutation can touch (the same rule RFC 0004 sets for gates).

### Probation and automatic revert

- For `probation` (default 30 min) after a swap, the runtime checks the gene's `invariant` clauses (RFC 0003) on **every** call to the new variant. After probation it checks a sample of calls (`invariant_sampling`, default 0.01).
- During probation the runtime reverts on its own when an invariant is violated. A trigger based on the gene's Lesson rate is left open (unresolved question 4).
- An automatic revert publishes a snapshot with the previous incumbent, marks the variant `extinct` for this process, and records `reverted` with actor `runtime:<process>`. Reverting to a variant that was already approved needs no gate. `auto_revert` defaults to `true`.
- `evo revert <gene>@gen-<n>` by a person uses the same path. A revert to a warm variant needs no compile. A revert to an older ancestor compiles it first, without a restart.

### Lineage events

This RFC adds three event kinds to the RFC 0002 lineage store, each with `{gene, variant, process, origin, epoch, actor}`. A process writes them to its own local store:

| Event | Meaning |
|---|---|
| `swapped` | A process published a snapshot with this variant live |
| `swap_refused` | A process refused a swap; adds `reason` (the failed check) |
| `drained` | A process unloaded a variant's code |

`promoted` stays a project-level event: the incumbent changed. `swapped` is per process: a running program took it on.

### Frozen builds

- Declared by `evo build --release --frozen`, or by `[build] frozen = true` in `evo.toml`.
- Every gene compiles at the incumbent recorded in the lineage at build time. `~` constants are folded. Gene calls are direct calls and may be inlined.
- The binary contains no swap points, no snapshot, no promotion reader, and no code that loads a variant.
- The binary embeds a read-only **genome manifest**: for each gene, its variant id, source hash, parameter values, contract hash, capabilities, and footprint. The build prints it. Lessons from a frozen binary carry `site.variant` from the manifest.
- `attempt / learn` and Lessons work unchanged. `@heal(strategies=[retry, …])` keeps `retry` in-process; strategies that produce variants run off-process (for example `evo heal --watch` reading the fossil record), and their results reach the program only through a later build.
- A `population` that routes live traffic (shadow or canary) is a build error in a frozen build, because routing needs swap points.
- `@frozen` on a single `gene def` applies the frozen rules to that gene inside a swappable build.

## Safety and failure modes

Every failure in the swap machinery fails closed: the current snapshot stays, a `swap_refused` event and a Lesson are recorded, and the error is reported.

| Failure or misuse | Example | Guardrail (RFC 0004) |
|---|---|---|
| Unapproved code goes live | A record for a variant that never passed a gate is placed in the promotion source | **Promotion gates**: the runtime requires an `approved` event from a gate allowed in `evo.toml`; check 4 |
| Forged promotion | An attacker with write access to the promotion source adds a record | **Promotion gates** plus signed promotion records in staging and prod (check 5); **Full lineage** makes the forgery visible |
| Code injected through the swap channel | Something sends compiled code to the process | The process accepts only references and compiles source it fetched and hashed itself (check 3); there is no inbound code channel |
| Capability widening at swap time | A variant calls `net(host)` the incumbent never had | **Capabilities**: checked against the binary's manifest (check 7) |
| Conserved tampering | A promotion record claims different conserved hashes | **Conserved regions**: check 9; conserved code has no swap points |
| Gate relaxed by a mutation | A variant's source sets `approve="auto"` or `[live]`-like options | **Promotion gates**: gates and `[live]` come only from config |
| Bad variant in production | A variant passes fitness but breaks on real traffic | **Invariants** on every call during probation; automatic **Instant rollback** |
| Shared-state corruption | Old and new variants write a module-level cache in different formats | State footprint subset rule; **Invariants**; probation revert. Not fully solved (unresolved question 2) |
| Memory growth from old variants | A generator from gen-7 is never dropped while gens 8 to 12 are swapped | **Budgets**: `max_draining` refuses further swaps |
| Mixed variants inside one call | A recursive call sees gen-7 at the top and gen-8 below | Call pinning; snapshot publication is atomic |
| Swap machinery crashes mid-swap | Compile panic, promotion source unreachable | Fail closed: nothing is published until compile and checks succeed. A compiler panic is caught and refused; an abort or out-of-memory error in the in-process compiler still ends the process (see Drawbacks) |
| Results that can't be reproduced | Nobody can tell which variant handled a request | **Full lineage** and **Reproducibility**: `swapped` events with epochs, `site.variant` on every Lesson |

## Drawbacks

- **Speed.** Gene calls in swappable builds cost one indirect call and a pin check, and the compiler can't inline across them. Hot genes will want `@frozen`, which takes them off the live clock.
- **Complexity in the runtime.** Snapshots, draining, a promotion reader, signature checks, and an in-process compiler make the runtime larger and give it more to get wrong. The runtime itself is `@conserved` code, but its own bugs are not covered by evolution's guardrails.
- **No interruption of a running call.** v1 can't stop a variant that is stuck in a long call; probation only reacts when the call ends or raises.
- **Fleet drift.** Each process swaps on its own, so a fleet runs mixed epochs for a while, as in a rolling deploy.
- **A JIT in production.** Swappable release binaries must ship the Cranelift JIT, which adds size and attack surface. Frozen builds don't. A compiler abort or out-of-memory error during a swap ends the process instead of refusing the swap.

## Alternatives

- **Restart to swap (blue/green deploys only).** Simplest, and still available through frozen builds and normal releases. It loses in-memory state and puts every promotion on the slow clock, which defeats the healing use cases.
- **Resolve the variant on every call, with no pinning.** Simpler and slightly cheaper, but a recursive or mutually recursive call can run on two variants at once, and neither was evaluated that way.
- **Per-task world age (Julia).** Consistent, but a long-running loop never returns to top level and so never sees the new variant. Pinning per outermost gene call gives the same consistency with a bounded delay.
- **Inline across genes with deoptimization guards (HotSpot, V8).** Faster, much harder to build and to audit. The pinning semantics in this RFC allow it as a later implementation strategy without changing behavior.
- **Run promoted variants in the WASM sandbox in production.** Uniform isolation and capability enforcement, but slower and harder to call from native code. It may return as an opt-in mode for genes with wide capabilities (unresolved question 5).
- **Push swaps over a control socket.** Lower latency than pulling, but it adds an inbound channel to every production process. Pulling from `[live] source` keeps the process the only one that decides what it loads.

## Prior art

- **Erlang/OTP hot code loading**: two versions of a module may be loaded; processes move to the new one on their next fully qualified call; purging the old version kills processes still running it. Evolve keeps the "move on next entry" idea but refuses a swap instead of killing work (`max_draining`).
- **Julia's world age**: consistency for method redefinition, the model for snapshot epochs.
- **Linux kernel livepatch**: a per-task consistency model in which a task switches to patched code only when no patched function is on its stack. Call pinning is the same idea for one gene extent.
- **JVM HotSwap and DCEVM**: replacing method bodies while keeping signatures, the same restriction the gene contract imposes.
- **Read-copy-update** for publishing immutable snapshots without locking readers.
- **Feature flags and canary releases**: probation with automatic rollback.
- **Smalltalk and Lisp images**: live redefinition, and the lesson that unrestricted live change is hard to audit.

## Unresolved questions

Before `accepted`:

1. **Signing format and key management** for promotion records in staging and prod: plain Ed25519 keys in `evo.toml`, Sigstore, or the git commit signature if promotions become commits (RFC 0004 question 2)? And who signs promotions the runner approves on its own (`tests` and `auto` gates), given that a runner key in `[live] trust` lets machine-approved code go live? *Owner: RFC 0004 authors.*
2. **Shared-state format.** The footprint rule limits *which* module-level objects a variant touches but not *how*. Should genes be forbidden from mutating module-level objects at all, so all state passes through parameters? *Owner: this RFC, with the scoping RFC.*
3. **Conserved code that calls a gene.** RFC 0004 says conserved code is never mutated, but its behavior changes when a gene it calls is swapped. Should a `@conserved` caller pin its callees to `@frozen`, warn, or be an error? *Owner: this RFC and RFC 0004.*
4. **A Lesson-rate probation trigger.** Should probation also revert when the new variant raises Lessons faster than the previous incumbent? A first draft proposed "twice the rate over the previous 24 hours, at least 20 Lessons"; those numbers were never measured. An answer must define both windows, normalize per call rather than per hour so traffic swings don't trigger it, and say whether it uses the same bootstrap CIs as selection (RFC 0003). *Owner: RFC 0003 authors.*

Can wait until implementation:

5. Should genes with network or actuator capabilities run in the WASM sandbox even in production?
6. Fleet coordination: should a fleet swap in waves (canary first) under one command, and how is that recorded?
7. Interruption: should the JIT insert safepoints so probation can stop a stuck call?
8. How REPL redefinition in `dev` relates to swaps: same mechanism without a gate, or separate?
9. Every default in this RFC (`probation` 30 min, `invariant_sampling` 0.01, `max_draining` 4, `retain_warm` 1) is a provisional estimate. Each should be set from measurements in Phase 4 (Bloom) before `implemented`.

## Test plan

- **Pinning.** A recursive gene is swapped mid-recursion: every frame of the outermost call reports the same variant; the next outermost call reports the new one.
- **Atomic multi-gene swap.** Two genes promoted together under concurrent load: no call observes one new and one old (checked on every call).
- **Draining.** A closure created by the old variant keeps returning old behavior after the swap; once it is dropped, the code is unloaded and a `drained` event is recorded.
- **Retention limit.** Exceeding `max_draining` refuses the swap, records `swap_refused` with `retention_limit`, and leaves the snapshot unchanged.
- **Fail closed, one test per swap check.** One test for each numbered check in [How a swap reaches a process](#how-a-swap-reaches-a-process): each failure refuses, records the event and a Lesson, and leaves the incumbent running. The suite enumerates the checks from that list, so adding a check without a test fails.
- **Probation.** An injected invariant violation reverts the process within one call; the variant is marked `extinct` with actor `runtime:<process>`.
- **Promotion source.** A process reads records only from `[live] source`; an unreachable source leaves the snapshot unchanged and the program running; a record copied into the process's local fossil store but absent from the source is never applied.
- **Revert latency.** A revert to a warm variant needs no compile and completes without a restart.
- **Parametric swap.** A parameter-only variant swaps without invoking the compiler.
- **Concurrency model test.** The snapshot publication and pin logic in `evo-runtime` is model-checked (for example with `loom`) for lost calls, use-after-unload, and torn snapshots.
- **Frozen build.** The binary contains no swap points or variant loader (symbol and codegen checks); gene calls can be inlined; the embedded manifest matches the lineage; Lessons carry manifest variant ids; a live-routing `population` fails the build.
- **EvoBench.** A long-running variant of case [0001-date-format-drift](../bench/cases/0001-date-format-drift) heals and picks up the healed variant without a restart, with no input lost or processed twice.

## Implementation status

A prototype of the runtime core lives in [`crates/evo-runtime`](../crates/evo-runtime/) (`evo_runtime::live`), written against this draft. Gene bodies are pluggable code values, so it runs without a compiler; the interpreter and JIT will supply them. It covers:

- genome snapshots with epochs, atomic multi-gene publication, and call pinning per outermost gene call, inherited by spawned tasks;
- draining with `drained` events, `max_draining`, and `retain_warm`;
- all eleven swap checks, failing closed with a `swap_refused` event and a Lesson. The runtime recomputes the source hash, the contract hash, and the state footprint from the variant source (through `evo-syntax`) instead of trusting the record. Signatures are Ed25519 over the record's canonical JSON, a stopgap until unresolved question 1 is settled;
- probation with automatic revert, invariant sampling afterwards, warm reverts, and parametric swaps without a compile;
- a directory promotion source that is pulled, never pushed to;
- `@frozen` genes, and a frozen genome type with direct calls, folded parameters, and no swap path.

Its tests follow the test plan above, including a loom model check of snapshot publication and a test that fails when this RFC's check list and the code disagree. Not yet built, because the pieces they need don't exist: JIT specialization caches, frozen-build codegen (inlining, constant folding, symbol checks), an HTTPS source, `population` routing, the `evo promote` / `evo revert` commands, and the long-running EvoBench case. The default values still await measurement (unresolved question 9).
