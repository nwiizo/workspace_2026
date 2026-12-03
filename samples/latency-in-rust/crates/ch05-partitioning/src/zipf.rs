//! Zipf distribution over ranks `0..n`: rank `k` is drawn with probability
//! proportional to `1 / (k + 1)^s`.

use rand::Rng;

pub struct Zipf {
    cumulative: Vec<f64>,
}

impl Zipf {
    pub fn new(n: usize, s: f64) -> Self {
        let mut total = 0.0;
        let cumulative = (1..=n.max(1))
            .map(|rank| {
                total += 1.0 / (rank as f64).powf(s);
                total
            })
            .collect::<Vec<_>>();
        let cumulative = cumulative.into_iter().map(|c| c / total).collect();
        Self { cumulative }
    }

    /// Probability of rank `k`.
    pub fn probability(&self, k: usize) -> f64 {
        let previous = if k == 0 { 0.0 } else { self.cumulative[k - 1] };
        self.cumulative.get(k).map_or(0.0, |c| c - previous)
    }

    pub fn sample(&self, rng: &mut impl Rng) -> usize {
        let u: f64 = rng.random();
        self.cumulative
            .partition_point(|&c| c < u)
            .min(self.cumulative.len() - 1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rand::SeedableRng;
    use rand::rngs::StdRng;

    #[test]
    fn top_rank_share_matches_the_harmonic_number() {
        // s = 1, n = 100,000: H_n ≈ 12.09, so rank 0 carries about 8.3%.
        let zipf = Zipf::new(100_000, 1.0);
        assert!((zipf.probability(0) - 1.0 / 12.09).abs() < 1e-3);
        let mut rng = StdRng::seed_from_u64(1);
        let hits = (0..100_000).filter(|_| zipf.sample(&mut rng) == 0).count();
        assert!((hits as f64 / 100_000.0 - zipf.probability(0)).abs() < 0.005);
    }
}
