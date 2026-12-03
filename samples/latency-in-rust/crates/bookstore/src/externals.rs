//! Stand-ins for systems the store calls but does not own: the recommendation
//! engine, the payment gateway, the warehouse that ships orders, and the
//! logistics system that estimates delivery dates.
//!
//! Each answers after a delay drawn from its [`Profile`]: usually the base
//! delay, sometimes a much longer one, the shape of a dependency with tail
//! latency (Latency 2.2). The delays are assumptions of this sample, not
//! numbers from the book.

use std::sync::Arc;
use std::time::Duration;

use axum::extract::{Path, State};
use axum::routing::{get, post};
use axum::{Json, Router};
use rand::Rng;

use crate::model::{Authorization, BOOKS, DeliveryEstimate, Payment, Shipment};

#[derive(Debug, Clone, Copy)]
pub struct Profile {
    pub base: Duration,
    pub slow_probability: f64,
    pub slow: Duration,
}

impl Profile {
    pub fn steady(base: Duration) -> Self {
        Self {
            base,
            slow_probability: 0.0,
            slow: base,
        }
    }

    async fn wait(&self) {
        let slow = rand::rng().random::<f64>() < self.slow_probability;
        tokio::time::sleep(if slow { self.slow } else { self.base }).await;
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Profiles {
    pub recommendations: Profile,
    pub payments: Profile,
    pub warehouse: Profile,
    pub logistics: Profile,
}

/// The five books recommended with `book`; deterministic so every step sees the same page.
pub fn related(book: i64) -> Vec<i64> {
    (1..=5).map(|k| (book * 7 + k * 101) % BOOKS + 1).collect()
}

pub fn router(profiles: Profiles) -> Router {
    Router::new()
        .route("/recommendations/{book}", get(recommend))
        .route("/payments", post(pay))
        .route("/shipments", post(ship))
        .route("/delivery-estimates/{customer}", get(estimate))
        .with_state(Arc::new(profiles))
}

async fn recommend(State(p): State<Arc<Profiles>>, Path(book): Path<i64>) -> Json<Vec<i64>> {
    p.recommendations.wait().await;
    Json(related(book))
}

async fn pay(State(p): State<Arc<Profiles>>, Json(_): Json<Payment>) -> Json<Authorization> {
    p.payments.wait().await;
    Json(Authorization { authorized: true })
}

async fn ship(State(p): State<Arc<Profiles>>, Json(_): Json<Shipment>) -> Json<bool> {
    p.warehouse.wait().await;
    Json(true)
}

async fn estimate(
    State(p): State<Arc<Profiles>>,
    Path(customer): Path<i64>,
) -> Json<DeliveryEstimate> {
    p.logistics.wait().await;
    Json(DeliveryEstimate {
        days: delivery_days(customer),
    })
}

/// Days until an order for `customer` arrives: what the logistics system
/// answers, and what the storefront predicts from step 10. The stand-in is
/// deterministic, so the prediction is never wrong here; a real one would be
/// corrected once the logistics system answers (Latency 11.4.3).
pub fn delivery_days(customer: i64) -> u32 {
    2 + u32::try_from(customer.rem_euclid(4)).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn related_books_are_valid_ids() {
        for book in [1, 777, BOOKS] {
            assert!(related(book).iter().all(|&r| (1..=BOOKS).contains(&r)));
        }
    }
}
