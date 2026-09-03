(**
  A small, axiom-free proof kernel for the Kanban planning trust boundary.
  The executable implementation is checked against these definitions by the
  invariant ledger and property oracles.
*)

From Stdlib Require Import Arith Bool List Lia.
Import ListNotations.

Inductive phase : Type :=
| Planning
| FormalVerified
| InvariantsExtracted
| PropertiesReady
| Implementing.

Definition may_implement (p : phase) : bool :=
  match p with
  | PropertiesReady | Implementing => true
  | _ => false
  end.

Theorem implementation_requires_properties :
  forall p, may_implement p = true ->
    p = PropertiesReady \/ p = Implementing.
Proof.
  destruct p; simpl; intros H; try discriminate; auto.
Qed.

Inductive fib_weight : Type :=
| F0 | F1 | F2 | F3 | F5 | F8 | F13 | F21 | F34 | F55 | F89.

Definition weight_value (w : fib_weight) : nat :=
  match w with
  | F0 => 0 | F1 => 1 | F2 => 2 | F3 => 3 | F5 => 5 | F8 => 8
  | F13 => 13 | F21 => 21 | F34 => 34 | F55 => 55 | F89 => 89
  end.

Inductive decomposition : Type :=
| NotRequired | Required | Satisfied | Indivisible.

Definition leaf_claimable (w : fib_weight) (d : decomposition) : bool :=
  Nat.leb (weight_value w) 1 ||
  match d with Indivisible => true | _ => false end.

Theorem heavy_leaf_requires_exception :
  forall w d,
    1 < weight_value w ->
    leaf_claimable w d = true ->
    d = Indivisible.
Proof.
  intros w d Hheavy Hclaim.
  unfold leaf_claimable in Hclaim.
  apply Nat.leb_gt in Hheavy.
  rewrite Hheavy in Hclaim.
  destruct d; simpl in Hclaim; try discriminate; reflexivity.
Qed.

Inductive decomposition_actor : Type :=
| CreatorAgent
| OtherAgent.

Definition may_decompose (actor : decomposition_actor) : bool :=
  match actor with CreatorAgent => true | OtherAgent => false end.

Theorem completed_decomposition_was_creator_authorized :
  forall actor,
    may_decompose actor = true ->
    actor = CreatorAgent.
Proof.
  destruct actor; simpl; intros H; try discriminate; reflexivity.
Qed.

Inductive scope_state : Type :=
| Active | Proposed | Approved | Rejected.

Definition scope_claimable (s : scope_state) : bool :=
  match s with Active | Approved => true | Proposed | Rejected => false end.

Theorem proposed_scope_is_quarantined :
  scope_claimable Proposed = false.
Proof. reflexivity. Qed.

Record switch_forecast : Type := {
  expected_benefit : nat;
  switching_cost_p90 : nat;
  uncertainty_margin : nat
}.

Definition material_switch (blocked : bool) (f : switch_forecast) : bool :=
  blocked || Nat.leb (switching_cost_p90 f + uncertainty_margin f)
                     (expected_benefit f).

Theorem sticky_without_material_benefit :
  forall f,
    expected_benefit f < switching_cost_p90 f + uncertainty_margin f ->
    material_switch false f = false.
Proof.
  intros f H.
  unfold material_switch; simpl.
  apply Nat.leb_gt; exact H.
Qed.

Record rank : Type := {
  milestone_no : nat;
  priority_value : nat
}.

Definition outranks (a b : rank) : Prop :=
  milestone_no a < milestone_no b \/
  (milestone_no a = milestone_no b /\ priority_value b < priority_value a).

Definition optimal_rank (chosen : rank) (candidates : list rank) : Prop :=
  In chosen candidates /\ Forall (fun other => ~ outranks other chosen) candidates.

Theorem certified_choice_has_no_better_candidate :
  forall chosen candidates other,
    optimal_rank chosen candidates ->
    In other candidates ->
    ~ outranks other chosen.
Proof.
  intros chosen candidates other [_ Hall] Hin.
  exact ((proj1
    (@Forall_forall rank (fun candidate => ~ outranks candidate chosen) candidates)
    Hall) other Hin).
Qed.

Inductive claim : Type := NoClaim | CurrentClaim | DependencyClaim.

Definition wip_count (c : claim) : nat :=
  match c with NoClaim => 0 | _ => 1 end.

Theorem scalar_claim_enforces_wip_one :
  forall c, wip_count c <= 1.
Proof. destruct c; simpl; lia. Qed.

Definition completion_allowed
  (required : bool) (primary_owner : option nat) (leaf : nat) : bool :=
  negb required ||
  match primary_owner with
  | Some owner => Nat.eqb owner leaf
  | None => false
  end.

Theorem required_completion_has_primary_commit :
  forall owner leaf,
    completion_allowed true owner leaf = true ->
    owner = Some leaf.
Proof.
  intros owner leaf H.
  destruct owner as [candidate|]; simpl in H; try discriminate.
  apply Nat.eqb_eq in H. subst. reflexivity.
Qed.

Theorem primary_commit_has_one_owner :
  forall (commit_owner : option nat) (first second : nat),
    commit_owner = Some first ->
    commit_owner = Some second ->
    first = second.
Proof.
  intros commit_owner first second Hfirst Hsecond.
  rewrite Hfirst in Hsecond. injection Hsecond. auto.
Qed.

Record tree_association : Type := {
  association_epic : option nat;
  association_milestone : option nat
}.

(** Selecting a task as a rendered subtree root changes visibility only.
    Epic and milestone provenance are intrinsic association metadata and must
    therefore be copied from the source row even when their display nodes are
    outside the selected subtree. *)
Definition filter_to_task_root (source : tree_association) : tree_association :=
  {| association_epic := association_epic source;
     association_milestone := association_milestone source |}.

Theorem filtered_subtree_preserves_associations :
  forall source,
    association_epic (filter_to_task_root source) = association_epic source /\
    association_milestone (filter_to_task_root source) = association_milestone source.
Proof. intros source; split; reflexivity. Qed.

Print Assumptions implementation_requires_properties.
Print Assumptions heavy_leaf_requires_exception.
Print Assumptions completed_decomposition_was_creator_authorized.
Print Assumptions proposed_scope_is_quarantined.
Print Assumptions sticky_without_material_benefit.
Print Assumptions certified_choice_has_no_better_candidate.
Print Assumptions scalar_claim_enforces_wip_one.
Print Assumptions required_completion_has_primary_commit.
Print Assumptions primary_commit_has_one_owner.
Print Assumptions filtered_subtree_preserves_associations.
