(** Axiom-free approval and prerequisite-gate lemmas for Kanban planner v2. *)

Inductive approval_channel : Type :=
| mcp_form
| operator_rest
| agent_parameter
| cli_dispatch.

Definition authoritative (channel : approval_channel) : Prop :=
  match channel with
  | mcp_form | operator_rest => True
  | agent_parameter | cli_dispatch => False
  end.

Theorem agent_parameter_not_authoritative :
  ~ authoritative agent_parameter.
Proof. unfold authoritative. tauto. Qed.

Theorem cli_dispatch_not_authoritative :
  ~ authoritative cli_dispatch.
Proof. unfold authoritative. tauto. Qed.

Inductive satisfaction_gate : Type := verified_gate | claimed_done_gate.
Inductive task_status : Type := pending | claimed_done | verifying | verified
                                    | deferred | cancelled | rejected.

Definition satisfied (gate : satisfaction_gate) (status : task_status) : Prop :=
  match gate, status with
  | verified_gate, verified => True
  | claimed_done_gate, claimed_done
  | claimed_done_gate, verifying
  | claimed_done_gate, verified => True
  | _, _ => False
  end.

Theorem disposition_never_satisfies : forall gate,
  ~ satisfied gate deferred /\
  ~ satisfied gate cancelled /\
  ~ satisfied gate rejected.
Proof. destruct gate; simpl; tauto. Qed.

Theorem verified_satisfies_every_gate : forall gate,
  satisfied gate verified.
Proof. destruct gate; simpl; exact I. Qed.

Print Assumptions agent_parameter_not_authoritative.
Print Assumptions cli_dispatch_not_authoritative.
Print Assumptions disposition_never_satisfies.
Print Assumptions verified_satisfies_every_gate.
