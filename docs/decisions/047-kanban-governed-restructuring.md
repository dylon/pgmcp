# ADR-047: Governed Kanban restructuring and cross-epic coordination

- Status: accepted and implemented
- Date: 2026-09-03
- Extends: [ADR-046](046-kanban-epic-scheduler.md)

## Decision

Priority remains a coarse `0..100` urgency/importance band. Increasing it to
1000 would encourage false precision and would still not solve manual ordering.
Every work item instead has an independent, gapped `board_position` (`BIGINT`,
spacing 1024). `work_item_reorder` moves a card before or after a sibling and
transactionally rebalances a lane only when there is no integer gap. The
`manual` schedule policy honors board position inside the existing milestone
and priority bands; dependency precedence remains stronger than every display
order. Manual schedules are deterministic and feasible, not advertised as
objective-optimal.

`work_item_reparent` may restructure a subtree inside one epic. The planner is
in its planning phase until any epic descendant has a non-null `started_at`.
Planning moves require `changed_by`. Execution moves additionally require a
non-empty rationale and impact statement; moving live/claimed work requires a
checkpoint note. Validation, cycle detection, mutation, root recomputation,
position allocation, and audit insertion run in one transaction under a
PostgreSQL advisory lock. Dry-run uses the same validation and rolls back.

Moving work between epics is a different, governed operation. It is limited to
non-epic subtrees whose source and target epics share a project. The agent may
create an immutable, 24-hour proposal containing source/target versions, the
target parent, a subtree snapshot and SHA-256, rationale, impact, and any live
checkpoint. Approval locks both epic rows in stable order and revalidates the
snapshot inputs; stale, expired, and already-consumed proposals fail closed.
Approval rewrites the hierarchy once and clears milestone assignments that do
not belong to the target epic. Nested-epic transfer is rejected.

## Authoritative approval without sudo

The transfer review tool accepts only `proposal_id`. It deliberately has no
`approved`, `decision`, user-token, secret, or pre-authorized URL argument. The
generic CLI dispatcher always refuses it because that path has no protected
interactive context.

For MCP, the server sends a form-elicitation request directly to the connected
client. Before doing so it resolves the loopback socket to its owning PID,
requires an unambiguous exact IP/port socket owner, checks the live process's
effective UID against the daemon UID, canonicalizes `/proc/<pid>/exe`, hashes
the executable, and matches the declared MCP client name, path, and SHA-256
against `[tracker].trusted_approval_clients`. It then rechecks the PID start
time, effective UID, socket ownership, and executable after hashing to close
process/socket replacement races. Unsupported transports, missing session IDs,
unresolved or shared socket ownership, and mismatches all fail closed. The
immutable digest and a server-generated nonce are rendered in the prompt; the
response is bound to the proposal, client fingerprint, process incarnation,
MCP session, nonce, and expiry and is consumed once. No credential is exposed
to the model or tool transcript.

This implements the selected *trusted MCP client and trusted local OS* threat
model. It proves that a normal tool argument cannot impersonate the approval;
it does not prove a human gesture if the trusted client or same-user OS account
is compromised. A passkey/hardware confirmation would be the stronger future
option for that threat model.

The fallback is `POST /api/work_item_transfers/{id}/approve` on the existing
operator router. It requires a configured, non-empty web UI token carried in
the `Authorization: Bearer` header; loopback location and query-string tokens
never authorize this judgment. It also inherits the origin allow-list, audit
trail, and `[webui] writes_enabled` kill switch. Neither path uses `sudo`,
setuid, Linux capabilities, or privilege escalation.

Example configuration (the hash must be generated out of band and kept in the
local configuration, not supplied to an agent):

```toml
[[tracker.trusted_approval_clients]]
client_name = "codex"
executable = "/absolute/canonical/path/to/codex"
sha256 = "64-lowercase-hex-digits"
```

## Dependencies and scheduling

Ordering relations may cross epic and project boundaries. The workspace-wide
must-precede graph remains a DAG. A transaction-scoped graph lock closes the
old check/write race, and a rejected insertion returns the exact public-ID
cycle witness. Each ordering edge has a completion gate:

- `verified` (the default for new edges) is satisfied only by `verified`;
- `claimed_done` is satisfied by `claimed_done`, `verifying`, or `verified`;
- `deferred`, `cancelled`, and `rejected` never satisfy either gate.

Pre-v87 edges are backfilled to `claimed_done` for compatibility. Mutating an
external prerequisite increments the dependent epic's `schedule_version`, so a
previous revision cannot authorize a new claim. `scheduler_plan` schedules the
currently runnable internal projection and separately returns structured
`blocked_tasks`; an external blocker therefore does not make unrelated work in
the epic unschedulable.

`portfolio_plan` is a read-only portfolio projection: independent epic lanes,
cross-epic edges, ready fronts, estimated completion, critical-chain ordering,
a version vector, and capacity warnings. It is advisory and grants no claim
authority.

## Consequences

- Humans retain coarse, meaningful priority while gaining precise manual card
  order.
- Safe restructuring remains available during execution, with durable context
  for the next agent.
- Cross-epic parallelism is expressible without merging ownership boundaries.
- Agent-authored prose can request a transfer but can never be its approval.
- PostgreSQL remains the only scheduling, graph, proposal, and audit authority;
  triggers enforce hierarchy/order acyclicity and one-way proposal immutability
  even for direct SQL writers.

## Verification

`KanbanRestructuring.tla` checks global-cycle, fresh/one-use approval,
authoritative-channel, execution-justification, and live-checkpoint invariants.
`KanbanPlannerV2.v` proves the approval-channel exclusion and dependency-gate
truth table without axioms. Rust scheduler tests cover manual-order and
precedence conformance; the repository gate remains `./scripts/verify.sh`.
