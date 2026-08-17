----------------------------- MODULE CircularDependenciesScope -----------------------------
(***************************************************************************)
(* `circular_dependencies` request boundary.                              *)
(*                                                                         *)
(* The tool resolves one project display name, loads project-local import  *)
(* edges, and delegates deterministic bounded simple-cycle enumeration to  *)
(* libcpg. The safety obligations are:                                     *)
(*   - non-unique project names fail closed;                               *)
(*   - signed length and count limits are clamped before search;           *)
(*   - self-imports are length-one simple cycles;                          *)
(*   - retained cycles are the canonical bounded prefix;                   *)
(*   - count truncation exposes exactly the first omitted cycle;           *)
(*   - every reported cycle is project-local and edge-closed.              *)
(***************************************************************************)

EXTENDS Integers, Sequences, FiniteSets

Projects ==
    { [id |-> 1, name |-> "unique"],
      [id |-> 2, name |-> "duplicate"],
      [id |-> 3, name |-> "duplicate"] }

Files ==
    { [id |-> 10, project_id |-> 1, path |-> "unique/core/a.rs"],
      [id |-> 20, project_id |-> 1, path |-> "unique/core/b.rs"],
      [id |-> 30, project_id |-> 1, path |-> "unique/core/c.rs"],
      [id |-> 40, project_id |-> 1, path |-> "unique/api.rs"],
      [id |-> 50, project_id |-> 1, path |-> "unique/util.rs"],
      [id |-> 60, project_id |-> 2, path |-> "dup-left/lib.rs"],
      [id |-> 70, project_id |-> 3, path |-> "dup-right/lib.rs"] }

Edges ==
    { [project_id |-> 1, source |-> 10, target |-> 10, edge_type |-> "import"],
      [project_id |-> 1, source |-> 10, target |-> 20, edge_type |-> "import"],
      [project_id |-> 1, source |-> 20, target |-> 30, edge_type |-> "import"],
      [project_id |-> 1, source |-> 30, target |-> 10, edge_type |-> "import"],
      [project_id |-> 1, source |-> 40, target |-> 50, edge_type |-> "import"],
      [project_id |-> 1, source |-> 50, target |-> 40, edge_type |-> "import"],
      [project_id |-> 1, source |-> 10, target |-> 40, edge_type |-> "import"],
      [project_id |-> 2, source |-> 60, target |-> 60, edge_type |-> "import"],
      [project_id |-> 3, source |-> 70, target |-> 70, edge_type |-> "import"] }

CycleUniverse ==
    { <<10>>,
      <<60>>,
      <<40, 50>>,
      <<10, 20>>,
      <<10, 40>>,
      <<60, 70>>,
      <<10, 20, 30>> }

(***************************************************************************)
(* Canonical order is length first and then stable file identity. The      *)
(* sequence includes deliberately invalid and cross-project candidates;     *)
(* CandidateCycles filters those before applying the count cap.             *)
(***************************************************************************)
CycleOrder ==
    << <<10>>,
       <<60>>,
       <<10, 20>>,
       <<10, 40>>,
       <<40, 50>>,
       <<60, 70>>,
       <<10, 20, 30>> >>

Requests ==
    { [id |-> 1, project |-> "unique", max_cycle_length |-> -10, max_cycles |-> 100],
      [id |-> 2, project |-> "unique", max_cycle_length |-> 0, max_cycles |-> 100],
      [id |-> 3, project |-> "unique", max_cycle_length |-> 2, max_cycles |-> 100],
      [id |-> 4, project |-> "unique", max_cycle_length |-> 3, max_cycles |-> 100],
      [id |-> 5, project |-> "unique", max_cycle_length |-> 500, max_cycles |-> 500000],
      [id |-> 6, project |-> "unique", max_cycle_length |-> 32, max_cycles |-> 0],
      [id |-> 7, project |-> "unique", max_cycle_length |-> 32, max_cycles |-> 1],
      [id |-> 8, project |-> "unique", max_cycle_length |-> 32, max_cycles |-> -5],
      [id |-> 9, project |-> "duplicate", max_cycle_length |-> 10, max_cycles |-> 10],
      [id |-> 10, project |-> "missing", max_cycle_length |-> 10, max_cycles |-> 10] }

RequestIds == {r.id : r \in Requests}
ProjectIds == {p.id : p \in Projects}
Outcomes == {"ok", "rejected"}

Min(a, b) == IF a <= b THEN a ELSE b

ClampMaxCycleLength(max_cycle_length) ==
    IF max_cycle_length < 1 THEN 1
    ELSE IF max_cycle_length > 32 THEN 32
    ELSE max_cycle_length

ClampMaxCycles(max_cycles) ==
    IF max_cycles < 0 THEN 0
    ELSE IF max_cycles > 100000 THEN 100000
    ELSE max_cycles

Matches(project_name) == {p \in Projects : p.name = project_name}

ResolvedProjectId(r) ==
    IF Cardinality(Matches(r.project)) = 1
    THEN (CHOOSE p \in Matches(r.project) : TRUE).id
    ELSE 0

FileProject(file_id) == (CHOOSE f \in Files : f.id = file_id).project_id

EdgeExists(project_id, source, target) ==
    \E e \in Edges :
        /\ e.project_id = project_id
        /\ e.source = source
        /\ e.target = target
        /\ e.edge_type = "import"

