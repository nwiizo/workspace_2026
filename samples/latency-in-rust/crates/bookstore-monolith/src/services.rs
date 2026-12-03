//! The services the store calls over HTTP: the recommendation engine, the
//! payment gateway, the warehouse that ships orders, and the logistics system
//! that estimates delivery dates (the checkout trace of Latency 10.7.1).
//!
//! All four run in one local HTTP server. Each answers after a delay drawn
//! from its [`Profile`]: usually the base delay, sometimes a much longer one,
//! the shape of a dependency with tail latency (Latency 2.2).

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::{Path, State};
use axum::routing::{get, post};
use axum::{Json, Router};
use rand::Rng;
use serde::{Deserialize, Serialize};

use crate::catalog::BOOKS;

/// Latency of one service.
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
pub fn related(book: u64) -> Vec<u64> {
    (1..=5).map(|k| (book * 7 + k * 101) % BOOKS + 1).collect()
}

#[derive(Debug, Serialize, Deserialize)]
pub struct PaymentRequest {
    pub customer: u64,
    pub amount_cents: i64,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Payment {
    pub authorized: bool,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ShipmentRequest {
    pub order_ids: Vec<i64>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct DeliveryEstimate {
    pub days: u32,
}

/// Starts the services on an ephemeral loopback port.
pub async fn serve(profiles: Profiles) -> std::io::Result<SocketAddr> {
    let app = Router::new()
        .route("/recommendations/{book}", get(recommend))
        .route("/payments", post(pay))
        .route("/shipments", post(ship))
        .route("/delivery-estimates/{customer}", get(estimate))
        .with_state(Arc::new(profiles));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    tokio::spawn(async move { axum::serve(listener, app).await });
    Ok(addr)
}

async fn recommend(State(p): State<Arc<Profiles>>, Path(book): Path<u64>) -> Json<Vec<u64>> {
    p.recommendations.wait().await;
    Json(related(book))
}

async fn pay(State(p): State<Arc<Profiles>>, Json(_): Json<PaymentRequest>) -> Json<Payment> {
    p.payments.wait().await;
    Json(Payment { authorized: true })
}

async fn ship(State(p): State<Arc<Profiles>>, Json(_): Json<ShipmentRequest>) -> Json<bool> {
    p.warehouse.wait().await;
    Json(true)
}

async fn estimate(
    State(p): State<Arc<Profiles>>,
    Path(customer): Path<u64>,
) -> Json<DeliveryEstimate> {
    p.logistics.wait().await;
    Json(DeliveryEstimate {
        days: 2 + (customer % 4) as u32,
    })
}

#[derive(Debug, thiserror::Error)]
pub enum ServiceError {
    #[error("{service} request failed: {source}")]
    Http {
        service: &'static str,
        source: reqwest::Error,
    },
    #[error("payment was declined")]
    Declined,
}

/// HTTP client for the services.
#[derive(Clone)]
pub struct Services {
    http: reqwest::Client,
    base_url: String,
}

impl Services {
    pub fn new(addr: SocketAddr) -> Result<Self, reqwest::Error> {
        let http = reqwest::Client::builder().no_proxy().build()?;
        Ok(Self {
            http,
            base_url: format!("http://{addr}"),
        })
    }

    async fn call<T: serde::de::DeserializeOwned>(
        service: &'static str,
        request: reqwest::RequestBuilder,
    ) -> Result<T, ServiceError> {
        let http = |source| ServiceError::Http { service, source };
        request
            .send()
            .await
            .and_then(reqwest::Response::error_for_status)
            .map_err(http)?
            .json()
            .await
            .map_err(http)
    }

    pub async fn recommend(&self, book: u64) -> Result<Vec<u64>, ServiceError> {
        let url = format!("{}/recommendations/{book}", self.base_url);
        Self::call("recommendations", self.http.get(url)).await
    }

    pub async fn authorize_payment(
        &self,
        customer: u64,
        amount_cents: i64,
    ) -> Result<(), ServiceError> {
        let url = format!("{}/payments", self.base_url);
        let request = self.http.post(url).json(&PaymentRequest {
            customer,
            amount_cents,
        });
        let payment: Payment = Self::call("payments", request).await?;
        if payment.authorized {
            Ok(())
        } else {
            Err(ServiceError::Declined)
        }
    }

    pub async fn request_shipment(&self, order_ids: Vec<i64>) -> Result<(), ServiceError> {
        let url = format!("{}/shipments", self.base_url);
        let request = self.http.post(url).json(&ShipmentRequest { order_ids });
        Self::call::<bool>("warehouse", request).await.map(|_| ())
    }

    pub async fn delivery_estimate(&self, customer: u64) -> Result<u32, ServiceError> {
        let url = format!("{}/delivery-estimates/{customer}", self.base_url);
        let estimate: DeliveryEstimate = Self::call("logistics", self.http.get(url)).await?;
        Ok(estimate.days)
    }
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
