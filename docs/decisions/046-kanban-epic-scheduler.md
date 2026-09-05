# ADR-046: Formally governed Kanban epic scheduler

- Status: accepted and implemented
- Date: 2026-09-02
- Epic: `epic-fibonacci-milestone-scheduler-pi-parity`
- Formal ledger: [Kanban planner and scheduler traceability](../formal/kanban-scheduler-traceability.md)

## Context

Agents need one durable system for planning, executing, and explaining an epic.
The existing tracker provided hierarchical work items and a strong completion
trust boundary, but it did not provide calibrated estimates, delivery
milestones, dynamic execution order, or a quarantine for attractive tangents.
It was therefore possible for an agent to choose work informally, change scope
without explicit review, and leave the next agent with an ambiguous plan.

This is flow management rather than sprint management. The agent planning an
epic acts as its **Kanban flow manager and planning facilitator**: it makes the
work and policies explicit, checks decomposition and dependencies, maintains
WIP, and asks the scheduler for order. It does not invent a Scrum sprint,
velocity commitment, or timebox.

## Decision

PostgreSQL is the authoritative task and schedule store. The work-item tracker
owns intent, hierarchy, estimates, dependencies, milestones, claims, progress,
scope decisions, and evidence. A sibling scheduler API owns immutable planning
revisions and ordering. Agents must use both APIs; a scheduler revision is an
authorization input to an epic claim, not merely a suggestion.

![Formally governed Kanban epic flow](diagrams/adr-046-kanban-flow.svg)

The editable diagram source is
[`adr-046-kanban-flow.puml`](diagrams/adr-046-kanban-flow.puml).

### Estimates and decomposition

The closed estimate vocabulary is `0, 1, 2, 3, 5, 8, 13, 21, 34, 55, 89`.
Zero means **unknown/unweighted**, never zero duration. Existing work is reset
to zero by migration v86 and its old value is recorded at estimate revision
zero. The reset is atomic, audited, and idempotent.

A creator may initially record a Fibonacci estimate above one because
uncertainty is information. Before execution, that same creator is responsible
for decomposing the item, where possible, until every executable leaf is weight
one. A genuinely indivisible heavy leaf requires a written
`indivisible_reason`; otherwise the eligibility and scheduler chokepoints reject
it. Parent estimates are planning envelopes and are not added to descendant
work, so rollups never double count. Unweighted leaves receive the empirical
weight-one prior rather than disappearing from the calculation.

`work_item_effort_record` appends active seconds and spawned-child counts. The
duration prior is the median observed active time of completed weight-one
leaves, with a one-hour cold start. Cumulative evidence rounds upward to the
next Fibonacci value and estimates never decrease automatically. Values beyond
89 are reported as overflow. An increase makes further decomposition and a new
schedule revision mandatory.

### Milestones and priority

A milestone is a first-class work-item kind within exactly one epic. Tasks may
set a milestone directly or inherit one through their ancestors. Milestone
assignment and reparenting are reference-monitored so an agent cannot move work
across an epic boundary.

Scheduling partitions work in this order:

1. earliest milestone rank, where higher milestone priority creates the earlier
   rank;
2. highest task priority in that milestone;
3. the selected scheduling policy as a tie-break;
4. stable public ID for deterministic output.

Precedence is stronger than a delivery partition: if an early milestone needs a
later-ranked prerequisite, the prerequisite is admitted so the plan cannot
deadlock. Unmilestoned work follows all explicit milestones. This objective may
increase total epic completion time to make the first usable product milestone
available sooner; that is an intentional lexicographic product decision.

### Objective and optimality evidence

The current execution model is one agent executing one non-preemptive leaf at a
time over a dependency DAG. For leaf `i`, the projection estimates

`p_i = empirical_unit_seconds × effective_weight × remaining_fraction × risk_multiplier`.

For an order, the objective tuple is lexicographic:

1. completion time of each milestone rank;
2. `Σ (priority_i + 1) × completion_time_i`;
3. integrated uncertainty exposure;
4. epic makespan.

