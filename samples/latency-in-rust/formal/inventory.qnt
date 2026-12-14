// Two customers each try to buy the last copy. Payment and order creation succeed.
module inventory {
  pure val customers = Set("A", "B")
  var waiting: Set[str]
  var checked: Set[str]  // Read one copy in stock, but have not written back yet.
  var sold: Set[str]
  var stock: int

  action init = all {
    waiting' = customers, checked' = Set(), sold' = Set(), stock' = 1,
  }

  // Baseline: read before payment, then write the saved value (1) minus one.
  action readStock(c: str): bool = all {
    c.in(waiting),
    waiting' = waiting.exclude(Set(c)),
    checked' = if (stock > 0) checked.union(Set(c)) else checked,
    stock' = stock, sold' = sold,
  }
  action writeBack(c: str): bool = all {
    c.in(checked),
    checked' = checked.exclude(Set(c)), sold' = sold.union(Set(c)),
    stock' = 0, waiting' = waiting,
  }

  // Step 8: the stock test and decrement take effect in one database statement.
  action reserve(c: str): bool = all {
    c.in(waiting),
    waiting' = waiting.exclude(Set(c)), checked' = checked,
    stock' = if (stock > 0) stock - 1 else stock,
    sold' = if (stock > 0) sold.union(Set(c)) else sold,
  }

  action finished = all {
    waiting == Set(), checked == Set(),
    waiting' = waiting, checked' = checked, stock' = stock, sold' = sold,
  }
  action baseline = any {
    finished,
    nondet c = customers.oneOf()
    any { readStock(c), writeBack(c) },
  }
  action step = any {
    finished,
    nondet c = customers.oneOf()
    reserve(c),
  }

  val conserved = stock >= 0 and stock + sold.size() == 1

  run staleReadTest = init
    .then(readStock("A")).then(readStock("B"))
    .then(writeBack("A")).then(writeBack("B"))
    .expect(stock == 0 and sold == customers and not(conserved))

  run lastCopyTest = init
    .then(reserve("A")).then(reserve("B"))
    .expect(stock == 0 and sold == Set("A") and waiting == Set() and conserved)
}
