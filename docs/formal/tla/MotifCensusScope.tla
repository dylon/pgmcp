------------------------------- MODULE MotifCensusScope -------------------------------
(***************************************************************************)
(* `motif_census` request and completeness boundary.                      *)
(*                                                                         *)
(* The model covers unique, missing, and duplicate project names; the      *)
(* independent triad and graphlet ceilings; exact census conservation;     *)
(* the planted mixed-graph oracle; and the formerly collapsed 120 classes. *)
(***************************************************************************)

EXTENDS Integers, Sequences, FiniteSets

ClassOrder ==
    <<"003", "012", "102", "021D", "021U", "021C", "111D", "111U",
      "030T", "030C", "201", "120D", "120U", "120C", "210", "300">>

Classes == {ClassOrder[index] : index \in 1..Len(ClassOrder)}

Projects ==
    { [id |-> 1, name |-> "graph-proj"],
      [id |-> 2, name |-> "motif-120d"],
      [id |-> 3, name |-> "motif-120u"],
      [id |-> 4, name |-> "motif-120c"],
      [id |-> 5, name |-> "motif-over-budget"],
      [id |-> 6, name |-> "duplicate"],
      [id |-> 7, name |-> "duplicate"] }

ProjectIds == {project.id : project \in Projects}

Requests ==
    { [project |-> "graph-proj"],
      [project |-> "motif-120d"],
      [project |-> "motif-120u"],
      [project |-> "motif-120c"],
      [project |-> "motif-over-budget"],
      [project |-> "duplicate"],
      [project |-> "missing"] }

RequestNames == {request.project : request \in Requests}
Outcomes == {"ok", "rejected", "budget_exceeded"}

Matches(project_name) == {project \in Projects : project.name = project_name}

NodeCount(project_id) ==
    CASE project_id = 1 -> 5
      [] project_id \in {2, 3, 4} -> 3
      [] project_id = 5 -> 51
      [] OTHER -> 0

ChooseThree(node_count) ==
    IF node_count < 3 THEN 0
    ELSE (node_count * (node_count - 1) * (node_count - 2)) \div 6

ZeroCensus == [class \in Classes |-> 0]

GraphCensus(class) ==
    CASE class = "012" -> 4
      [] class = "102" -> 2
      [] class = "021U" -> 1
      [] class = "021C" -> 1
      [] class = "111U" -> 1
      [] class = "030C" -> 1
      [] OTHER -> 0

TriadCensus(project_id) ==
    IF project_id = 1 THEN [class \in Classes |-> GraphCensus(class)]
    ELSE IF project_id = 2 THEN [class \in Classes |-> IF class = "120D" THEN 1 ELSE 0]
    ELSE IF project_id = 3 THEN [class \in Classes |-> IF class = "120U" THEN 1 ELSE 0]
    ELSE IF project_id = 4 THEN [class \in Classes |-> IF class = "120C" THEN 1 ELSE 0]
    ELSE ZeroCensus

ZeroGraphlets == <<0, 0>>

RECURSIVE SumClasses(_, _)
SumClasses(census, index) ==
    IF index > Len(ClassOrder) THEN 0
    ELSE census[ClassOrder[index]] + SumClasses(census, index + 1)

TriadTotal(census) == SumClasses(census, 1)

VARIABLES req, response

vars == <<req, response>>

ResponseRecord ==
    [ project: RequestNames,
      outcome: Outcomes,
      resolved_project_id: ProjectIds \cup {0},
      node_count: 0..51,
      complete: BOOLEAN,
      triads: [Classes -> Nat],
      graphlets: [1..2 -> Nat] ]

Init ==
    /\ req \in Requests
    /\ LET matches == Matches(req.project)
           unique == Cardinality(matches) = 1
           project_id == IF unique THEN (CHOOSE project \in matches : TRUE).id ELSE 0
           node_count == NodeCount(project_id)
       IN IF ~unique THEN
            response =
                [ project |-> req.project,
                  outcome |-> "rejected",
                  resolved_project_id |-> 0,
                  node_count |-> 0,
                  complete |-> FALSE,
                  triads |-> ZeroCensus,
                  graphlets |-> ZeroGraphlets ]
          ELSE IF node_count > 512 \/ node_count > 50 THEN
            response =
                [ project |-> req.project,
                  outcome |-> "budget_exceeded",
                  resolved_project_id |-> project_id,
                  node_count |-> node_count,
                  complete |-> FALSE,
                  triads |-> ZeroCensus,
                  graphlets |-> ZeroGraphlets ]
          ELSE
            response =
                [ project |-> req.project,
                  outcome |-> "ok",
                  resolved_project_id |-> project_id,
                  node_count |-> node_count,
                  complete |-> TRUE,
                  triads |-> TriadCensus(project_id),
                  graphlets |-> ZeroGraphlets ]

Next == UNCHANGED vars

Spec == Init /\ [][Next]_vars

TypeOK == response \in ResponseRecord

NonUniqueProjectRejected ==
    Cardinality(Matches(req.project)) # 1 =>
        /\ response.outcome = "rejected"
        /\ response.resolved_project_id = 0
        /\ ~response.complete

BudgetsGateCompleteness ==
    response.resolved_project_id # 0 =>
        response.complete =
            (response.node_count <= 512 /\ response.node_count <= 50)

SuccessfulCensusConservesTriples ==
    response.outcome = "ok" =>
        TriadTotal(response.triads) = ChooseThree(response.node_count)

FailureReturnsNoPartialCensus ==
    response.outcome # "ok" =>
        /\ response.triads = ZeroCensus
        /\ response.graphlets = ZeroGraphlets
        /\ ~response.complete

PlantedGraphExact ==
    req.project = "graph-proj" =>
        /\ response.outcome = "ok"
        /\ response.node_count = 5
        /\ response.triads = [class \in Classes |-> GraphCensus(class)]
        /\ response.graphlets = ZeroGraphlets

Former120ClassesDistinct ==
    /\ req.project \in {"motif-120d", "motif-120u", "motif-120c"}
    /\ response.outcome = "ok"
    =>
        \/ /\ req.project = "motif-120d"
           /\ response.triads["120D"] = 1
           /\ response.triads["120U"] = 0
           /\ response.triads["120C"] = 0
        \/ /\ req.project = "motif-120u"
           /\ response.triads["120D"] = 0
           /\ response.triads["120U"] = 1
           /\ response.triads["120C"] = 0
        \/ /\ req.project = "motif-120c"
           /\ response.triads["120D"] = 0
           /\ response.triads["120U"] = 0
           /\ response.triads["120C"] = 1

=============================================================================
