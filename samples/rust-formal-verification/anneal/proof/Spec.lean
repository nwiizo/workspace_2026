module
prelude
public import Trusted.MirSemantics

@[expose] public section
namespace Spec

open Trusted.MirAst Trusted.MirSemantics

-- Anneal stores scalar values in 128 bits. Only the low eight belong to a u8.
def discountRule (program : Program) : Prop :=
  ∀ bits : BitVec 128, truncateBits .i8 bits = bits →
    let entry := entryProgForBody program 0
    let call : Query := { args := [.scalar ⟨.i8, false, bits⟩] }
    let expected : TerminalOut := .returned ⟨.bool (Nat.ble bits.toNat 100), ⟨[]⟩⟩
    Behavior entry call expected ∧
      (¬ Diverges entry call) ∧ SatisfiesPost entry call (fun out => out = expected)

def specs : Specs where
  property := discountRule

end Spec
end
