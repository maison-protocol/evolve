---
rfc: 0007
title: Pattern matching, clause functions, and proper tail calls
status: draft
authors: [maison-protocol]
created: 2026-12-02
phase: Sprout → Root
requires: [0001, 0002, 0003, 0004, 0006]
spec: [spec/grammar.ebnf]
---

# RFC 0007: Pattern matching, clause functions, and proper tail calls

## Summary

Brings Elixir's style of recursion to Evolve, in Python spelling. It adds four things:

1. **Patterns**: literal, range, capture, pin (`^x`), sequence (`[head, *tail]`), mapping (`{"k": v, **rest}`), schema (`Order(id=i)`), or (`a | b`), and `as` patterns.
2. A **`match` statement** that uses them. Unlike Python's, a `match` that matches nothing raises `MatchError` instead of doing nothing.
3. **Clause functions**: `def` heads may hold patterns and an `if` guard. Neighbouring clauses with the same name and arity form one method, tried top to bottom. Multiple dispatch (RFC 0001) still chooses between methods by type; clauses choose within a method by shape and value.
4. **Proper tail calls**: a call in tail position, `return f(x)`, never grows the stack. The optional `@tailrec` decorator makes the compiler check that every self-call is a tail call. Non-tail recursion has a depth limit that raises a Lesson instead of crashing.

The grammar changes are in [`spec/grammar.ebnf`](../spec/grammar.ebnf). `match` and `case`, reserved by RFC 0001, become soft keywords.

## Motivation

Evolve's missions handle nested, irregular data: JSON tool calls between agents, message streams, model configs, parse trees. Code that handles such data is clearest when it is written as a list of shapes, one for each kind of input, and when walking nested data is plain recursion. Elixir shows the style works for production systems; Erlang has run telecom switches on it for decades.

Today an Evolve programmer writes this:

```evo
def handle(msg: dict) -> Reply:
    if msg.get("type") == "tool_call" and "name" in msg and "args" in msg:
        return run_tool(msg["name"], msg["args"])
    elif msg.get("type") == "text" and msg.get("content"):
        return Reply.text(msg["content"])
    else:
        return Reply.ignore()                  # an unknown message vanishes here
```

Three things go wrong. The shape test and the field access are written twice. An unknown message falls into `else` and is silently ignored, so nothing records that the protocol drifted. And if the author writes a loop as recursion, as an Elixir or Scheme programmer would, a long enough input overflows the stack, because Evolve inherits Python's lack of tail calls.

This RFC serves:

