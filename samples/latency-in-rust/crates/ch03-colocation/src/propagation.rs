//! Minimum round-trip time imposed by distance.
//!
//! Light in a vacuum covers about 299,792 km/s. In optical fiber with a
//! refractive index of about 1.468 it covers about 204,000 km/s, roughly two
//! thirds as fast. Real paths are longer than the great circle and add
//! switching delay, so observed round trips sit above both floors.

/// Speed of light in a vacuum, km/s.
pub const VACUUM_KM_PER_S: f64 = 299_792.458;
/// Group index of standard single-mode fiber near 1550 nm.
pub const FIBER_REFRACTIVE_INDEX: f64 = 1.468;
const EARTH_RADIUS_KM: f64 = 6_371.0;

/// A city with latitude and longitude in degrees.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct City {
    pub name: &'static str,
    pub lat: f64,
    pub lon: f64,
}

pub const NEW_YORK: City = City {
    name: "New York",
    lat: 40.7128,
    lon: -74.0060,
};
pub const LONDON: City = City {
    name: "London",
    lat: 51.5074,
    lon: -0.1278,
};
pub const CAPE_TOWN: City = City {
    name: "Cape Town",
    lat: -33.9249,
    lon: 18.4241,
};
pub const SYDNEY: City = City {
    name: "Sydney",
    lat: -33.8688,
    lon: 151.2093,
};

/// Great-circle distance in kilometres (haversine formula).
pub fn great_circle_km(a: City, b: City) -> f64 {
    let (lat1, lat2) = (a.lat.to_radians(), b.lat.to_radians());
    let dlat = lat2 - lat1;
    let dlon = (b.lon - a.lon).to_radians();
    let h = (dlat / 2.0).sin().powi(2) + lat1.cos() * lat2.cos() * (dlon / 2.0).sin().powi(2);
    2.0 * EARTH_RADIUS_KM * h.sqrt().asin()
}

/// Round-trip time in milliseconds over `km` at `km_per_s`.
pub fn round_trip_ms(km: f64, km_per_s: f64) -> f64 {
    2.0 * km / km_per_s * 1e3
}

/// Speed of light in fiber, km/s.
pub fn fiber_km_per_s() -> f64 {
    VACUUM_KM_PER_S / FIBER_REFRACTIVE_INDEX
}

#[cfg(test)]
mod tests {
    use super::*;

    fn close(actual: f64, expected: f64, tolerance: f64) -> bool {
        (actual - expected).abs() <= tolerance
    }

    #[test]
    fn new_york_london_vacuum_floor_matches_the_book() {
        let km = great_circle_km(NEW_YORK, LONDON);
        assert!(close(km, 5_570.0, 10.0), "{km}");
        // Figure 3.2: 19 ms one way in a vacuum, 38 ms round trip.
        assert!(close(round_trip_ms(km, VACUUM_KM_PER_S), 37.2, 0.3));
    }

    #[test]
    fn the_intro_example_is_fiber_speed() {
        // 6,000 km adding 60 ms per round trip is about 200,000 km/s, the speed in fiber.
        assert!(close(round_trip_ms(6_000.0, fiber_km_per_s()), 58.8, 0.3));
    }

    #[test]
    fn southern_routes_are_longer() {
        let cape_town = great_circle_km(LONDON, CAPE_TOWN);
        let sydney = great_circle_km(LONDON, SYDNEY);
        assert!(close(cape_town, 9_670.0, 30.0), "{cape_town}");
        assert!(close(sydney, 16_990.0, 30.0), "{sydney}");
    }
}
