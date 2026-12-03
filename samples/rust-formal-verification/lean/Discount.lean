import Std

def charge (price : Nat) (rate : Fin 101) : Nat :=
  price * (100 - rate.val) / 100

theorem charge_le_price (price : Nat) (rate : Fin 101) :
    charge price rate ≤ price := by
  unfold charge
  have h := Nat.mul_le_mul_left price (Nat.sub_le 100 rate.val)
  omega

example : charge 199 10 = 179 := by decide
example : charge 32768 0 = 32768 := by decide
