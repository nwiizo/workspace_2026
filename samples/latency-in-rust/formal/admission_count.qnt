// One FIFO, arrivals at time zero, a common deadline, exact service demand.
// Compare greedy admission with every feasible subsequence of the same offers.
module admission_count {
  pure val deadline = 2
  var greedy: { used: int, count: int }
  var alternative: { used: int, count: int }
  var service: int  // Last offer, visible in the counterexample.

  action init = all {
    greedy' = { used: 0, count: 0 },
    alternative' = { used: 0, count: 0 },
    service' = 0,
  }

  pure def take(state: { used: int, count: int }, cost: int): { used: int, count: int } =
    { used: state.used + cost, count: state.count + 1 }

  action offer(costs: Set[int]): bool = {
    nondet cost = costs.oneOf()
    nondet accept = Set(true, false).oneOf()
    all {
      service' = cost,
      greedy' = if (greedy.used + cost <= deadline) take(greedy, cost) else greedy,
      alternative' = if (accept and alternative.used + cost <= deadline)
        take(alternative, cost) else alternative,
    }
  }

  action step = offer(Set(1, 2))
  action uniform = offer(Set(1))
  val onTime = greedy.used <= deadline and alternative.used <= deadline
  val mostCompleted = greedy.count >= alternative.count
}
