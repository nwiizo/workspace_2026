/- FIFO admission for one partition of ch05-partitioning. Times are integer
   ticks; service demand is known when the request arrives. -/
namespace Admission

structure Request where
  arrival : Nat
  service : Nat
  budget : Nat

def finish (free : Nat) (r : Request) := max free r.arrival + r.service
def fits (free : Nat) (r : Request) := finish free r ≤ r.arrival + r.budget
instance (free : Nat) (r : Request) : Decidable (fits free r) :=
  inferInstanceAs (Decidable (_ ≤ _))

def reserve (free : Nat) (r : Request) := if fits free r then finish free r else free

private theorem finishMono (r : Request) {a b : Nat} (h : a ≤ b) :
    finish a r ≤ finish b r := by
  unfold finish
  omega

/-- Rejections never push the next free slot past the accept-all FIFO's slot,
    even after an arbitrary prefix of arrivals. -/
theorem freeAfterPrefix (rs : List Request) {limited fifo : Nat} (h : limited ≤ fifo) :
    rs.foldl reserve limited ≤ rs.foldl finish fifo := by
  induction rs generalizing limited fifo with
  | nil => exact h
  | cons r rest ih =>
    apply ih
    unfold reserve
    split
    · exact finishMono r h
    · unfold finish
      omega

/-- Every request that FIFO would finish on time is still accepted on time
    after replaying the same prefix under the deadline policy. -/
theorem keepsOnTime (prefixRequests : List Request) (r : Request)
    (onTime : fits (prefixRequests.foldl finish 0) r) :
    fits (prefixRequests.foldl reserve 0) r := by
  exact Nat.le_trans (finishMono r (freeAfterPrefix prefixRequests (Nat.le_refl 0))) onTime

namespace Discovery

/-- At time zero the absolute finish test reduces to fitting the remaining
    budget. An accepted job consumes its service time; a rejection costs zero. -/
def greedyCount (remaining : Nat) : List Nat → Nat
  | [] => 0
  | s :: rest =>
    let r : Request := ⟨0, s, remaining⟩
    if fits 0 r then 1 + greedyCount (remaining - finish 0 r) rest
    else greedyCount remaining rest

/-- Best possible count for this burst: compare skipping and taking its head.
    Taking preserves FIFO order and consumes the job's share of the deadline. -/
def bestCount (remaining : Nat) : List Nat → Nat
  | [] => 0
  | s :: rest =>
    let skip := bestCount remaining rest
    if s ≤ remaining then max skip (1 + bestCount (remaining - s) rest) else skip

def bursts : Nat → List (List Nat)
  | 0 => [[]]
  | n + 1 => (bursts n).flatMap fun tail => [1 :: tail, 2 :: tail]

/-- Search shortest lengths first. Only the domain and conjecture are inputs. -/
def firstGap (maxLength budget : Nat) : Option (List Nat) :=
  ((List.range (maxLength + 1)).flatMap bursts).find? fun jobs =>
    greedyCount budget jobs < bestCount budget jobs

#eval firstGap 3 2

example : firstGap 2 2 = none := by decide
example : greedyCount 2 [2, 1, 1] = 1 ∧ bestCount 2 [2, 1, 1] = 2 := by decide

/-- Refined conjecture: for unit-cost jobs the first-come policy is optimal
    at every burst length and deadline, including an empty burst or zero budget. -/
theorem uniformCounts (n budget : Nat) :
    greedyCount budget (List.replicate n 1) = min n budget ∧
    bestCount budget (List.replicate n 1) = min n budget := by
  induction n generalizing budget with
  | zero => simp [greedyCount, bestCount]
  | succ n ih =>
    cases budget with
    | zero => simp [List.replicate_succ, greedyCount, bestCount, fits, finish, ih]
    | succ b =>
      simp [List.replicate_succ, greedyCount, bestCount, fits, finish,
        (ih b).1, (ih b).2, (ih (b + 1)).2] <;> omega

end Discovery
end Admission
