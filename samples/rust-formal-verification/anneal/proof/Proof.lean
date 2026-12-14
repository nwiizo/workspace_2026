module
prelude
public import Expected
import Anneal.MirSymExec

namespace Proof
open Trusted.MirAst Trusted.MirSemantics Anneal.MirWp Anneal.MirSymExec Anneal.MirTotal

private def rate : SymScalar := .var 0 .i8 false
private def inputs : List SymVal := [.scalar rate]
private def result : SymVal :=
  .bool (.cmp .le rate (.lit ⟨.i8, false, BitVec.ofNat 128 100⟩))

-- Four MIR statements and the return terminator, with one symbolic input.
private theorem run :
    symRun Captured.body_0 5 (symEntry Captured.body_0 inputs) = .ret result := rfl

private def bindRate (bits : BitVec 128) : SymEnv :=
  fun _ => .scalar ⟨.i8, false, bits⟩

private theorem input_eq (bits : BitVec 128) (h : truncateBits .i8 bits = bits) :
    inputs.map (SymVal.eval (bindRate bits)) = [.scalar ⟨.i8, false, bits⟩] := by
  change [Val.scalar ⟨.i8, false, truncateBitsComp .i8 bits⟩] = _
  rw [truncateBitsComp_eq, h]

private theorem output_eq (bits : BitVec 128) (h : truncateBits .i8 bits = bits) :
    result.eval (bindRate bits) = .bool (Nat.ble bits.toNat 100) := by
  have input : rate.eval (bindRate bits) = ⟨.i8, false, bits⟩ := by
    change ScalarVal.mk .i8 false (truncateBitsComp .i8 bits) = _
    rw [truncateBitsComp_eq, h]
  have limit : SymScalar.eval (bindRate bits) (.lit ⟨.i8, false, BitVec.ofNat 128 100⟩) =
      ⟨.i8, false, BitVec.ofNat 128 100⟩ := rfl
  have compare : evalBinOpComp .le (.scalar ⟨.i8, false, bits⟩)
      (.scalar ⟨.i8, false, BitVec.ofNat 128 100⟩) = .ok (.bool (Nat.ble bits.toNat 100)) := by
    have same : truncateBitsComp .i8 bits = bits := (truncateBitsComp_eq _ _).trans h
    exact congrArg (fun x => Except.ok (Val.bool (Nat.ble x.toNat 100))) same
  simp only [result, SymVal.eval, SymBool.eval, input, limit, compare]

public theorem verify : Expected.claim := by
  have body : Trusted.MirSemantics.getElem? Captured.program.bodies 0 =
      some Captured.body_0 := rfl
  have admitted : BodyStaticAdmitted Captured.program Captured.body_0 = true := rfl
  refine ⟨rfl, rfl, rfl, rfl, rfl, rfl, ?_, ?_⟩
  · intro id b found
    cases id with
    | succ _ => cases found
    | zero =>
      rw [body] at found
      cases found
      apply symRun_bodyVerified body admitted run
      intro args valid _
      change checkArgsMatch args [.int .i8 false] = true at valid
      let ⟨v, rest, shape, hv, hr⟩ := checkArgsMatch_cons_iff.mp valid
      let ⟨bits, value, h⟩ := checkVal_int_iff.mp hv
      rw [shape, value, checkArgsMatch_nil_iff.mp hr]
      exact ⟨bindRate bits, input_eq bits h⟩
  · intro bits h
    have valid : ValidEntryArgs Captured.body_0 (inputs.map (SymVal.eval (bindRate bits))) := by
      rw [input_eq bits h]
      change checkArgsMatch _ [.int .i8 false] = true
      exact checkArgsMatch_cons_iff.mpr
        ⟨_, [], rfl, checkVal_int_iff.mpr ⟨bits, rfl, h⟩, rfl⟩
    have post := (symRun_entry_behavior body admitted (bindRate bits) valid run).2.2
    rw [input_eq bits h, output_eq bits h] at post
    exact post

end Proof
