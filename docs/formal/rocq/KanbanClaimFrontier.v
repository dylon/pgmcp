(**
  Axiom-free proof kernel for the scheduler revision's claimable frontier.

  A revision may describe open work that is not executable yet.  The claim
  boundary must therefore authorize the first candidate that satisfies every
  claimability guard, rather than blindly authorizing the first open item.
*)

From Stdlib Require Import Bool List.
Import ListNotations.

Inductive frontier_status : Type :=
| Pending
| Confirmed
| Ready
| InProgress
| Blocked
| Triage
| ClaimedDone
| Verifying
| Verified
| Deferred
| Cancelled
| Rejected.

Definition executable_status (status : frontier_status) : bool :=
  match status with
  | Pending | Confirmed | Ready | InProgress => true
  | Blocked | Triage | ClaimedDone | Verifying | Verified
  | Deferred | Cancelled | Rejected => false
  end.

Record frontier_candidate : Type := {
  candidate_id : nat;
  candidate_status : frontier_status;
  dependencies_clear : bool;
  scope_approved : bool;
  leaf_eligible : bool;
  owner_available : bool
}.

Definition candidate_claimable (candidate : frontier_candidate) : bool :=
  executable_status (candidate_status candidate) &&
  dependencies_clear candidate &&
  scope_approved candidate &&
  leaf_eligible candidate &&
  owner_available candidate.

Definition claimable_frontier
  (order : list frontier_candidate) : list frontier_candidate :=
  filter candidate_claimable order.

Definition authorized_candidate
  (order : list frontier_candidate) : option frontier_candidate :=
  hd_error (claimable_frontier order).

(** The legacy rule is retained only to state its counterexample. *)
Definition legacy_authorized_candidate
  (order : list frontier_candidate) : option frontier_candidate :=
  hd_error order.

Theorem candidate_claimable_components :
  forall candidate,
    candidate_claimable candidate = true ->
    executable_status (candidate_status candidate) = true /\
    dependencies_clear candidate = true /\
    scope_approved candidate = true /\
    leaf_eligible candidate = true /\
    owner_available candidate = true.
Proof.
  intros candidate H.
  unfold candidate_claimable in H.
  repeat rewrite andb_true_iff in H.
  destruct H as [[[[Hstatus Hdependencies] Hscope] Hleaf] Howner].
  repeat split; assumption.
Qed.

Theorem authorized_candidate_sound :
  forall order candidate,
    authorized_candidate order = Some candidate ->
    candidate_claimable candidate = true.
Proof.
  intros order candidate Hauthorized.
  unfold authorized_candidate, claimable_frontier in Hauthorized.
  destruct (filter candidate_claimable order) as [|head tail] eqn:Hfrontier;
    simpl in Hauthorized; try discriminate.
  inversion Hauthorized; subst candidate.
  assert (Hin : In head (filter candidate_claimable order)).
  { rewrite Hfrontier. now left. }
  apply filter_In in Hin.
  exact (proj2 Hin).
Qed.

Theorem authorized_candidate_is_order_member :
  forall order candidate,
    authorized_candidate order = Some candidate ->
    In candidate order.
Proof.
  intros order candidate Hauthorized.
  unfold authorized_candidate, claimable_frontier in Hauthorized.
  destruct (filter candidate_claimable order) as [|head tail] eqn:Hfrontier;
    simpl in Hauthorized; try discriminate.
  inversion Hauthorized; subst candidate.
  assert (Hin : In head (filter candidate_claimable order)).
  { rewrite Hfrontier. now left. }
  apply filter_In in Hin.
  exact (proj1 Hin).
Qed.

Theorem claimable_work_is_not_starved :
  forall order,
    (exists candidate,
      In candidate order /\ candidate_claimable candidate = true) ->
    exists candidate, authorized_candidate order = Some candidate.
Proof.
  intros order [candidate [Hin Hclaimable]].
  unfold authorized_candidate, claimable_frontier.
  destruct (filter candidate_claimable order) as [|head tail] eqn:Hfrontier.
  - exfalso.
    assert (Hfiltered : In candidate (filter candidate_claimable order)).
    { apply filter_In. now split. }
    rewrite Hfrontier in Hfiltered. contradiction.
  - now exists head.
Qed.

Theorem empty_frontier_has_no_claimable_work :
  forall order,
    authorized_candidate order = None ->
    forall candidate, In candidate order -> candidate_claimable candidate = false.
Proof.
  intros order Hnone candidate Hin.
  destruct (candidate_claimable candidate) eqn:Hclaimable; try reflexivity.
  exfalso.
  destruct (claimable_work_is_not_starved order) as [chosen Hchosen].
  - now exists candidate.
  - rewrite Hnone in Hchosen. discriminate.
Qed.

Theorem ineligible_head_is_skipped :
  forall head tail,
    candidate_claimable head = false ->
    authorized_candidate (head :: tail) = authorized_candidate tail.
Proof.
  intros head tail Hineligible.
  unfold authorized_candidate, claimable_frontier.
  simpl. now rewrite Hineligible.
Qed.

Theorem blocked_candidate_is_never_authorized :
  forall order candidate,
    candidate_status candidate = Blocked ->
    authorized_candidate order = Some candidate ->
    False.
Proof.
  intros order candidate Hstatus Hauthorized.
  pose proof (authorized_candidate_sound order candidate Hauthorized) as Hsound.
  apply candidate_claimable_components in Hsound.
  destruct Hsound as [Hexecutable _].
  rewrite Hstatus in Hexecutable. discriminate.
Qed.

Theorem triage_candidate_is_never_authorized :
  forall order candidate,
    candidate_status candidate = Triage ->
    authorized_candidate order = Some candidate ->
    False.
Proof.
  intros order candidate Hstatus Hauthorized.
  pose proof (authorized_candidate_sound order candidate Hauthorized) as Hsound.
  apply candidate_claimable_components in Hsound.
  destruct Hsound as [Hexecutable _].
  rewrite Hstatus in Hexecutable. discriminate.
Qed.

Definition blocked_head : frontier_candidate :=
  {| candidate_id := 1;
     candidate_status := Blocked;
     dependencies_clear := true;
     scope_approved := true;
     leaf_eligible := true;
     owner_available := true |}.

Definition ready_successor : frontier_candidate :=
  {| candidate_id := 2;
     candidate_status := Ready;
     dependencies_clear := true;
     scope_approved := true;
     leaf_eligible := true;
     owner_available := true |}.

Example legacy_head_starves_but_frontier_progresses :
  legacy_authorized_candidate [blocked_head; ready_successor] = Some blocked_head /\
  authorized_candidate [blocked_head; ready_successor] = Some ready_successor.
Proof. split; reflexivity. Qed.

Print Assumptions candidate_claimable_components.
Print Assumptions authorized_candidate_sound.
Print Assumptions authorized_candidate_is_order_member.
Print Assumptions claimable_work_is_not_starved.
Print Assumptions empty_frontier_has_no_claimable_work.
Print Assumptions ineligible_head_is_skipped.
Print Assumptions blocked_candidate_is_never_authorized.
Print Assumptions triage_candidate_is_never_authorized.
Print Assumptions legacy_head_starves_but_frontier_progresses.
