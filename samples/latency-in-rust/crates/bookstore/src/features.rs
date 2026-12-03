//! Which improvements are switched on.
//!
//! Every service reads `BOOKSTORE_STEP` (default 0, the baseline) and switches
//! on each feature whose step is at or below it, so step 5 includes the
//! changes of steps 2 to 4. `BOOKSTORE_OFF` names features to leave off anyway
//! (comma separated), to measure one change of a step on its own.
//!
//! Changes of placement (a database next to its service, a second region) are
//! not features: they live in the Kubernetes manifests of each step.

use std::fmt;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Feature {
    /// Step 2 (Latency chapter 3): fetch in as few round trips as possible.
    /// The catalog returns a book's specifications, price, and reviews in one
    /// call and many summaries in another, and an order's rows are inserted
    /// with one statement.
    Batch,
    /// Step 3 (chapter 4): a customer reads their own writes. The checkout
    /// confirmation carries the commit's position in the write-ahead log, and
    /// a read-only region's order history waits until its replica has
    /// replayed that far (Latency 4.4.4).
    ReadYourWrites,
    /// Step 5 (chapter 6): the storefront caches catalog pages and summaries
    /// for 60 s and the best-seller list for 10 s. Stock and recommendations
    /// are not cached.
    Cache,
    /// Step 6 (chapter 7): indexes for a customer's orders and the pending
    /// ones, so neither query scans the table.
    Indexes,
    /// Step 6 (chapter 7): the catalog sends a book's review count, mean
    /// rating, and three best reviews, kept in a table, instead of every
    /// review for the storefront to summarize.
    ReviewSummary,
    /// Step 7 (chapter 8): page views counted with one atomic counter per
    /// book, ranked against a snapshot refreshed every second, instead of
    /// under one lock.
    LockFreeViews,
    /// Step 8 (chapter 9): independent calls run concurrently.
    Parallel,
    /// Step 8 (chapter 9): checkout reserves the stock with one conditional
    /// decrement before the payment, so no purchase is lost or oversold.
    ReserveStock,
    /// Step 9 (chapter 10): checkout answers once the order is recorded; the
    /// order processor asks the warehouse to ship and marks the orders
    /// shipped in one statement.
    DeferShipment,
    /// Step 9 (chapter 10): a second request to the recommendation engine
    /// when the first has not answered within 10 ms, and the page without
    /// recommendations after 50 ms.
    HedgeRecommendations,
    /// Step 10 (chapter 11): the storefront predicts the delivery date itself
    /// instead of asking the logistics system.
    PredictDelivery,
    /// Step 10 (chapter 11): a read-only region answers "added to cart" at
    /// once and forwards the write behind the answer; that customer's
    /// checkout waits for the forwarded writes first.
    OptimisticCart,
}

impl Feature {
    pub const ALL: [Self; 12] = [
        Self::Batch,
        Self::ReadYourWrites,
        Self::Cache,
        Self::Indexes,
        Self::ReviewSummary,
        Self::LockFreeViews,
        Self::Parallel,
        Self::ReserveStock,
        Self::DeferShipment,
        Self::HedgeRecommendations,
        Self::PredictDelivery,
        Self::OptimisticCart,
    ];

    /// The step that switches the feature on.
    pub fn step(self) -> u8 {
        match self {
            Self::Batch => 2,
            Self::ReadYourWrites => 3,
            Self::Cache => 5,
            Self::Indexes | Self::ReviewSummary => 6,
            Self::LockFreeViews => 7,
            Self::Parallel | Self::ReserveStock => 8,
            Self::DeferShipment | Self::HedgeRecommendations => 9,
            Self::PredictDelivery | Self::OptimisticCart => 10,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Batch => "batch",
            Self::ReadYourWrites => "read-your-writes",
            Self::Cache => "cache",
            Self::Indexes => "indexes",
            Self::ReviewSummary => "review-summary",
            Self::LockFreeViews => "lock-free-views",
            Self::Parallel => "parallel",
            Self::ReserveStock => "reserve-stock",
            Self::DeferShipment => "defer-shipment",
            Self::HedgeRecommendations => "hedge-recommendations",
            Self::PredictDelivery => "predict-delivery",
            Self::OptimisticCart => "optimistic-cart",
        }
    }

    fn bit(self) -> u32 {
        1 << (self as u32)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum FeatureError {
    #[error("BOOKSTORE_STEP={0:?} is not a step number")]
    Step(String),
    #[error("BOOKSTORE_OFF names unknown feature {0:?}")]
    Unknown(String),
}

/// The features on in one deployment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Features {
    step: u8,
    on: u32,
}

impl Features {
    /// Every feature of `step` and the steps before it.
    pub fn for_step(step: u8) -> Self {
        let on = Feature::ALL
            .iter()
            .filter(|f| f.step() <= step)
            .fold(0, |on, f| on | f.bit());
        Self { step, on }
    }

    pub fn without(self, feature: Feature) -> Self {
        Self {
            on: self.on & !feature.bit(),
            ..self
        }
    }

    pub fn has(self, feature: Feature) -> bool {
        self.on & feature.bit() != 0
    }

    /// Reads `BOOKSTORE_STEP` and `BOOKSTORE_OFF`.
    pub fn from_env() -> Result<Self, FeatureError> {
        let step = std::env::var("BOOKSTORE_STEP").unwrap_or_default();
        let off = std::env::var("BOOKSTORE_OFF").unwrap_or_default();
        Self::parse(&step, &off)
    }

    fn parse(step: &str, off: &str) -> Result<Self, FeatureError> {
        let step = step.trim();
        let number = if step.is_empty() {
            0
        } else {
            step.parse()
                .map_err(|_| FeatureError::Step(step.to_owned()))?
        };
        let mut features = Self::for_step(number);
        for name in off.split(',').map(str::trim).filter(|n| !n.is_empty()) {
            let feature = Feature::ALL
                .into_iter()
                .find(|f| f.name() == name)
                .ok_or_else(|| FeatureError::Unknown(name.to_owned()))?;
            features = features.without(feature);
        }
        Ok(features)
    }
}

impl fmt::Display for Features {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "step {}:", self.step)?;
        let mut any = false;
        for feature in Feature::ALL.into_iter().filter(|&x| self.has(x)) {
            write!(f, " {}", feature.name())?;
            any = true;
        }
        if !any {
            write!(f, " baseline")?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_step_includes_the_steps_before_it() {
        assert!(!Features::for_step(0).has(Feature::Batch));
        assert!(Features::for_step(2).has(Feature::Batch));
        assert!(!Features::for_step(2).has(Feature::Cache));
        let nine = Features::for_step(9);
        assert!(nine.has(Feature::Batch) && nine.has(Feature::HedgeRecommendations));
        assert!(!nine.has(Feature::PredictDelivery));
    }

    #[test]
    fn names_are_unique_and_bits_fit() {
        for (i, a) in Feature::ALL.iter().enumerate() {
            assert_eq!(*a as usize, i);
            assert!(Feature::ALL[i + 1..].iter().all(|b| a.name() != b.name()));
        }
        assert!(Feature::ALL.len() <= 32);
    }

    #[test]
    fn off_removes_one_feature() {
        let features = Features::parse("2", " batch ").unwrap();
        assert!(!features.has(Feature::Batch));
        assert_eq!(features.to_string(), "step 2: baseline");
        assert_eq!(
            Features::parse("", "").unwrap().to_string(),
            "step 0: baseline"
        );
    }

    #[test]
    fn rejects_unknown_names() {
        assert!(Features::parse("two", "").is_err());
        assert!(Features::parse("2", "teleport").is_err());
    }
}
