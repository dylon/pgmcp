# Stack-safe flattening of recursive Rust programs

> **Status:** durable design guidance and implementation record
> **Scope:** mutually recursive functions, generated traversals, recursive value
> lifecycles, codecs, parsers, evaluators, matchers, and flat cache arenas
> **Primary lesson:** discover the recursive closure with libcpg, then move that
> whole closure—not isolated functions—from the native call stack to a typed,
> heap-backed machine.

This note calls the resulting explicit machine a **pushdown automaton (PDA)**:
a loop whose pending control state lives in a last-in, first-out heap stack.
Strictly, most implementations described here are deterministic pushdown
*transducers* with data-bearing frames rather than classical recognizers with a
finite stack alphabet. “PDA” is retained as the established engineering term.

The note records the reusable lessons from two stack-safety programs:

- local checkout `../f1r3node-rust-mettail/`, branch `feature/mettail`, at
  revision `dcc4600d4560a32671302841c79e2a1637091f83`;
- local checkout `../mettail-rust/`, branch
  `followup/mettail-boy-scout-ci-repairs`, at revision
  `1d2d8ce8c902399cbeb567294f0b9acc93d4c07c`.

It also records two pieces of pgmcp/libcpg provenance:

- libcpg's call-graph strongly connected component analysis identified the
  mutually recursive production families and later verified that conversions
  removed those cycles; the relevant local `../libcpg-ax-epic/` revision is
  `6d55d4a05b1583ac75ba6c5af84c902d06b060a7`;
- pgmcp revision `45d5994f26f5edb31c08da02182c9080b7e49133`
  first applied the discipline to recursive cache data; libcpg revision
  `1132111de532eb2378989229eeac99fadb0c37bf` then moved flat ownership and the
  canonical CPV1 codec into `PropertyValue` itself. The completed libcpg epic is
  pinned by pgmcp at revision `0a54d1e9307633b3a440b4154d088c4d08703d1b`;
  pgmcp cache v3 removes the duplicate arena, persists the library type
  directly, and preserves every normalized node-metadata field.

The requirement-by-requirement campaign inventory, including every production
repair, bounded recursive oracle, positive control, final commit, and fresh
parser-backed closure census, lives in the
[T5.3 stack-safety disposition ledger](stack-safe-pushdown-disposition-ledger.md).
The pgmcp-facing integration contract, dependency closure, terminal evidence,
and migration record live in the
[libcpg analysis-expansion integration ledger](../scientific-ledger/libcpg-analysis-expansion-pgmcp-integration-2026-08-25.md).
The guide explains the reusable transformation; the ledger proves where it was
applied and prevents an unclassified recursive site from disappearing into
prose.

This is runtime stack-safety guidance. It is related to, but different from,
[Architecture Decision Record 006 (ADR-006)](../decisions/006-adjacent-tagging-recursive-serde.md),
which addresses a compile-time serde monomorphization explosion. A recursive
type may need both repairs independently.

## 1. Vocabulary

| Term | Definition |
|---|---|
| **Native call stack** | The bounded, per-thread memory region in which Rust function calls normally place return addresses, saved registers, and local variables. |
| **Input depth** | The maximum number of recursive child edges on a root-to-leaf path in the subject value. It is written as `d` in prose and as $`d`$ in formulae. |
| **Continuation** | The computation that must resume after a child computation returns. A native recursive call stores it implicitly in a call frame. |
| **Continuation-passing style (CPS)** | A program form in which a function receives its continuation explicitly rather than returning to an implicit caller. |
| **Defunctionalization** | The Reynolds transformation that replaces a finite family of continuation functions with a first-order tagged data type plus one apply operation. |
| **Pushdown automaton (PDA)** | In this note, a finite control loop plus an explicit heap-backed stack of typed work items. The stack may carry Rust references, values, cursors, counts, or snapshots. |
| **Frame, task, job, operation, obligation** | Project-specific names for one tagged work-stack item. A `Visit` frame descends; a `Build`, `Resume`, or `Retry` frame represents pending continuation work. |
| **Work stack** | The heap-backed last-in, first-out (LIFO) stack of frames that replaces native recursive calls. |
| **Value stack** | A heap-backed stack holding completed child results until their parent continuation consumes them. Some pre-order machines do not need one. |
| **Strongly connected component (SCC)** | A maximal set of call-graph vertices in which every vertex reaches every other. A singleton with a self-edge is cyclic. |
| **Condensation directed acyclic graph (DAG)** | The acyclic graph obtained by collapsing each SCC to one vertex. Calls between SCC machines follow this graph and therefore cannot repeat with input depth. |
| **Post-order arena** | A flat node array in which every child index precedes its parent index. Bottom-up reconstruction can therefore be iterative. |
| **Differential oracle** | A small, independent reference implementation—often the former recursive equations—whose shallow results are compared with the production machine. |
| **Anti-vacuity test** | A test demonstrating that a claimed gate would fail on the old mechanism or on a deliberate mutation, rather than merely passing without exercising the property. |
| **Lifecycle traversal** | An operation implicitly or explicitly walking owned recursive data, including `Clone`, `Debug`, equality, ordering, hashing, serialization, deserialization, and destruction. |
| **Kibibyte (KiB)** | 1,024 bytes. Fixed-small-stack gates below use a 256 KiB native thread stack. |
| **JavaScript Object Notation (JSON)** | The textual data format used by pgmcp's versioned cache envelope. “JSON-shaped” below means data arriving through that untrusted structural boundary. |

