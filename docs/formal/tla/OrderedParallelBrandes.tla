-------------------------- MODULE OrderedParallelBrandes --------------------------
(***************************************************************************)
(* Finite scheduler model for pgmcp's source-parallel Brandes coordinator. *)
(*                                                                         *)
(* Workers may complete in any order. Only the next canonical source may   *)
(* be reduced, the in-flight window is bounded, and every failure outcome  *)
(* publishes no partial ranking.                                           *)
(***************************************************************************)

EXTENDS Integers, Sequences, FiniteSets

SourceOrder == <<1, 2, 3, 4>>
Sources == 1..Len(SourceOrder)
Window == 2
Modes == {"normal", "over_budget", "pre_cancelled"}
Phases == {"running", "success", "cancelled", "budget_exceeded"}

RECURSIVE Prefix(_, _)
Prefix(sequence, length) ==
    IF length = 0 THEN <<>>
    ELSE Append(Prefix(sequence, length - 1), sequence[length])

VARIABLES mode, phase, next_submit, submitted, completed,
          next_reduce, reduced, published

vars == <<mode, phase, next_submit, submitted, completed,
          next_reduce, reduced, published>>

Init ==
    /\ mode \in Modes
    /\ next_submit = 1
    /\ submitted = {}
    /\ completed = {}
    /\ next_reduce = 1
    /\ reduced = <<>>
    /\ published = <<>>
    /\ phase = CASE mode = "normal" -> "running"
                  [] mode = "over_budget" -> "budget_exceeded"
                  [] mode = "pre_cancelled" -> "cancelled"

Outstanding == submitted \ {reduced[index] : index \in 1..Len(reduced)}

Submit ==
    /\ phase = "running"
    /\ next_submit <= Len(SourceOrder)
    /\ Cardinality(Outstanding) < Window
    /\ submitted' = submitted \cup {SourceOrder[next_submit]}
    /\ next_submit' = next_submit + 1
    /\ UNCHANGED <<mode, phase, completed, next_reduce, reduced, published>>

Complete(source) ==
    /\ phase = "running"
    /\ source \in submitted \ completed
    /\ completed' = completed \cup {source}
    /\ UNCHANGED <<mode, phase, next_submit, submitted,
                    next_reduce, reduced, published>>

Reduce ==
    /\ phase = "running"
    /\ next_reduce <= Len(SourceOrder)
    /\ SourceOrder[next_reduce] \in completed
    /\ reduced' = Append(reduced, SourceOrder[next_reduce])
    /\ next_reduce' = next_reduce + 1
    /\ IF next_reduce = Len(SourceOrder)
          THEN /\ phase' = "success"
               /\ published' = SourceOrder
          ELSE /\ phase' = phase
               /\ published' = published
    /\ UNCHANGED <<mode, next_submit, submitted, completed>>

Cancel ==
    /\ phase = "running"
    /\ phase' = "cancelled"
    /\ published' = <<>>
    /\ UNCHANGED <<mode, next_submit, submitted, completed,
                    next_reduce, reduced>>

Next == Submit \/ (\E source \in Sources : Complete(source)) \/ Reduce \/ Cancel

Spec == Init /\ [][Next]_vars

TypeOK ==
    /\ mode \in Modes
    /\ phase \in Phases
    /\ next_submit \in 1..(Len(SourceOrder) + 1)
    /\ submitted \subseteq Sources
    /\ completed \subseteq submitted
    /\ next_reduce \in 1..(Len(SourceOrder) + 1)
    /\ reduced \in Seq(Sources)
    /\ published \in Seq(Sources)

WindowBounded == Cardinality(Outstanding) <= Window

ReductionIsCanonicalPrefix == reduced = Prefix(SourceOrder, next_reduce - 1)

ReducedWorkCompleted ==
    \A index \in 1..Len(reduced) : reduced[index] \in completed

SuccessEqualsSequentialOrder ==
    phase = "success" =>
        /\ reduced = SourceOrder
        /\ published = SourceOrder

FailurePublishesNothing ==
    phase \in {"cancelled", "budget_exceeded"} => published = <<>>

BudgetRejectsBeforeSubmission ==
    mode = "over_budget" =>
        /\ submitted = {}
        /\ completed = {}
        /\ reduced = <<>>

=============================================================================