- **Agent-to-agent systems** ([vision](../docs/vision.md#-mission)): a server loop is a tail-recursive function over its state, and a protocol is a list of message shapes. An unmatched message is a `MatchError` Lesson, which is exactly the signal healing needs.
- **AI-native apps**: tool-call payloads and model outputs are nested dicts and lists; mapping and sequence patterns read them in one line.
- **The improvement loop itself**: a clause is a natural unit of mutation. Healing a failure often means "add a case for this new input shape", which RFC 0003's structural operators can do as an `add_clause` edit that a human reviews as a few lines. The date-format drift in [EvoBench case 0001](../bench/cases/0001-date-format-drift/) is that kind of fix.

## Guide-level explanation

### Matching shapes

```evo
def handle(msg: dict) -> Reply:
    match msg:
        case {"type": "tool_call", "name": name, "args": args}:
            return run_tool(name, args)
        case {"type": "text", "content": text} if text:
            return Reply.text(text)
        case {"type": "error", **details}:
            raise AgentError(details)
```

Each `case` is tried in order. A mapping pattern matches a dict that has at least those keys; `**details` collects the rest. Names in a pattern (`name`, `args`, `text`) are **captures**: they bind the matched part, and they exist only inside that case. The `if` after a pattern is a **guard**.

If no case matches, `match` raises `MatchError`, which becomes a Lesson (RFC 0002). To ignore everything else on purpose, say so with a wildcard:

```evo
def describe(msg: dict) -> str:
    match msg:
        case {"type": kind}:
            return f"a {kind} message"
        case _:
            return "something else"
```

Literals, ranges, and symbols compare by value:

```evo
def grade(score: int) -> str:
    match score:
        case 90..=100: return "A"
        case 80..90:   return "B"
        case _:        return "C"
```

To compare with a value you already have, **pin** it with `^`. A bare name always captures, so the compiler refuses a capture that would hide a name already bound in the function or module:

```evo
def is_ping(msg: dict, expected: str) -> bool:
    match msg:
        case {"id": ^expected, "type": :ping}:
            return true
        case _:
            return false
```

Writing `case {"id": expected, …}` there is an error with the hint "`expected` is already bound: write `^expected` to compare, or choose a new name". This closes the best-known trap of Python's `match`.

### Functions made of clauses

A function can be written as several clauses, one per shape of input:

```evo
def total([]) -> int:                 return 0
def total([head, *tail]) -> int:      return head + total(tail)
```

The clauses are tried top to bottom. `[]` matches only an empty list; `[head, *tail]` matches a list with at least one element. Binding `tail` is cheap: it never copies the list.

A guard goes after the parameters:

```evo
def fact(0) -> int:                   return 1
def fact(n: int) if n > 0 -> int:     return n * fact(n - 1)
```

`fact(-1)` matches no clause and raises `NoClauseError`, a Lesson that names the function and the argument types.

### Tail calls

`total` and `fact` above both do work *after* the recursive call returns (`head + …`, `n * …`), so each step needs a stack frame. Rewritten with an accumulator, the recursive call is the last thing the function does:

```evo
@tailrec
def sum_into([], acc: int) -> int:                return acc
def sum_into([head, *tail], acc: int) -> int:     return sum_into(tail, acc + head)

@tailrec
def fact_into(0, acc: int) -> int:                return acc
def fact_into(n: int, acc: int) if n > 0 -> int:  return fact_into(n - 1, acc * n)
```

A call written as `return f(...)` is a **tail call**. Evolve guarantees that tail calls never grow the stack, so `sum_into` handles a list of ten million elements in constant stack space, like a loop. This holds for calls to any function, not only to the function itself, so mutually recursive functions and state machines work too.

`@tailrec` asks the compiler to check that every recursive call in the function is a tail call. Without the accumulator, `@tailrec` on `fact` would be an error: "this call is not a tail call: `n * fact(n - 1)` multiplies after it returns; carry the product in an accumulator".

Recursion that is not in tail position still works, up to a depth limit set in `evo.toml` (default 10,000 frames). Past it, the call raises `RecursionDepthError`, a Lesson. The process never crashes from a stack overflow.

A long-running agent loop is a tail call over its state:

```evo
def serve(inbox: Inbox, state: State) -> State:
    match inbox.next():
        case Message(kind=:stop):
            return state
        case Message(kind=:task, body=body):
            return serve(inbox, state.after(handle(body)))
```

### Clauses, types, and dispatch

Multiple dispatch already lets a function recurse over nested data by type, without any patterns:

```evo
SECRET_KEYS = {"api_key", "password", "token"}

def redact(d: dict) -> dict:
    return {k: ("***" if k in SECRET_KEYS else redact(v)) for k, v in d.items()}
def redact(xs: list) -> list:
    return [redact(x) for x in xs]
def redact(leaf):
    return leaf
```

These three are plain methods: dispatch picks the most specific one for each value. Clauses add value and shape on top of types. The rule is short: **types choose the method, then patterns choose the clause.**

```evo
def merge(a: dict, b: dict) -> dict:
    return {**a, **{k: merge_value(a.get(k), v) for k, v in b.items()}}

def merge_value(x: dict, y: dict) -> dict:    return merge(x, y)
def merge_value(x, y):                        return y
```

### Genes made of clauses

A gene can be a group of clauses. Evolution may then add, remove, or reorder clauses, while the gene's contract stays fixed:

```evo
gene def parse_date(raw: str) if "/" in raw -> Date:    return Date.strptime(raw, "%d/%m/%Y")
gene def parse_date(raw: str) -> Date:                  return Date.strptime(raw, "%Y-%m-%d")
```

Here the first clause is what an `add_clause` operator would propose after a run of `ParseError` Lessons on dates with slashes. The reviewer sees one new clause, and the old behavior below it is untouched.

## Reference-level explanation

### Patterns

| Pattern | Example | Matches | Binds |
|---|---|---|---|
| Wildcard | `_` | anything | nothing |
| Capture | `name`, `n: int` (clause parameters only) | anything; with an annotation, a value of that type | `name` |
| Literal | `0`, `-1`, `2.5`, `"ok"`, `r"\d"`, `true`, `none`, `:stop` | a value equal to it (`==`); `true`, `false`, `none` by identity | nothing |
| Range | `0..10`, `90..=100`, `-1.0..=1.0` | a number `x` with `x in range` | nothing |
| Pin | `^limit` | a value equal to the bound name's value | nothing |
| Value | `Color.red`, `http.OK` | a value equal to the dotted name's value | nothing |
| Sequence | `[]`, `[a, b]`, `[head, *tail]`, `[*_, last]` | a `list` of the right length | the parts |
| Tuple | `()`, `(a,)`, `(x, y)`, `(first, *rest)` | a `tuple` of the right length | the parts |
| Mapping | `{}`, `{"id": i}`, `{:kind: k, **rest}` | a `dict` that has **at least** the listed keys, each value matching | the parts; `**rest` a new dict of the other keys |
| Schema | `Order(id=i, total=t)`, `int()` | an instance of the named schema or type whose named fields match | the parts |
| Or | `0 \| 1`, `[] \| none` | any alternative, tried left to right | the same names in every alternative |
| As | `[_, *_] as xs` | what the inner pattern matches | the inner bindings and `xs` |
| Group | `(p)` | what `p` matches | what `p` binds |

Rules:

- **Captures.** A bare `NAME` in a pattern is a capture, never a comparison. In a `case`, a capture may not reuse a name bound in the enclosing function (parameters and locals) or defined at the top level of the same module: that is a compile error with the pin hint. Imported and built-in names may be shadowed. Captures in a `case` are scoped to that case block and its guard, like comprehension variables (RFC 0001); ordinary assignments inside the block bind in the function as usual.
- **One binding per name.** A name may be bound once per pattern: `[x, x]` is an error with the hint "compare with a guard: `[x, y] if x == y`". Every alternative of an or-pattern must bind the same set of names.
- **Pins** refer to a name bound in an enclosing scope, or, in a clause head, to a parameter bound to the left of the pin in the same head.
- **Sequences.** At most one starred sub-pattern per sequence. `[...]` matches only `list` and `(...)` only `tuple`; strings, bytes, dicts, ranges, and arrays never match a sequence pattern. A one-element tuple pattern needs its comma, as in expressions.
- **Rest bindings.** `*tail` binds a `list` (or `tuple`) of the remaining elements. It behaves exactly like a copy: later changes to the subject are not visible through it. Implementations must make binding it O(1), for example by sharing the buffer and copying on the first write to either side, so that recursion over `[head, *tail]` is linear in total. `*_` binds nothing.
- **Mappings** match by subset, so `{}` matches every dict. To match only an empty dict, use a guard: `case d if not d:`. Keys are literals, value patterns, or pins. A key listed twice is a compile error. `**rest` comes last; `**_` is not allowed, because ignoring extra keys is already the default.
- **Schema patterns** take keyword sub-patterns only; there is no positional form and no `__match_args__`, since Evolve has no dunder protocol. `T()` with no sub-patterns is a type test: `case int() as n:`. Field order does not matter.
- **Constants only.** A pattern never runs user code apart from `==` on literals, pins, and values, and the type test in schema patterns. f-strings, string macros other than `r` and `b`, calls, and operators other than unary minus are errors with the hint "a pattern must be a constant; compare in a guard".

### The `match` statement

```text
match SUBJECT:
    case PATTERNS [if GUARD]:
        block
    ...
```

- `match` is a soft keyword: it starts a match statement only at the start of a statement whose logical line ends in `:` outside brackets. So `match = re.find(...)`, `match(x, y)` and `match[i]: int = 0` stay ordinary code. `case` is a keyword only at the start of a line directly inside a match block.
- The subject is evaluated once. `match a, b:` matches the tuple `(a, b)`, and `case PAT1, PAT2:` is the tuple pattern `(PAT1, PAT2)`.
- Cases are tried top to bottom. For each, the pattern is matched, then the guard, if any, is evaluated with the captures bound. The first case whose pattern and guard both succeed runs; no other case runs.
- If no case matches, `match` raises `MatchError`. The Lesson records the subject's type and fingerprint and the location of the `match` (RFC 0002); it never records the subject's value.
- `match` is a statement. An expression form is unresolved question 2.

### Guards

- A guard is `if` followed by a pipe-level expression, as in comprehension filters (RFC 0001): a conditional expression in a guard needs parentheses.
- A guard runs with **no capabilities**, whatever the enclosing function holds (RFC 0004). A guard that calls code needing a capability is a compile error when the compiler can see it, and otherwise raises `CapabilityError` at run time. So dispatch never performs I/O, reads the clock, or draws random numbers, and selecting a clause is deterministic (RFC 0003, Determinism).
- A guard that raises does **not** count as false: the failure propagates and becomes a Lesson that points at the guard. Elixir treats a guard error as a failed match; Evolve does not, because that would hide a failure (RFC 0004, fail closed).

### Clause functions

A `def` or `gene def` is a **clause** if any positional parameter is a pattern other than a plain capture, or if it has a guard.

**Clause groups.**
- A clause group is a run of **consecutive** top-level `def`s in one module with the same name and the same number of positional parameters, of which at least one is a clause. Plain `def`s inside the run join the group. Consecutive plain `def`s with no clause among them stay ordinary methods (RFC 0001), so existing code such as `collide` in the README is unchanged.
- A clause whose name and arity match an earlier group in the same module, but which is separated from it by another statement, is a compile error: "clauses of `total/1` must be written together".
- A group is either all `def` or all `gene def`. Mixing them is an error.
- Decorators go on the first clause and apply to the whole group. A decorator on a later clause is an error.

**Shape of a group.** All clauses of a group must have:
- the same number of positional parameters, and no `*args`, `**kwargs`, or defaults;
- identical keyword-only parameters (names, types, defaults), which take no part in matching;
- the same declared return type, where one is declared; clauses that omit it inherit it.

The positional parameters of a group are **positional-only**: clauses may name them differently or not at all, so they cannot be passed by keyword.

**Dispatch signature.** Each clause has a type for each positional parameter: its annotation if it has one; otherwise the type its pattern implies (`list` for `[...]`, `tuple` for `(...)`, `dict` for `{...}`, `T` for `T(...)`, `int`, `float`, `str`, `bool`, `none`, or `Symbol` for a literal or range, the union of its alternatives for an or-pattern); otherwise `Any` (captures, wildcards, pins, and value patterns). The group's **signature** is, per position, the union of its clauses' types, or `Any` if any clause has `Any` there.

The group is **one method** of its generic function, with that signature. Dispatch (RFC 0001) selects among methods as before; then the group's clauses are tried in source order. The first clause whose patterns all match, left to right, and whose guard succeeds runs. If none does, the call raises `NoClauseError`; dispatch does **not** fall through to a less specific method. A group whose signature equals that of another method in the same module is a compile error.

**Semantics by translation.** A group means the same as one method whose body is a `match` over its arguments:

```text
def f(P1, P2) if G1 -> T: B1          def f(a0: S0, a1: S1) -> T:       # S0, S1: the group signature
def f(Q1, Q2) -> T:       B2    ==        match a0, a1:                 # a0, a1: fresh names
                                              case P1, P2 if G1: B1
                                              case Q1, Q2:       B2
                                              case _: raise NoClauseError(f, a0, a1)
```

Implementations may compile a group or a `match` to a decision tree, as long as the observable order of guard evaluation is the source order above.

**Reachability.** A clause or case that can never run, because an earlier one without a guard matches everything it matches, is a compile error ("unreachable: the clause on line 12 already matches every value this one does"). The compiler reports it when it can prove it; it is not required to find every case.

### Tail calls

**Tail position.** A call expression `f(...)`, a method call `x.m(...)`, or a pipe `x |> f(...)` is in tail position when either:
- it is the whole expression of a `return` statement, or the whole body of a lambda; or
- it is a branch of a conditional expression that is itself in tail position.

A `return` that is lexically inside an `attempt` block (in its body, a `learn` clause, or `always`) or inside a `with` block of the same function is **not** a tail return, because the `always` block or the context exit must run after the call. Broadcast calls `f.(x)`, calls inside comprehensions, and the operands of `and`, `or`, and other operators are never in tail position. A call written as a bare expression statement on the last line of a function is not a tail call either: the function then returns `none` after it.

**Guarantee.** A tail call replaces the caller's frame. Any chain of tail calls, between any Evolve functions, methods, lambdas, and genes, runs in bounded stack space. This holds in the interpreter and in compiled code. A call into foreign code (Python through PyO3, Rust plugins, host functions) is an ordinary call.

**`@tailrec`.** On a `def`, `gene def`, or clause group, `@tailrec` makes it a compile error if any call to the same generic function, anywhere in the body, is not in tail position. It checks self-recursion only. Mutual tail calls are still guaranteed, but not checked. The error message names the call and why it is not in tail position (an operator after it, an `attempt` or `with` around it, a missing `return`).

**Depth limit.** Non-tail recursion uses the stack. Its depth is limited by `max_depth` in `evo.toml` (`[runtime] max_depth`, default 10,000 frames). Only active frames count; frames replaced by tail calls do not. Reaching the limit raises `RecursionDepthError`. Running out of native stack before the limit must also raise `RecursionDepthError` (for example through guard pages), never crash the process. `max_depth` can be set only in `evo.toml`, never in source. A sandboxed variant runs with the incumbent's limit.

**Lessons.** A Lesson raised after tail calls has a shorter `stack` than the same failure without them: the replaced frames are gone. How to record that frames were elided is unresolved question 4.

**Live swapping (RFC 0006).** Call pinning is unchanged, with one addition: when the frame that owns a task's pin (its outermost gene call) is replaced by a tail call, the pin is released and the callee pins the current snapshot, as a new outermost call would. A tail-recursive gene loop such as `serve` therefore picks up a promoted variant on its next iteration, and never keeps a swap draining forever. This is safe for the same reason RFC 0006 lets a plain loop move to a new epoch at its next gene call: once the old frame is gone, the only state carried forward is the arguments, and their types are fixed by the gene's contract. Tail calls in nested frames keep the pin.

### Genes

- The **contract** (RFC 0003) of a gene that is a clause group is its name, positional arity, group signature, keyword-only parameters, return type, and its `@tailrec` decorator if present.
- A variant may add, remove, reorder, or rewrite clauses and guards, as long as the contract is unchanged. A variant whose group signature differs from the incumbent's, even by widening, is a contract change and is rejected at proposal time.
- A variant of a `@tailrec` gene must keep `@tailrec` and pass its check. A variant that fails the check is rejected and its compile error is recorded as a Lesson.
- New structural operators for RFC 0003's operator library: `add_clause` (insert a clause before the one that failed, built from a Lesson's input types), `tighten_guard`, `reorder_clauses`, and `split_clause`. The library itself, and its tests, belong to RFC 0003.
- Literal patterns count toward a variant's size like any other CST node (RFC 0003, size limits), and the promotion diff (RFC 0004) lists added clauses first, so a clause that only matches the visible examples is easy for a reviewer to spot.

### Grammar

The changes to [`spec/grammar.ebnf`](../spec/grammar.ebnf):

- `match_stmt` and `case_block` join `compound_stmt`.
- `func_def` and `gene_def` take an optional `guard` between `)` and `->`.
- `param_item` takes a `pattern` with an optional `: type`, tried after a plain parameter.
- A new **Patterns** section defines `pattern` and its alternatives.
- `match` and `case` move from "reserved for later RFCs" to the soft keywords.

`_` gains no new role: as a pattern it is the discard of RFC 0001's first role.

### Diagnostics

Parser hints (each needs a file in `tests/syntax/err/`):

| Input | Message |
|---|---|
| `[head \| tail]` in a pattern | Elixir spelling: write `[head, *tail]` |
| `def f(x) when x > 0:`, `case x when …:` | use `if` for a guard |
| `case f"{x}":`, `case a + 1:` | a pattern must be a constant; compare in a guard |
| `case Point(1, 2):`, `case f(x):` | name the fields: `Point(x=1, y=2)` |
| `case` outside a `match` block | `case` belongs inside a `match` block |
| `defp f(x):` | use `def`; a leading `_` makes a function private to its module |
| two starred sub-patterns, `**_` in a mapping | at most one rest pattern; extra keys are already ignored |

Compiler errors: a capture that hides a bound name (pin hint); a name bound twice; or-alternatives binding different names; a split clause group; mixed `def` and `gene def` in a group; a decorator on a later clause; defaults, `*args`, or mismatched keyword-only parameters or return types in a group; a group with the same signature as another method; an unreachable clause or case; an `@tailrec` violation.

Runtime errors, each a Lesson: `MatchError`, `NoClauseError`, `RecursionDepthError`, and `CapabilityError` from a guard.

## Lessons from Elixir

| Elixir | Evolve | Why |
|---|---|---|
| Multi-clause functions, tried in order | **Adopt** as clause groups | The heart of the style |
| `when` guards, limited to a fixed list of functions | **Adapt**: `if`, any expression, run with no capabilities | Same keyword as Python's `case … if`; capabilities give purity without a whitelist |
| Guard that raises counts as false | **Decline**: it propagates | A hidden failure is a lost Lesson |
| `FunctionClauseError`, `CaseClauseError` | **Adopt** as `NoClauseError`, `MatchError` | Fail closed |
| Pin operator `^x` | **Adopt** | Fixes capture-versus-compare explicitly |
| `[h \| t]` cons patterns on linked lists | **Adapt**: `[h, *t]`, O(1) rest binding on lists | `\|` already means union and or-pattern; Evolve lists are arrays |
| `%{k: v}` map patterns match a subset | **Adopt** | Python does the same |
| `%User{name: n}` struct patterns | **Adopt** as `User(name=n)` | Python spelling |
| Repeated variable `[x, x]` means equality | **Decline** | Easy to misread; use a guard |
| Proper tail calls everywhere | **Adopt**, for calls written `return f(...)` | Recursion as iteration; agent loops |
| `case` is an expression | **Defer** (unresolved question 2) | A statement first, like Python |
| `cond` | **Decline** | `if`/`elif` covers it |
| `with` happy-path chaining | **Decline** | `with` is Python's context manager; `attempt`/`learn` handles the error path |
| `=` as a match operator | **Defer** (unresolved question 10) | Sequence destructuring already exists |
| Default arguments with a function head | **Decline** in clause groups | Use a plain wrapper function |
| Clauses must be grouped (a warning) | **Adopt as an error** | |
| Unreachable clause (a warning) | **Adopt as an error** when provable | |
| Binary patterns `<<a::8, rest::binary>>` | **Defer** to a bytes RFC | |
| New code reached on a fully qualified call | **Adapt**: a tail call at the outermost gene frame re-pins (RFC 0006) | Long-running loops still take swaps |

## Lessons from Python

| Python | Evolve | Why |
|---|---|---|
| `match`/`case` (PEP 634) | **Adopt** with the changes below | Python users already know it |
| `case NAME:` captures, a known trap | **Adapt**: still captures, but hiding a bound name is an error; use `^NAME` or a dotted name | Keeps the Python reading, removes the trap |
| No match does nothing | **Decline**: `MatchError` | Fail closed |
| Captures leak into the function | **Decline**: scoped to the case | Same rule as comprehensions |
| Sequence patterns match any sequence | **Adapt**: `[...]` lists only, `(...)` tuples only | One pattern, one type: dispatch needs it |
| `str` is not a sequence pattern | **Adopt** | |
| Mapping patterns, `**rest` | **Adopt** | |
| Positional class patterns via `__match_args__` | **Decline** | No dunder protocol; keywords are clearer |
| Guards `case p if g:` | **Adopt**, and in `def` heads | |
| Or-patterns bind the same names; irrefutable case must be last | **Adopt** | |
| Tuple parameters in `def` (removed by PEP 3113) | **Reintroduce** as clause patterns | PEP 3113 removed them as a little-used special case. In Evolve, patterns in heads are how clauses join dispatch, and they are what evolution edits |
| No tail calls; recursion limit 1000 | **Decline**: proper tail calls, `max_depth` 10,000 in `evo.toml` | Guido's objection was lost traceback frames; unresolved question 4 answers it |

## Safety and failure modes

| Failure or misuse | Example | Guardrail (RFC 0004) |
|---|---|---|
| Infinite tail recursion | A variant's `serve` never reaches its base case; the stack does not grow, so nothing overflows | Budgets and per-call timeouts (resource exhaustion) |
| Deep non-tail recursion | `total` over a million-element list | `RecursionDepthError` Lesson; native overflow is caught too, so the process fails closed instead of crashing |
| Raising the depth limit from code | A variant sets a larger limit for itself | `max_depth` exists only in `evo.toml`, which mutations cannot touch, like gates |
| A variant loses tail position | A mutation turns `return f(t, acc + h)` into `return h + f(t, acc)`; small examples still pass | `@tailrec` is part of the contract, and the variant is rejected. Without it: the depth limit, holdout data with long inputs, and the human gate |
| Effects during dispatch | A guard logs, reads a file, or calls an agent | Guards run with no capabilities (capabilities default to none); violations fail closed |
| A failing guard hides an error | A guard divides by zero and the next clause runs instead | The guard's failure propagates as a Lesson |
| Silent fallthrough | An unknown message type is ignored | `MatchError` / `NoClauseError` Lesson |
| Capture instead of compare | `case LIMIT:` matches everything | Compile error with the pin hint |
| Fitness gaming with literal clauses | A variant adds `def parse_date("2026-11-21") -> Date:` for each visible example | Holdout data, size limits (RFC 0003), and the human gate, with added clauses listed first in the diff |
| Widening what a gene accepts | A variant adds a clause for a type the incumbent's signature excluded | The group signature is part of the contract; the variant is rejected at proposal |
| Reordering changes behavior | A variant moves a broad clause above a narrow one | Unreachable-clause error when provable; otherwise regression Lessons, invariants, and the human gate |
| Cleanup skipped by a tail call | `return f(x)` inside `attempt` would skip `always` | Not a tail position by definition; `always` and context exits always run |
| A swap that never lands | A tail-recursive gene loop holds its pin forever and the swap drains until `max_draining` | Re-pin when the outermost gene frame is replaced (RFC 0006 call pinning) |
| Decision-tree blowup | A variant with hundreds of overlapping clauses makes compilation slow | Size limits (RFC 0003) and budgets on the sandboxed compile |
| Values leaked into Lessons | A `MatchError` on a payload holding a token | Lessons carry type and fingerprint, never the value (RFC 0002 redaction) |

## Drawbacks

- **Two selection rules.** Methods are chosen by specificity, clauses by order. The rule "types choose the method, patterns choose the clause" is short, but it must be taught, and a reader must look at whether `def`s are adjacent to know which applies.
- **Adjacency matters.** Adding a clause next to a run of plain `def`s turns them into a group. When their types are disjoint, behavior is the same; when they overlap, order now decides. The unreachable-clause error catches the clearest mistakes, not all of them.
- **Lost frames.** Tail calls make some Lessons shorter, which is the cost Python declined. Unresolved question 4 limits the damage but does not remove it.
- **More grammar.** Patterns are a second small language inside the expression language, with their own meaning for `|`, names, and `{}`.
- **Implementation cost.** Tail calls need a trampoline in the interpreter, Cranelift's tail calling convention, and Wasm tail calls (`return_call`) in the sandbox. O(1) rest bindings need shared list buffers before the memory model is settled.
- **Unfamiliar to Python users.** Patterns in `def` heads are new to most of them. The `match` statement, which they know, covers the same ground, so clause functions can be learned later.

## Alternatives

- **`match` only, no clause functions** (Python). Smaller, but recursive code stays a single function with one big `match`, patterns never take part in dispatch, and evolution cannot treat a clause as a unit.
- **Clause functions only, no `match`.** Elixir has both because shapes appear in the middle of functions too. Python users would also miss `match`.
- **Value dispatch through types** (Julia's `Val{0}`). No new syntax, but awkward to write and read, and no guards.
- **Fall through to the next method when no clause matches.** Closer to Elixir, where all clauses form one list. It makes the outcome depend on methods defined in other modules, so a reader cannot see from one file what happens.
- **Explicit tail calls only** (Rust's proposed `become`, Clojure's `recur`). Every tail call is visible, which helps when reading Lessons. `recur` handles only self-calls, so agent loops and state machines would still overflow. `become` adds a keyword that Elixir and Scheme programmers would not expect. `return f(x)` already says that the call is the last thing the function does; `@tailrec` gives the check to those who want it.
- **No tail calls** (Python). Keeps every frame, but loops written as recursion, the core of the style this RFC adopts, would fail on long inputs.
- **`when` as the guard keyword.** Familiar to Elixir users, but `if` is already a hard keyword, Python uses it in `case … if`, and one guard keyword is enough.
- **Guard after the return type** (`def f(n) -> int if n > 0:`). It reads as a conditional type. Before `->`, the guard stays next to the parameters it tests.

## Prior art

- **Elixir and Erlang**: multi-clause functions, guards, the pin operator, `FunctionClauseError`, proper tail calls, and hot code loading that moves a process to new code on its next fully qualified call.
- **Python**: structural pattern matching (PEP 634, PEP 635 for the rationale, PEP 636 tutorial) and the removal of tuple parameters (PEP 3113).
- **Scheme** (R7RS): proper tail calls as a language guarantee, with the same definition of tail position by syntax.
- **Scala `@tailrec`, Kotlin `tailrec`, Clojure `recur`**: compiler-checked self tail calls.
- **Rust**: range patterns, exhaustiveness checking, and the explicit tail call proposal (`become`, RFC 3407).
- **ML and Haskell**: functions as equations over patterns; Maranget, "Compiling Pattern Matching to Good Decision Trees" (2008).
- **WebAssembly tail calls** (`return_call`, part of Wasm 3.0) and **Cranelift's `tail` calling convention**, the two targets that must honor the guarantee.
- **Julia**: multiple dispatch by type, which clause groups extend rather than replace.

## Unresolved questions

1. **Guard position and keyword.** This RFC places `if GUARD` before `->`. Review should confirm this against the alternatives above. Owner: RFC 0007 authors, before `review`.
2. **`match` as an expression** (`label = match x: …`). Useful, but needs an indentation rule for an expression that holds blocks. Owner: RFC 0007 authors; can wait until after the statement form ships.
3. **Exhaustiveness.** When a subject's type is a finite union (`bool`, `T | none`, a union of schemas), should a missing case be a warning or an error? Proposal: a warning in Phase 1, an error once `evo-types` can prove it. Owner: the types RFC.
4. **Elided frames in Lessons.** Proposal: an optional `tail_elided` count on each `stack` frame of `spec/lesson.schema.json`, and in debug builds a ring of the last 8 replaced frames. Owner: RFC 0002.
5. **Re-pinning on tail calls.** The rule in [Live swapping](#tail-calls) should move into RFC 0006's call pinning section, so pinning is defined in one place. Owner: RFC 0006.
6. **Rest bindings and the memory model.** "Behaves like a copy, costs O(1)" needs shared, copy-on-write list buffers. The [memory model brainstorm](../brainstorm/2026-11-21-memory-model.md) leans toward copy-on-write for arrays and frames and aliasing for lists. Owner: the memory model RFC.
7. **Array patterns.** Should `[...]` also match 1-d arrays, and should there be shape patterns such as `Array(shape=(n, 3))`? Owner: RFC 0005.
8. **Guards that mutate.** Capabilities stop I/O in guards, but not `xs.pop()` on an argument. Can the compiler forbid in-place mutation in guards, or should guards see read-only views? Owner: the memory model RFC.
9. **Default `max_depth`.** 10,000 is a guess. Measure real recursion depths in the Phase 1 corpus and in EvoBench before fixing it. Owner: runtime maintainers.
10. **Destructuring assignment with any pattern** (`{"id": id} = payload`, raising `MatchError` on failure). Owner: RFC 0007 authors; can wait.
11. **Clause groups and RFC 0001's positional-only question.** Group parameters are positional-only by this RFC. Does that answer RFC 0001 unresolved question 5, or should `/` exist for plain methods too? Owner: RFC 0001.

## Test plan

- **Parser corpus.** `tests/syntax/ok/patterns.evo`, `match.evo`, and `clauses.evo` cover every row of the pattern table, guards in `case` and `def`, `gene def` groups, and the soft-keyword cases (`match = …`, `match(x)`, `match[i]: int = 0`, `case` as a name outside match blocks). One file in `tests/syntax/err/` per parser hint in the Diagnostics table. Round-trip tests as for RFC 0001.
- **Doc samples.** Every `evo` block in this RFC is allowlisted in `tests/syntax/docs-allowlist.txt` until the parser supports it, and must parse once it does.
- **Matching semantics.** One conformance test per pattern rule: subset mapping matches, `{}` matching any dict, `[...]` refusing tuples and strings, or-pattern binding checks, pin to an earlier parameter, capture scope ending at the case, the hidden-name error, and `MatchError` on fallthrough.
- **Differential test.** For randomly generated clause groups and inputs, the compiled decision tree selects the same clause, and evaluates guards in the same order, as a reference interpreter of the translation to `match`.
- **Dispatch interplay.** A group and a more specific plain method in another module; `NoClauseError` with no fall-through; duplicate-signature error; adjacency rules (split group, mixed `def`/`gene def`, decorator on a later clause).
- **Tail calls.** `sum_into` over 10⁷ elements and mutually recursive `is_even`/`is_odd` to 10⁶ run in bounded stack, in the interpreter and in compiled code. A `return f(x)` inside `attempt`, inside `with`, and as a bare last statement each grow the stack and reach `RecursionDepthError`. Both branches of a conditional in tail position are tail calls.
- **`@tailrec`.** One error test per reason (operator after the call, inside `attempt`, inside `with`, inside a comprehension, missing `return`) and one passing test per form of tail position.
- **Depth.** Non-tail recursion past `max_depth` raises `RecursionDepthError`; a frame larger than the native stack allows raises it too, in the interpreter, compiled code, and the Wasm sandbox. A `max_depth` in source is rejected.
- **Cost of rest bindings.** Summing `[head, *tail]` over n and 2n elements takes about twice as long, not four times, and the subject is unchanged afterward.
- **Guards.** A guard calling `fs.read` is a compile error when visible and a `CapabilityError` otherwise; a guard that raises produces a Lesson pointing at the guard.
- **Genes.** A variant that adds a clause within the signature is accepted; one that widens the signature or drops `@tailrec` is rejected at proposal. RFC 0006 pinning: a tail-recursive gene loop reports the new variant on the iteration after a swap, and nested tail calls keep the pin.
- **EvoBench.** A new case in which an agent server raises `MatchError` on a new message kind, healed by `add_clause`, scored by `bench/run.py`. Case 0001, re-expressed in Evolve, healed by a guarded clause like the `parse_date` example.