## 2. The problem is a call-graph property

A recursive-looking function is not necessarily the whole stack-risk unit.
The f1r3node and MeTTaIL families repeatedly crossed functions, traits,
wrappers, generated categories, and collection helpers before returning to the
first operation. Converting only a visible self-call left the cycle intact.

Let the production call graph be $`G=(F,E)`$, where $`F`$ is the set of
functions or generated category operations and $`E`$ contains possible calls.
If a cyclic SCC $`S \subseteq F`$ can follow one subject child per cycle, a
depth-$`d`$ input can induce $`\Theta(d)`$ native frames even when no function
directly calls itself.

Tarjan's algorithm computes SCCs in linear graph time
$`O(|F|+|E|)`$ [Tarjan 1972](https://doi.org/10.1137/0201010). In this
program, libcpg supplied that analysis:

1. build the production call graph, including generated or post-synthesis code;
2. ask libcpg for cyclic SCCs and their condensation DAG;
3. treat each cyclic SCC as one conversion boundary;
4. encode every same-SCC call as an explicit frame transition;
5. permit direct calls across SCCs only because the condensation graph is
   acyclic and therefore bounds their nesting independently of subject depth;
6. rerun libcpg after conversion and disposition every residual edge.

![libcpg-driven SCC discovery and conversion loop](diagrams/pda-scc-conversion-loop.svg)

The corresponding PlantUML source is
[`pda-scc-conversion-loop.puml`](diagrams/src/pda-scc-conversion-loop.puml).

### 2.1 Why “one machine per SCC” is the useful generalization

A machine per function is too small: it can synchronously re-enter another
function that later calls back. One machine for an entire application is too
large: unrelated types pay for each other's frame variants, compiler
intermediate representation, and match dispatch.

The SCC is the minimal call-graph region closed under unbounded re-entry.
This was concrete in `mettail-rust`: an `Int` evaluator called a `Bool`
evaluator, which called an `Int` evaluator again. The generated repair used one
typed machine for that native-category SCC. Same-SCC edges became
`VisitInt`/`VisitBool` frames; calls across the condensation DAG remained
ordinary calls.

The graph must reflect the program that runs:

- analyze generated output after auto-injection and macro synthesis;
- include trait-dispatch edges that the extractor can resolve;
- disambiguate overloads and imported same-named functions;
- retain bounded recursive specifications only under test-only paths;
- make the analyzer itself iterative so a deep call graph cannot overflow it.

This is a discovery-and-closure loop, not a one-time report. A zero result is
credible only when positive controls prove that the extraction still detects a
known recursive fixture.

## 3. The mechanical transformation

Reynolds introduced defunctionalization as a way to replace higher-order
continuations with first-order data
[Reynolds 1972](https://doi.org/10.1145/800194.805852). Danvy and Nielsen
developed its practical correspondence and proof techniques
[Danvy and Nielsen 2001](https://doi.org/10.7146/brics.v8i23.21684). Ager,
Biernacki, Danvy, and Midtgaard showed how CPS plus defunctionalization derives
abstract machines from evaluators
[Ager et al. 2003](https://doi.org/10.1145/888251.888254).

The Rust transformation is the same:

1. identify every place a recursive function must resume after a child;
2. name that continuation and list its captured values;
3. make one enum variant holding those values;
4. replace the child call with pushes onto an explicit work stack;
5. replace function return with a value-stack push or direct output effect;
6. run one loop until the root result is the only result left.

A useful abstract frame grammar is:

```text
Frame ::=
    Visit(node)
  | Build(tag, arity, captured_fields)
  | Resume(node, cursor)
  | Repeat(kind, remaining)
  | Emit(token)
  | Retry(snapshot, alternative)
```

Each alternative exists because a real recursive continuation needs different
state. Do not add a frame variant merely because a source function existed.
Record exactly what the resumption needs and no more.

![work stack, typed values, effects, and failure teardown](diagrams/pda-machine-architecture.svg)

The corresponding PlantUML source is
[`pda-machine-architecture.puml`](diagrams/src/pda-machine-architecture.puml).

### 3.1 Literate algorithm: convert a cyclic call family

**Purpose.** Preserve the recursive equations while moving pending calls to the
heap.

```text
CONVERT-SCC(program, cyclic_component):
    derive every call edge after source synthesis
    for each function in cyclic_component:
        for each child call:
            if the callee is in cyclic_component:
                replace the call with a typed Visit frame
                replace the remaining parent computation with a typed continuation
            else:
                retain a direct call across the acyclic condensation graph
    reject any source shape the frame classifier cannot represent
    emit one driver loop and typed value alternatives for the component
    rerun libcpg and require no production call cycle in the converted region
```

The rejection rule matters. A silent fallback to recursive code turns the next
grammar or schema extension into a stack-safety regression.

### 3.2 A complete Rust example

The following valid Rust function clones an arbitrary-depth tree without
recursing. `Build` is the defunctionalized continuation of the recursive
`Branch` arm.

```rust
enum Tree<T> {
    Leaf(T),
    Branch(Vec<Tree<T>>),
}

enum Task<'a, T> {
    Visit(&'a Tree<T>),
    Build(usize),
}

fn clone_tree<T: Clone>(root: &Tree<T>) -> Tree<T> {
    let mut work = vec![Task::Visit(root)];
    let mut values = Vec::new();

    while let Some(task) = work.pop() {
        match task {
            Task::Visit(Tree::Leaf(value)) => {
                values.push(Tree::Leaf(value.clone()));
            }
            Task::Visit(Tree::Branch(children)) => {
                work.push(Task::Build(children.len()));
                for child in children.iter().rev() {
                    work.push(Task::Visit(child));
                }
            }
            Task::Build(child_count) => {
                let first = values
                    .len()
                    .checked_sub(child_count)
                    .expect("clone machine completed too few children");
                let children = values.split_off(first);
                values.push(Tree::Branch(children));
            }
        }
    }

    assert_eq!(values.len(), 1, "clone machine must produce one root");
    values.pop().expect("clone machine produced no root")
}
```

Children are pushed in reverse source order because a LIFO stack pops the last
push first. `split_off` preserves the completed sibling order.

## 4. Machine invariants

Stack safety alone does not establish semantic equivalence. The implementation
must also prove balance, order, progress, error behavior, and resource bounds.

### 4.1 One scheduled child, one typed result

Every `Visit` region has a net result count of one:

- a leaf immediately pushes one value;
- a branch schedules children and one matching continuation;
- a continuation pops exactly its declared arity and pushes exactly one value.

For a loop-head configuration, define:

- $`V`$: current value-stack length;
- $`D`$: number of pending descent frames;
- $`C`$: number of pending continuation frames;
- $`A`$: sum of the arities promised by those continuations.

The shared f1r3node driver checks the conservation law:

```math
V + D + C - A = 1
```

Initially, one root descent gives the right-hand side. A descent replaces one
promised result with a region whose net result is one. A continuation of arity
$`a`$ removes itself, removes $`a`$ values, and adds one result, preserving the
equation. At normal termination, $`D=C=A=0`$, so $`V=1`$.

This catches mismatched frame arity and lost results. It does **not** prove
termination.

### 4.2 Progress is a separate obligation

A `Resume` or retry transition can conserve the balance equation forever while
revisiting the same state. Every such transition needs a ranking argument:

- a schema cursor strictly advances;
- a counted repeat strictly decrements;
- a parser consumes input or moves to a strictly later alternative;
- a matcher removes a candidate, advances a zipper, or restores and tries a
  different branch;
- a graph work item permanently changes vertex color or advances its next-edge
  cursor.

Debug bounds can detect a violated contract, but a production depth ceiling is
not the proof. The state transition itself must make progress.

### 4.3 Order is part of semantics

Reverse pushes preserve left-to-right visits, but that is only the first order
constraint. Conversions must also preserve:

- short-circuit position for Boolean operations and equality;
- the first error and its source location;
- stable sorting when distinct values compare equal;
- map, set, and bag canonicalization rules;
- byte order and variant indices in codecs;
- retry order and snapshot restoration in matchers;
- metering or accounting event order.

The differential oracle must compare the observable appropriate to the
operation: values, bytes, errors, hashes, ordering, bindings, output text, or
accounting traces.

### 4.4 Failure teardown must also be stack-safe

A successful machine can still overflow while dropping a partially built deep
value after malformed input or early exit. Owned machines therefore need one
of these dispositions:

- keep partial values in a representation with iterative destruction;
- drain them into an existing explicit teardown worklist;
- detach owned children before enqueueing them, replacing the fields with
  cheap leaves;
- avoid materializing a recursive partial value at all.

This is why f1r3node's bincode decoder funnels partial `Par` values into
`dismantle_all`, and why generated lifecycle machines treat destruction as a
separate owned traversal rather than assuming the borrowing driver covers it.

## 5. Reusable machine shapes

The two repositories contain many instances beyond bincode. Their common
shapes are:

| Recursive operation | Minimal explicit state | Important obligation |
|---|---|---|
| Pre-order walk, encoder, dependency collection | work stack; direct accumulator or output sink | push siblings in reverse; emit bounded scalar fields inline |
| Bottom-up fold, clone, rewrite, normalization | work stack plus typed value stack(s) | continuation arity and sibling order |
| Equality, ordering, or guarded predicate | pair stack, sometimes no value stack | preserve earliest short circuit |
| `Debug`, `Display`, pretty printing, token rendering | tasks for nodes and literal punctuation | reproduce exact whitespace, separators, and alternate-format behavior |
| Evaluator across mutually recursive native categories | one typed work/value alphabet per SCC | same-SCC calls must never re-enter the host stack |
| Parser or interleaved codec | `Resume` frames carrying cursor/state | bytes or tokens between children require suspension and resumption |
| Counted sequence or map | one repeat frame with remaining count | never push one frame per hostile declared element |
| Matcher with disjunction or backtracking | retry frames plus binding/cursor snapshots | failed alternatives restore exactly the state they inherited |
| Owned `Drop` or failure cleanup | owned work stack; no reconstruction | detach each child once; handle re-entrancy and thread shutdown |
| Tarjan/depth-first graph analysis | vertex frames with next-edge cursor | analyzer stack usage must not depend on graph depth |
| Flat post-order cache arena | write-side work/value stacks; read-side forward fold | validate topology before consuming child indices |

### 5.1 Generated traversal families

`mettail-rust` generalizes lifecycle operations at the schema and generator
layer. Generated machines cover recursive `Clone`, `Debug`, `Display`,
equality, ordering, hashing, serialization, parsing, substitution,
normalization, evaluation, and destruction. The essential design rules are:

- derive dependency edges after grammar transformations;
- generate a heterogeneous frame/value alphabet for each cyclic category SCC;
- emit same-SCC child calls as typed visits;
- make an unclassifiable rule a labelled generation error;
- keep recursive reference equations in test support, not as production
  fallback paths;
- census implicit compiler-generated lifecycle recursion as well as explicit
  function calls.

The last rule is easy to miss. A call-graph census cannot see recursive derived
`Clone`, `Debug`, `Hash`, serde, prost, or implicit `Drop`. The ownership graph
must be analyzed per operation because `Arc::clone` does not traverse its
referent, while destruction of the final `Arc` owner does.

### 5.2 Evaluators, normalizers, and structural rewrites

These are generally post-order machines with multiple typed value stacks.
Continuations record:

- the constructor to rebuild;
- the exact count and type of completed children;
- non-recursive fields borrowed or moved from the parent;
- environment or binder state that must be restored;
- the source-order point at which errors or side effects occur.

For lexical scopes, save the previous binding and restore that exact value when
the continuation completes. For a rewrite that stops after the first match,
pending siblings must retain the old short-circuit semantics.

### 5.3 Parsers, matchers, and retry machines

A parser continuation records the rest of a production. A matcher continuation
may additionally record bindings, collection cursors, candidate identities,
and the next alternative. Two lessons recur:

1. preserve *position identity*, not only structural equality, when duplicate
   collection members exist;
2. snapshots belong to retry frames, so a failed alternative cannot leak
   bindings or cursor motion into the next one.

This family demonstrates why a generalized runtime should provide typed frame
storage and loop mechanics without prescribing one universal state payload.

### 5.4 Bincode and other schema-driven codecs

Bincode is one worked instance, not the definition of the technique. Its
special difficulty is that the legacy wire format is not self-describing:
decoding needs the schema and must interleave reads with child reconstruction.
A serde visitor cannot generally suspend a partially completed visitor and
resume it later, so stack-safe decoding uses an explicit schema program.

The f1r3node implementation separates:

- fixed-format primitive reads and writes;
- generated per-node schema programs and variant tables;
- an encoder obligation stack;
- a decoder operation stack plus per-type value stacks;
- domain error policy, trailing-byte policy, and teardown.

Bounded fields are emitted in generated monomorphic code. The generic loop
suspends only at recursive descent. Counted repeats re-push one cursor and one
child rather than materializing the declared count, so a malicious huge length
uses constant worklist memory until bounded input validation rejects it.

The compatibility obligation is stronger than round-trip:

- the encoder must match the established bytes exactly;
- the decoder must accept and reject the same byte language;
- variant indices, sibling order, trailing-byte behavior, and error classes are
  observable;
- allocation must be bounded before trusting a length prefix;
- malformed-input cleanup must remain stack-safe.

### 5.5 Owned lifecycles

Borrowing and ownership machines should remain separate unless their ownership
contract is identical. A borrowed `Visit(&Node)` frame is cheap and cannot
accidentally clone the input. A destructive traversal must move children out
before the parent is released.

Thread-local stack pooling is an optimization, not the semantic core. When it
is used:

- take the pooled vector at entry and return it empty;
- use a fresh vector on re-entry;
- make thread-local destruction failure fall back safely;
- cap retained high-water capacity so one hostile input is not pinned for the
  thread's lifetime.

## 6. The libcpg property arena and pgmcp cache boundary

`PropertyValue` has one logically recursive constructor, `List`. Commit
`45d5994` first flattened that recursion only inside pgmcp's cache adapter. That
interim `CachedPropertyValue` proved the node-arena shape and removed recursive
Serde from one boundary, but it left libcpg's owned value recursive: clone,
equality, debug formatting, and destruction could still overflow. It also
created two validators and two physical representations for one semantic type.

Libcpg revision `1132111de532eb2378989229eeac99fadb0c37bf` addresses the root
cause. `PropertyValue` now owns a postorder node tape $`N`$ and an ordered edge
tape $`E`$. Every child edge $`(p,c)`$ satisfies $`c < p`$; list ranges
partition $`E`$ in node order; every non-root node has exactly one parent; the
non-null root is the last node; and the standalone null is the unique empty
arena. The canonical **CPV1** format serializes those tapes using a closed tag
alphabet and exact floating-point bits.

The current pgmcp cache has one representation at each layer:

```text
WRITE-CACHE(graph):
    validate each libcpg PropertyValue under its typed limits
    copy every normalized node-metadata field into the cache-v3 envelope
    sort each present property map by its canonical PropertyKey ordering
    serialize the cache-v3 envelope as canonical JSON
    let PropertyValue's Serde implementation embed canonical CPV1 bytes
    prefix the payload with "PGMCP-CPG\0" and version byte 3

READ-CACHE(blob):
    reject an unknown envelope prefix or an oversized blob
    deserialize JSON; each PropertyValue first decodes and validates CPV1
    validate graph ids, roots, edge endpoints, child links, and property limits
    allocate a property map only when the canonical property sequence is nonempty
    restore name, ownership, allocation, message, and lock metadata exactly
    reconstruct the graph only through libcpg's explicit-id APIs
```

This two-level versioning has distinct jobs. Cache envelope v3 declares the
shape owned by pgmcp. CPV1 declares the recursive metadata representation owned
by libcpg. The builder signature contains
`cache-wire-v3+property-cpv1+normalized-node-metadata`; an older row therefore
misses and rebuilds instead of attempting a recursive or metadata-losing
compatibility fallback. Empty property sequences remain libcpg's canonical
unallocated `None`, rather than becoming empty heap maps. Corrupt tags, UTF-8,
booleans, references, parent counts, range partitions, resource counts,
non-canonical property ordering, duplicate property keys, or trailing bytes
fail as typed errors before graph reconstruction.

Use a flat arena when the serialized domain is a tree or directed acyclic graph
and random access is useful. Use the generic streaming/schema machine when wire
compatibility, interleaved fields, or non-materializing reads dominate. Do not
extract either into a generic crate merely to share a `while let` driver: the
first sound extraction boundary is a second unrelated production type that can
reuse the node/edge-tape invariants without importing libcpg or weakening its
typed limits and wire policy.

## 7. Generalization and extraction boundary

There is reusable library material here, but a single type-erased “universal
PDA” would erase the static distinctions that make these machines efficient
and reviewable. A useful externalization should be layered.

| Layer | Extract? | Contents |
|---|---|---|
| Typed driver core | Yes, when two production consumers share its exact contracts | `Visit`/continuation loop, bring-your-own stacks, terminal cardinality checks, optional early exit and tail resume |
| Invariant checker | Yes | region balance, arity accounting, debug progress budget, empty-on-return pool contract |
| Schema intermediate representation | Yes for generated codecs/traversals | scalar field actions, recursive descents, enum/option shapes, counted repeats, build arities |
| Code generator adapters | Yes, separately from runtime | derive or build-script translation from domain schema to typed programs |
| Fixed-stack test kit | Yes | child-process/small-thread harness, depth/width slope sampling, recursive control calibration |
| Domain values and error policy | No | `Par`, `PropertyValue`, binding maps, consensus errors, cache corruption policy |
| Wire-version and validation policy | No | legacy bincode configuration, cache versioning, trailing-byte rules, allocation caps |
| Thread-local pooling | Optional host policy | capacity hints, re-entrancy handling, high-water retention caps |

The candidate architecture is:

```text
domain schema ──> generated typed program ──> generic driver
      │                     │                       │
      │                     └── static frame/value types
      └── validation and error policy              │
                                                   └── host-provided stacks
```

Extraction is justified when a proposed core can serve at least two unrelated
production consumers without domain branches, dynamic dispatch on the hot
path, or weakened invariants. Until that threshold is met, keep the mechanism
local but retain the interfaces above. For the current `PropertyValue`, the
libcpg-local validated arena remains the smaller correct design; pgmcp imports
that semantic type instead of owning a second machine.

## 8. Security and resource model

Moving control state to the heap changes the failure mode; it does not make
resources unbounded.

| Threat | Required control |
|---|---|
| Attacker-chosen nesting overflows native stack | no input-depth production call cycle; fixed-small-stack gate |
| Huge declared sequence length exhausts heap | bound before allocation; counted repeat with constant worklist state |
| Malformed input constructs a deep partial value | stack-safe error teardown |
| Retry machine loops without consuming input | explicit ranking function and progress assertion |
| Wire conversion changes consensus-visible data | byte/language/error differential against the established implementation |
| Hash iteration changes public order | ordered containers or sorted public boundaries |
| Pool retains a hostile peak allocation forever | high-water retention cap |
| A schema extension silently reintroduces recursion | generation error plus libcpg post-generation SCC gate |
| A test passes without exercising depth | anti-vacuity control and source-shape assertion |

Raising Rust's `RUST_MIN_STACK` environment variable, using `stacker`, or
adding an arbitrary semantic depth limit only moves the failure point. Those
measures can bound a deliberately bounded protocol, but they do not establish
depth-independent implementation stack usage.

## 9. Verification ladder

Correct output on a few examples does not prove stack safety. Each converted
family needs evidence at the semantic, structural, and resource layers.

![verification ladder for a converted recursive family](diagrams/pda-verification-ladder.svg)

The corresponding PlantUML source is
[`pda-verification-ladder.puml`](diagrams/src/pda-verification-ladder.puml).

### 9.1 Example-based tests

Cover every constructor and each observable boundary:

- leaves, unary, binary, optional, empty, and wide collections;
- exact left-to-right order and short-circuit position;
- duplicate collection elements and backtracking restoration;
- success, early exit, and error teardown;
- exact wire bytes, variant indices, trailing bytes, and malformed classes;
- sparse and non-contiguous identifier remapping at library boundaries.

### 9.2 Property-based tests

Generate bounded arbitrary recursive values and compare the production machine
with the independent recursive oracle:

```text
for each generated shallow subject:
    expected := recursive_reference(subject)
    actual   := production_machine(subject)
    require observe(actual) == observe(expected)
```

Select `observe` for the semantic contract: exact value, byte vector, error
class and position, ordered event trace, hash, ordering, bindings, or rendered
text. Round-trip alone is insufficient for a compatibility codec because two
new mutually compatible implementations can agree with each other while both
disagree with persisted bytes.

Useful metamorphic properties include:

- encode/decode round-trip for valid values;
- encode parity with the established implementation;
- permutation invariance only where the domain promises it;
- idempotent canonicalization;
- two identical runs and permuted graph insertion yielding identical public
  output;
- arena validation followed by reconstruction preserving exact float bits.

### 9.3 Mechanism and resource tests

The reference programs use all of these:

- run a depth-20,000 subject on a 256 KiB thread stack;
- keep the recursive oracle shallow and test-only;
- compare minimum surviving native stack across increasing depths so the
  production slope is flat;
- vary width independently from depth;
- assert work-stack high-water behavior and frame size where they are
  performance contracts;
- exercise deep malformed input and early-exit cleanup;
- inspect generated source to require typed same-SCC visits and forbid direct
  same-SCC calls;
- rerun libcpg and require no production mutual-recursion SCC;
- calibrate censuses with positive mutation fixtures.

The fixed-stack gate proves survival under one bound. The depth-axis slope
distinguishes a truly flat mechanism from a recursive implementation that
merely has smaller frames.

### 9.4 Formal proof shape

Both source programs include admission-free Rocq models of the general
transformation. The proof is continuation-parametric:

```text
running compiled(subject) before arbitrary pending_work and prior_values
equals
running pending_work after pushing recursive_fold(subject) onto prior_values
```

Parametric pending work is important because it proves compositional use inside
an enclosing machine, not only an isolated root. Separate lifecycle theorems
show that iterative teardown emits exactly one enter and one exit event per
owned node.

## 10. Review checklist

Before accepting a conversion:

1. Was the cyclic unit derived from libcpg's SCC analysis rather than guessed?
2. Does the analyzed graph include generated and auto-injected code?
3. Does every same-SCC edge become an explicit typed transition?
4. Is every unclassifiable source shape rejected?
5. Are child order, short circuit, errors, metering, and wire bytes preserved?
6. Are continuation arities checked and is the terminal result count exactly
   one?
7. Does every resume/retry transition have a strict progress argument?
8. Are hostile counts bounded before allocation?
9. Are error and destructor paths stack-safe?
10. Do example, property, malformed, depth, width, and anti-vacuity gates cover
    the actual mechanism?
11. Does a post-conversion libcpg run report no production mutual recursion in
    the converted region?
12. Does the selected abstraction remain typed and monomorphic on hot paths?

## 11. Campaign disposition

The [T5.3 stack-safety disposition ledger](stack-safe-pushdown-disposition-ledger.md)
maps the reference patterns above onto each libcpg and pgmcp boundary. Its
production rows cover tree-sitter construction, property and expression
ownership, effect and interval evaluation, VF2 search, DFG reaching state,
induction traversal, CFG extraction, and pgmcp cache persistence. Its bounded
rows retain shallow recursive specifications only under `cfg(test)`, with the
generator bound and corresponding deep production gate stated explicitly.

![Every recursive site is classified and proved before the closure census can succeed.](diagrams/pda-disposition-ledger.svg)

The corresponding PlantUML source is
[`pda-disposition-ledger.puml`](diagrams/src/pda-disposition-ledger.puml).

## 12. Source map

These anchors are the fastest route for a later session to recover the concrete
implementations.

### 12.1 `f1r3node-rust-mettail` at `dcc4600d`

- `models/src/rust/rholang/drive.rs`: shared borrowed traversal driver, balance
  invariants, early exit, tail resume, and pooled-stack contract;
- `models/src/rust/rholang/bincode_encoder.rs` and
  `bincode_decoder.rs`: resumable schema-driven codec machines;
- `models/codegen/schema.rs`: generated traversal and codec programs;
- `models/src/rust/rholang/par_children.rs`: owned iterative teardown;
- `rholang/src/rust/interpreter/substitute_drive.rs`: whole-SCC substitution;
- `rho-pure-eval/src/eval.rs` and
  `rholang/src/rust/interpreter/reduce.rs`: explicit evaluator continuations;
- `rholang/src/rust/interpreter/pretty_printer.rs`: exact ordered rendering;
- `rholang/src/rust/interpreter/matcher/spatial_matcher_pda.rs`: retries,
  snapshots, and collection matching;
- `rholang/tests/stack_depth_gate.rs`: depth, width, slope, teardown, and
  generated-driver gates;
- `formal/rocq/stack_safe_pda/theories/StackSafePDA.v`: generic
  compile/run/fold equivalence.

### 12.2 `mettail-rust` at `1d2d8ce`

- `macros/src/gen/term_ops/`: generated iterative clone, comparison, hash,
  destruction, substitution, normalization, and matching families;
- `macros/src/gen/runtime/wpda_codegen/`: generated parser pushdown programs;
- `prattail/src/any_algebra/lifecycle.rs`: one machine across mutually recursive
  carriers and wrapper types;
- `ast/src/language/lifecycle.rs`: explicit lifecycle and rendering machines;
- `runtime/src/formula_pda.rs`: memoized bottom-up formula analysis;
- `languages/tests/evaluator_cross_category_stack_safety.rs`: per-SCC generated
  evaluator differential and 256 KiB/depth-20,000 gate;
- `formal/rocq/trampoline/theories/WorklistFoldEquivalence.v`: generic
  work/value-stack fold equivalence;
- `formal/rocq/trampoline/theories/LifecyclePdaEquivalence.v`: source-order
  lifecycle equivalence and exactly-once teardown.

### 12.3 pgmcp and libcpg

- libcpg `src/analysis/scc.rs`: deterministic iterative SCC decomposition and
  condensation;
- libcpg `src/graph/property_value.rs`: flat node/edge ownership, borrowed
  logical views, typed limits, CPV1, and explicit lifecycle machines;
- libcpg `docs/design/0040-flat-property-value-arena.md`: representation,
  migration, rejected alternatives, and validation contract;
- libcpg `src/builder/tree_sitter.rs`, `src/builder/dfg.rs`, and
  `src/builder/cfg.rs`: preorder, reaching-environment, and complete CFG
  continuation machines;
- libcpg `src/analysis/effects.rs`, `src/analysis/dataflow/intervals.rs`, and
  `src/analysis/induction.rs`: typed evaluator and summary machines;
- libcpg `src/pattern/vf2.rs`: explicit candidate/rollback search frames;
- pgmcp `src/cpg/cache.rs`: cache-v3 JSON envelope that persists libcpg's
  validated `PropertyValue` and normalized node metadata directly without a
  second arena or eager empty property maps;
- pgmcp `pgmcp-testing/tests/cpg_cache_wire.rs`: public cache wire and
  depth-100,000 small-stack integration coverage;
- [ADR-006](../decisions/006-adjacent-tagging-recursive-serde.md): the distinct
  compile-time recursive-serde hazard.

## 13. References

Each Digital Object Identifier (DOI) below links to the cited publication's
persistent resolver.

1. J. C. Reynolds, “Definitional Interpreters for Higher-Order Programming
   Languages,” *Proceedings of the Association for Computing Machinery (ACM)
   Annual Conference*, pp. 717–740, 1972.
   [DOI 10.1145/800194.805852](https://doi.org/10.1145/800194.805852).
2. O. Danvy and L. R. Nielsen, “Defunctionalization at Work,” *Basic Research
   in Computer Science (BRICS) Report Series*, vol. 8, no. 23, 2001.
   [DOI 10.7146/brics.v8i23.21684](https://doi.org/10.7146/brics.v8i23.21684).
3. M. S. Ager, D. Biernacki, O. Danvy, and J. Midtgaard, “A Functional
   Correspondence between Evaluators and Abstract Machines,” *Principles and
   Practice of Declarative Programming (PPDP) 2003*, pp. 8–19.
   [DOI 10.1145/888251.888254](https://doi.org/10.1145/888251.888254).
4. R. Tarjan, “Depth-First Search and Linear Graph Algorithms,” *Society for
   Industrial and Applied Mathematics (SIAM) Journal on Computing*, vol. 1,
   no. 2, pp. 146–160, 1972.
   [DOI 10.1137/0201010](https://doi.org/10.1137/0201010).