This is more precise than calling the policy “shortest remaining time.” Pure
shortest-processing-time minimizes mean flow time only in a much simpler model;
priority and precedence change the problem. Up to nine executable leaves, pgmcp
enumerates every admissible topological order and certifies the optimum for the
stated tuple. Larger DAGs use a deterministic ready-list heuristic. Every
heuristic result includes a valid relaxation lower bound and a nonnegative
reported gap; it never claims optimality. The weighted-flow bound uses Smith's
weighted-shortest-processing-time order after removing dependencies and
delivery partitions. Remaining-time scheduling under online uncertainty is an
active research problem, reinforcing the need to state the model and replan as
evidence changes ([Jäger 2023](https://arxiv.org/abs/2307.07739)).

The caller can choose `milestone_priority`, `shortest_remaining`,
`critical_path`, `risk_adjusted_shortest`, or `manual`. All retain the milestone and
priority partitions; the policy changes the principled tie-break within the
current eligible partition. Governed restructuring, board position, cross-epic
dependencies, and authoritative transfer approval are specified by ADR-047.

### Dynamic replanning and sticky flow

Every work-item, dependency, relation, or effort mutation that can change the
projection increments the containing epic's `schedule_version` in the same
PostgreSQL transaction. A persisted revision stores that input version and
content digest. PostgreSQL row locking serializes a claim against the epic
version, and the claim succeeds only for the first executable task in a
matching fresh revision. An **executable status** is `pending`, `confirmed`,
`ready`, or `in_progress`; the last case permits an incumbent to renew or an
unclaimed/expired item to resume. Scope, decomposition, dependency, ownership,
per-agent work-in-progress (WIP), and revision freshness remain independent
guards. Explicitly `blocked` and `triage` leaves are excluded before optimizer
evaluation and retained in the revision's structured `blocked_tasks` list, so
an unavailable high-priority head cannot starve later executable work or
distort the objective. PostgreSQL documents that row-level locks block
conflicting writers until transaction end, which is the consistency primitive
used here
([PostgreSQL explicit locking](https://www.postgresql.org/docs/current/explicit-locking.html)).

Default WIP is one executable leaf per agent. While working, the agent may
investigate and create approved in-scope dependency tasks. Creation alone never
displaces the incumbent. The agent continues until completion unless:

- the incumbent is blocked and checkpointed; or
- the incumbent is checkpointed and replanning shows an objective improvement
  above the configurable material-benefit threshold (15% by default).

In either case the agent records the new information, calls `scheduler_plan`,
and follows the returned preemption decision. A stale revision cannot authorize
a claim. This makes discovery cheap while preventing token-burning task
thrashing.

### Scope control

An investigation inside the approved outcome is normal task work. A dependency
needed to achieve that outcome may be created in scope and will invalidate the
schedule. `work_item_create` fails closed inside an epic unless the caller
records `scope_classification=planned|dependency|decomposition` plus an audit
rationale. Work that changes the accepted outcome, adds optional product scope,
or pursues an attractive tangent must be submitted through
`scope_change_propose` with rationale and schedule/token/risk impact. The new
task is stored with `scope_state=proposed` and is excluded from claims,
schedules, rollups, and completion evidence. Only `scope_change_review`, with
an explicit `user_authorized=true` agent attestation, can approve or reject it.
Cross-epic reparenting is also rejected, closing a hierarchy-based bypass.

### Completion commits

Project-scoped actionable leaves require one primary completion commit by
default; callers can explicitly opt out for work where a commit is nonsensical.
Supporting commits are unlimited, but a commit can be the primary boundary for
at most one leaf. An agent cannot move a required leaf to `claimed_done` without
that boundary. Commits remain agent-grade evidence and can never self-verify a
task; the existing CI/gatekeeper boundary remains intact.

The commit boundary improves effort attribution and reviewability, but commit
count is not treated as duration. Calibration uses active-time observations,
spawned work, estimate revisions, and completion boundaries together. Agents
should not distort coherent changes merely to manufacture one commit per task.

### Query and command surfaces

The sibling scheduler MCP/CLI surface is:

- `scheduler_plan`: project an epic, choose a policy, apply sticky-WIP rules,
  and optionally persist a revision;
- `scheduler_revision_list`: return immutable planned execution orders;
- `work_item_effort_record`: append telemetry, monotonically re-estimate, and
  signal decomposition/rescheduling;
- `scope_change_propose` / `scope_change_review`: quarantine and review scope;
- `work_item_tree_render`: return a filterable JSON tree or subtree.

Tree nodes include stable internal and public task IDs, ancestry path, direct
children, epic and effective milestone, kind/status/scope, short description,
reported and verified completion percentages, weight, priority, creating,
assigned, and actively working agents, completion-commit policy, and
decomposition warnings. Filters support agent, project, task/subtree,
milestone, kind, status, completion visibility, depth, and row limits. Matching
nodes retain only the ancestors needed to interpret them; long bodies are
looked up separately by ID.

All MCP tools are callable from the existing generic CLI dispatcher, for
example:

```bash
pgmcp tool scheduler_plan epic_public_id=my-epic agent_id=pi-agent --json
pgmcp tool work_item_tree_render root_public_id=my-epic agent_id=pi-agent --json
pgmcp tool scheduler_revision_list epic_public_id=my-epic --json
```

### Claude, Codex, and Pi parity

Pi is a first-class client, not a generic fallback. Built-in profiles for
`pi`, `pi-agent`, and `pi-mcp-pgmcp` expose the complete tool surface and the
same Kanban scheduler instructions as Codex. The daemon can autostart a Pi A2A
adapter on port 3203. Because `pi` is also the name of unrelated executables,
the adapter accepts an explicit absolute path, canonicalizes it, and requires
the coding agent's provider/model/session/tool/extension CLI signature before
binding. Its leaf disables tools, extensions, skills, prompt templates, themes,
context files, project trust, and session persistence. Interactive Pi uses the
separate MCP extension; an A2A leaf therefore cannot recursively re-enter
pgmcp. `~/.pi/agent` is a synthetic `pi` project, but uses a
strict allowlist: session JSONL plus prompt/skill text. The Pi parser retains
visible user/assistant text and bounded nonsensitive tool I/O while dropping
reasoning, metadata, cache/state, credentials, encrypted data, and oversized
output.

The executable fingerprint and isolation flags track Pi's documented CLI
surface; Pi also documents that MCP is extension-provided rather than a core
feature ([Pi coding-agent README](https://github.com/earendil-works/pi/blob/main/packages/coding-agent/README.md)).

### PostgreSQL and Valkey

PostgreSQL is sufficient and preferable for the authoritative implementation:
the scheduler needs recursive hierarchy queries, relational constraints,
immutable audit rows, transactional mutation/version updates, and row locks.
Introducing a second authority would make stale scheduling and scope decisions
harder to reason about.

Valkey may be added later only as a disposable, revision-keyed projection cache
or event fan-out layer. Cache keys must include `epic_id`, `input_version`, and
policy; consumers must recheck PostgreSQL before claiming; cache loss must affect
latency only. This boundary follows Valkey's own documentation: persistence has
different durability tradeoffs ([Valkey persistence](https://valkey.io/topics/persistence/))
and replication is asynchronous by default, so acknowledged writes can still
be lost during failover ([Valkey replication](https://valkey.io/topics/replication/)).
Those are acceptable cache semantics, not authoritative scope or claim
semantics.

## Verification

The implementation was preceded by two TLA+ state machines and an axiom-free
Rocq development. Their exhaustive invariant ledger was translated into Rust
property tests before production changes. The ledger maps each invariant to its
formal evidence, property/conformance test, and production chokepoint. The
repository gate runs the formal model checkers, unit/property/integration tests,
formatting, clippy, and structural checks via `./scripts/verify.sh`.

## Consequences

- Agents receive an unambiguous next action and cannot execute quarantined,
  undecomposed, stale, or cross-scope work through normal APIs.
- Milestone-first delivery can intentionally trade final makespan for an earlier
  usable release.
- Small schedules carry exact certificates; large schedules expose uncertainty
  and a bound instead of overstating optimality.
- Replanning is safe and expected when dependencies, progress, or evidence
  change, while sticky WIP prevents gratuitous switching.
- PostgreSQL remains the single recoverable audit trail. Valkey remains an
  optional performance optimization with no correctness role.
