; SMT refinement checks for the deterministic claimable-frontier selector.
; Every check negates one obligation, so all five results must be unsat.

(set-logic ALL)

(define-fun first-eligible ((e1 Bool) (e2 Bool) (e3 Bool)) Int
  (ite e1 1 (ite e2 2 (ite e3 3 0))))

; Soundness: a nonzero selection is eligible.
(push)
(declare-const e1 Bool)
(declare-const e2 Bool)
(declare-const e3 Bool)
(define-fun selected () Int (first-eligible e1 e2 e3))
(assert (not (=> (not (= selected 0))
  (or (and (= selected 1) e1)
      (and (= selected 2) e2)
      (and (= selected 3) e3)))))
(check-sat)
(pop)

; Work conservation: any eligible candidate yields a nonzero selection.
(push)
(declare-const e1 Bool)
(declare-const e2 Bool)
(declare-const e3 Bool)
(assert (not (=> (or e1 e2 e3)
                 (not (= (first-eligible e1 e2 e3) 0)))))
(check-sat)
(pop)

; First eligible: selecting rank 2 implies rank 1 was ineligible.
(push)
(declare-const e1 Bool)
(declare-const e2 Bool)
(declare-const e3 Bool)
(assert (not (=> (= (first-eligible e1 e2 e3) 2)
                 (and (not e1) e2))))
(check-sat)
(pop)

; Empty frontier: no eligible candidate yields the zero sentinel.
(push)
(declare-const e1 Bool)
(declare-const e2 Bool)
(declare-const e3 Bool)
(assert (not (=> (and (not e1) (not e2) (not e3))
                 (= (first-eligible e1 e2 e3) 0))))
(check-sat)
(pop)

; Legacy mutant witness: blocked rank 1 plus eligible rank 2 is precisely the
; counterexample rejected by the new selector.
(push)
(define-fun blocked-head () Bool false)
(define-fun ready-successor () Bool true)
(assert (not (and
  (= (first-eligible blocked-head ready-successor false) 2)
  (= 1 1)
  (not blocked-head)
  ready-successor)))
(check-sat)
(pop)
