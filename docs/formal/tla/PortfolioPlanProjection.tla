------------------------- MODULE PortfolioPlanProjection -------------------------
(***************************************************************************)
(* `portfolio_plan` work-item projection and project-filter boundary.      *)
(*                                                                         *)
(* The query reads `work_items` as relation `w` and left-joins `projects`  *)
(* as relation `p`. Both relations expose `id`, so an unqualified `id` is  *)
(* ambiguous even when the optional project filter is absent. The repaired *)
(* projection qualifies every work-item field with `w`. This model checks  *)
(* that qualification makes every binding unique without changing the     *)
(* output schema or order, that project filtering only changes selected    *)
(* rows, and that the operation remains deterministic and read-only.       *)
(***************************************************************************)

EXTENDS FiniteSets, Integers, Sequences

WorkItemColumns ==
    <<"id", "public_id", "parent_id", "project_id", "kind", "status",
      "title", "priority", "board_position", "schedule_version">>

WorkItemFieldSet == {WorkItemColumns[index] : index \in 1..Len(WorkItemColumns)}
ProjectColumns == {"id", "name", "path", "created_at"}
Relations == {"work_items", "projects"}

Requests ==
    { [id |-> 1, project_filter |-> "none"],
      [id |-> 2, project_filter |-> "project_a"],
      [id |-> 3, project_filter |-> "project_b"],
      [id |-> 4, project_filter |-> "missing"] }

RequestIds == {request.id : request \in Requests}
ProjectFilters == {request.project_filter : request \in Requests}

EpicIds == {101, 102, 103}

SelectedEpics(project_filter) ==
    CASE project_filter = "none" -> EpicIds
      [] project_filter = "project_a" -> {101, 102}
      [] project_filter = "project_b" -> {103}
      [] OTHER -> {}

LegacyOwners(field) ==
    {"work_items"} \cup IF field \in ProjectColumns THEN {"projects"} ELSE {}

LegacyProjection ==
    [index \in 1..Len(WorkItemColumns) |->
        [field |-> WorkItemColumns[index],
         owners |-> LegacyOwners(WorkItemColumns[index])]]

QualifiedProjection ==
    [index \in 1..Len(WorkItemColumns) |->
        [field |-> WorkItemColumns[index], owner |-> "work_items"]]

LegacyCompiles ==
    \A index \in 1..Len(WorkItemColumns) :
        Cardinality(LegacyProjection[index].owners) = 1

QualifiedCompiles ==
    \A index \in 1..Len(WorkItemColumns) :
        QualifiedProjection[index].owner = "work_items"

ResponseFor(request) ==
    [ request_id |-> request.id,
      project_filter |-> request.project_filter,
      selected_epics |-> SelectedEpics(request.project_filter),
      legacy_compiles |-> LegacyCompiles,
      qualified_compiles |-> QualifiedCompiles,
      bindings |-> QualifiedProjection,
      output_columns |-> WorkItemColumns,
      writes |-> 0,
      locks |-> 0 ]

VARIABLES request, response

vars == <<request, response>>

Init ==
    /\ request \in Requests
    /\ response = ResponseFor(request)

Next == UNCHANGED vars

Spec == Init /\ [][Next]_vars

-----------------------------------------------------------------------------

TypeOK ==
    /\ request \in Requests
    /\ response.request_id \in RequestIds
    /\ response.project_filter \in ProjectFilters
    /\ response.selected_epics \subseteq EpicIds
    /\ response.legacy_compiles \in BOOLEAN
    /\ response.qualified_compiles \in BOOLEAN
    /\ response.writes \in 0..0
    /\ response.locks \in 0..0

LegacyAmbiguityIsReproduced ==
    /\ ~response.legacy_compiles
    /\ Cardinality(LegacyOwners("id")) = 2

EveryQualifiedBindingIsUnique ==
    /\ response.qualified_compiles
    /\ \A index \in 1..Len(WorkItemColumns) :
          response.bindings[index].owner = "work_items"

SchemaAndOrderArePreserved ==
    /\ response.output_columns = WorkItemColumns
    /\ \A index \in 1..Len(WorkItemColumns) :
          response.bindings[index].field = WorkItemColumns[index]

ProjectionIsCompleteAndDuplicateFree ==
    Cardinality(WorkItemFieldSet) = Len(WorkItemColumns)

ProjectFilterOnlyControlsRows ==
    /\ response.selected_epics = SelectedEpics(request.project_filter)
    /\ response.bindings = QualifiedProjection

DeterministicResponse ==
    response = ResponseFor(request)

ReadOnlyNoLocks ==
    /\ response.writes = 0
    /\ response.locks = 0

THEOREM SpecImpliesInvariants ==
    Spec => [](
        TypeOK /\
        LegacyAmbiguityIsReproduced /\
        EveryQualifiedBindingIsUnique /\
        SchemaAndOrderArePreserved /\
        ProjectionIsCompleteAndDuplicateFree /\
        ProjectFilterOnlyControlsRows /\
        DeterministicResponse /\
        ReadOnlyNoLocks)

=============================================================================
