/- The fixed-RTT, fixed-payload model in ch03_colocation::link::predicted.
   Times use the same integer unit. There is at least one resource. -/
namespace RoundTrips

def sequential (count rtt transfer : Nat) := count * (rtt + transfer)
def bundled (count rtt transfer : Nat) := rtt + count * transfer

/-- With one first request and k more, batching saves exactly k round trips. -/
theorem savedRoundTrips (k rtt transfer : Nat) :
    sequential (k + 1) rtt transfer = bundled (k + 1) rtt transfer + k * rtt := by
  simp [sequential, bundled, Nat.mul_add, Nat.add_mul, Nat.add_assoc,
    Nat.add_comm, Nat.add_left_comm]

/-- Include time spent waiting to form the batch or doing extra work. -/
theorem batchingIsFaster (k rtt transfer overhead : Nat) :
    bundled (k + 1) rtt transfer + overhead < sequential (k + 1) rtt transfer ↔
    overhead < k * rtt := by
  rw [savedRoundTrips, Nat.add_lt_add_iff_left]

-- The 100 ms RTT scenario: 20 resources at 8 ms of transfer time each.
example : sequential 20 100 8 = 2160 ∧ bundled 20 100 8 = 260 := by decide

end RoundTrips