SimpleCycle(c) ==
    /\ Len(c) >= 1
    /\ \A i, j \in 1..Len(c) : i # j => c[i] # c[j]

ClosedImportCycle(c, project_id) ==
    /\ SimpleCycle(c)
    /\ \A i \in 1..(Len(c) - 1) : EdgeExists(project_id, c[i], c[i + 1])
    /\ EdgeExists(project_id, c[Len(c)], c[1])

CycleProjectScoped(c, project_id) ==
    \A i \in 1..Len(c) : FileProject(c[i]) = project_id

CandidateCycles(project_id, max_cycle_length) ==
    SelectSeq(
        CycleOrder,
        LAMBDA c:
            /\ CycleProjectScoped(c, project_id)
            /\ ClosedImportCycle(c, project_id)
            /\ Len(c) <= max_cycle_length)

Retained(candidates, max_cycles) ==
    SubSeq(candidates, 1, Min(Len(candidates), max_cycles))

IsTruncated(candidates, max_cycles) == Len(candidates) > max_cycles

FirstDropped(candidates, max_cycles) ==
    IF IsTruncated(candidates, max_cycles)
    THEN candidates[max_cycles + 1]
    ELSE <<>>

VARIABLES req, response

vars == <<req, response>>

ResponseRecord ==
    [ request_id: RequestIds,
      outcome: Outcomes,
      resolved_project_id: ProjectIds \cup {0},
      effective_max_cycle_length: 1..32,
      effective_max_cycles: 0..100000,
      cycles: Seq(CycleUniverse),
      truncated: BOOLEAN,
      dropped_cycles: {0, 1},
      first_dropped_cycle: CycleUniverse \cup {<<>>} ]

Init ==
    /\ req \in Requests
    /\ LET max_len == ClampMaxCycleLength(req.max_cycle_length)
           max_cycles == ClampMaxCycles(req.max_cycles)
       IN IF Cardinality(Matches(req.project)) # 1 THEN
            response =
                [ request_id |-> req.id,
                  outcome |-> "rejected",
                  resolved_project_id |-> 0,
                  effective_max_cycle_length |-> max_len,
                  effective_max_cycles |-> max_cycles,
                  cycles |-> <<>>,
                  truncated |-> FALSE,
                  dropped_cycles |-> 0,
                  first_dropped_cycle |-> <<>> ]
          ELSE
            LET pid == ResolvedProjectId(req)
                candidates == CandidateCycles(pid, max_len)
                truncated == IsTruncated(candidates, max_cycles)
            IN response =
                [ request_id |-> req.id,
                  outcome |-> "ok",
                  resolved_project_id |-> pid,
                  effective_max_cycle_length |-> max_len,
                  effective_max_cycles |-> max_cycles,
                  cycles |-> Retained(candidates, max_cycles),
                  truncated |-> truncated,
                  dropped_cycles |-> IF truncated THEN 1 ELSE 0,
                  first_dropped_cycle |-> FirstDropped(candidates, max_cycles) ]

Next == UNCHANGED vars

Spec == Init /\ [][Next]_vars

----------------------------------------------------------------------------

TypeOK ==
    /\ req \in Requests
    /\ response \in ResponseRecord

NonUniqueProjectRejected ==
    Cardinality(Matches(req.project)) # 1 =>
        /\ response.outcome = "rejected"
        /\ response.cycles = <<>>
        /\ response.resolved_project_id = 0

EffectiveLimitsClamped ==
    /\ response.effective_max_cycle_length =
          ClampMaxCycleLength(req.max_cycle_length)
    /\ response.effective_max_cycles = ClampMaxCycles(req.max_cycles)

ReportedCyclesProjectScoped ==
    \A i \in 1..Len(response.cycles) :
        CycleProjectScoped(response.cycles[i], response.resolved_project_id)

ReportedCyclesWithinMax ==
    \A i \in 1..Len(response.cycles) :
        Len(response.cycles[i]) <= response.effective_max_cycle_length

ReportedCyclesAreClosedImportCycles ==
    \A i \in 1..Len(response.cycles) :
        ClosedImportCycle(response.cycles[i], response.resolved_project_id)

EnumerationEnvelopeExact ==
    response.outcome = "ok" =>
        LET candidates == CandidateCycles(
                response.resolved_project_id,
                response.effective_max_cycle_length)
            max_cycles == response.effective_max_cycles
            truncated == IsTruncated(candidates, max_cycles)
        IN /\ response.cycles = Retained(candidates, max_cycles)
           /\ response.truncated = truncated
           /\ response.dropped_cycles = IF truncated THEN 1 ELSE 0
           /\ response.first_dropped_cycle = FirstDropped(candidates, max_cycles)

NoCyclesOnRejected ==
    response.outcome = "rejected" =>
        /\ response.cycles = <<>>
        /\ ~response.truncated
        /\ response.dropped_cycles = 0
        /\ response.first_dropped_cycle = <<>>

THEOREM SpecImpliesInvariants ==
    Spec => [](
        TypeOK /\
        NonUniqueProjectRejected /\
        EffectiveLimitsClamped /\
        ReportedCyclesProjectScoped /\
        ReportedCyclesWithinMax /\
        ReportedCyclesAreClosedImportCycles /\
        EnumerationEnvelopeExact /\
        NoCyclesOnRejected)

=============================================================================
