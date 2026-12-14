// A FIFO partition at time 0 already has 1 ms of work. Two requests
// arrive together. Both need 1 ms and have an end-to-end budget of 2 ms.
module admission {
  pure val clients = Set("A", "B")
  pure val budget = 2
  var waiting: Set[str]
  var checked: Set[str]
  var freeAt: int

  action init = all {
    waiting' = clients, checked' = Set(), freeAt' = 1,
  }

  // A client retains permission to enqueue after observing a free slot.
  action check(c: str): bool = all {
    c.in(waiting), waiting' = waiting.exclude(Set(c)),
    checked' = if (freeAt + 1 <= budget) checked.union(Set(c)) else checked,
    freeAt' = freeAt,
  }
  action enqueue(c: str): bool = all {
    c.in(checked), checked' = checked.exclude(Set(c)),
    waiting' = waiting, freeAt' = freeAt + 1,
  }
  action offer(c: str): bool = all {
    c.in(waiting), waiting' = waiting.exclude(Set(c)), checked' = checked,
    freeAt' = if (freeAt + 1 <= budget) freeAt + 1 else freeAt,
  }
  action done = all {
    waiting == Set(), checked == Set(),
    waiting' = waiting, checked' = checked, freeAt' = freeAt,
  }
  action splitCheck = any {
    done,
    nondet c = clients.oneOf()
    any { check(c), enqueue(c) },
  }
  action step = any {
    done,
    nondet c = clients.oneOf()
    offer(c),
  }

  // With simultaneous arrivals, the last completion is the largest latency.
  val onTime = freeAt <= budget

  run staleSlotTest = init.then(check("A")).then(check("B"))
    .then(enqueue("A")).then(enqueue("B")).expect(freeAt == 3 and not(onTime))
  run atomicSlotTest = init.then(offer("A")).then(offer("B"))
    .expect(waiting == Set() and freeAt == 2 and onTime)
}
