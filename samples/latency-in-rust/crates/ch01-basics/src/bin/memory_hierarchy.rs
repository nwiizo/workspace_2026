//! Measures dependent-load latency as the working set grows (table 1.1).
//!
//! ```sh
//! cargo run --release -p ch01-basics --bin memory_hierarchy
//! cargo run --release -p ch01-basics --bin memory_hierarchy -- --order sequential
//! ```

use std::error::Error;

use ch01_basics::pointer_chase::{Chain, LINE_BYTES, Order};
use latency_measure::flag;
use rand::SeedableRng;
use rand::rngs::StdRng;

fn main() -> Result<(), Box<dyn Error>> {
    let max_mib: usize = flag("max-mib", 256)?;
    let steps: usize = flag("steps", 1 << 24)?;
    let order = match flag("order", String::from("random"))?.as_str() {
        "random" => Order::Random,
        "sequential" => Order::Sequential,
        other => return Err(format!("--order must be random or sequential, got {other}").into()),
    };
    let mut rng = StdRng::seed_from_u64(0x1a7e);

    println!("order={order:?} line={LINE_BYTES}B steps={steps}");
    println!("{:>12} {:>12}", "working set", "ns/load");
    let mut bytes = 8 * 1024;
    while bytes <= max_mib * 1024 * 1024 {
        let chain = Chain::new(bytes, order, &mut rng);
        let nanos = chain.nanos_per_load(steps);
        println!("{:>12} {nanos:>12.2}", human_bytes(bytes));
        bytes *= 2;
    }

    println!("\nTable 1.1 reference: L1 1 ns, LLC 10 ns, DRAM 100 ns");
    Ok(())
}

fn human_bytes(bytes: usize) -> String {
    if bytes >= 1024 * 1024 {
        format!("{}MiB", bytes / (1024 * 1024))
    } else {
        format!("{}KiB", bytes / 1024)
    }
}
