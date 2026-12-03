//! Speed-of-light floors for the round trips quoted in section 3.2.1.
//!
//! ```sh
//! cargo run -p ch03-colocation --bin propagation
//! ```

use ch03_colocation::propagation::{
    CAPE_TOWN, City, LONDON, NEW_YORK, SYDNEY, VACUUM_KM_PER_S, fiber_km_per_s, great_circle_km,
    round_trip_ms,
};

/// (from, to, round trip the book quotes in ms)
const ROUTES: [(City, City, f64); 3] = [
    (NEW_YORK, LONDON, 60.0),
    (LONDON, CAPE_TOWN, 160.0),
    (LONDON, SYDNEY, 250.0),
];

fn main() {
    println!(
        "{:<22} {:>9} {:>11} {:>10} {:>9} {:>12}",
        "route", "km", "vacuum RTT", "fiber RTT", "book RTT", "book / fiber"
    );
    for (from, to, book_ms) in ROUTES {
        let km = great_circle_km(from, to);
        let fiber = round_trip_ms(km, fiber_km_per_s());
        println!(
            "{:<22} {km:>9.0} {:>8.1} ms {fiber:>7.1} ms {book_ms:>6.0} ms {:>12.2}",
            format!("{} - {}", from.name, to.name),
            round_trip_ms(km, VACUUM_KM_PER_S),
            book_ms / fiber,
        );
    }
    println!(
        "\nchapter intro: 6,000 km in fiber = {:.1} ms per round trip (book: 60 ms)",
        round_trip_ms(6_000.0, fiber_km_per_s())
    );
    println!(
        "rule of thumb: 1 ms of round trip per {:.0} km of fiber",
        fiber_km_per_s() / 2.0 / 1e3
    );
}
