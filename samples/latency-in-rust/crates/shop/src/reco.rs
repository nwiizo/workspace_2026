//! A separate recommendation service: usually fast, occasionally very slow.
//!
//! `GET /reco/{id}` answers five related product ids after a base delay, or
//! after a long delay on a fraction of requests, the shape of a dependency
//! with tail latency (Latency 2.2).

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::extract::{Path, State};
use axum::routing::get;
use rand::Rng;

use crate::data::PRODUCTS;

/// Latency profile of the recommendation service.
#[derive(Debug, Clone, Copy)]
pub struct RecoProfile {
    pub base: Duration,
    pub slow_probability: f64,
    pub slow: Duration,
}

/// The five products recommended for `id`; deterministic so every step sees the same page.
pub fn related(id: u64) -> Vec<u64> {
    (1..=5).map(|k| (id * 7 + k * 101) % PRODUCTS + 1).collect()
}

/// Starts the service on an ephemeral loopback port.
pub async fn serve(profile: RecoProfile) -> std::io::Result<SocketAddr> {
    let app = Router::new()
        .route("/reco/{id}", get(recommend))
        .with_state(Arc::new(profile));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    tokio::spawn(async move { axum::serve(listener, app).await });
    Ok(addr)
}

async fn recommend(State(profile): State<Arc<RecoProfile>>, Path(id): Path<u64>) -> String {
    let slow = rand::rng().random::<f64>() < profile.slow_probability;
    tokio::time::sleep(if slow { profile.slow } else { profile.base }).await;
    serde_json::to_string(&related(id)).unwrap_or_default()
}

/// HTTP client for the service.
#[derive(Clone)]
pub struct RecoClient {
    http: reqwest::Client,
    base_url: String,
}

#[derive(Debug, thiserror::Error)]
pub enum RecoError {
    #[error("recommendation request failed: {0}")]
    Http(String),
}

impl RecoClient {
    pub fn new(addr: SocketAddr) -> Result<Self, RecoError> {
        let http = reqwest::Client::builder()
            .no_proxy()
            .build()
            .map_err(|e| RecoError::Http(e.to_string()))?;
        Ok(Self {
            http,
            base_url: format!("http://{addr}"),
        })
    }

    pub async fn recommend(&self, id: u64) -> Result<Vec<u64>, RecoError> {
        let body = self
            .http
            .get(format!("{}/reco/{id}", self.base_url))
            .send()
            .await
            .map_err(|e| RecoError::Http(e.to_string()))?
            .bytes()
            .await
            .map_err(|e| RecoError::Http(e.to_string()))?;
        serde_json::from_slice(&body).map_err(|e| RecoError::Http(e.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn related_products_are_valid_ids() {
        for id in [1, 777, PRODUCTS] {
            assert!(related(id).iter().all(|&r| (1..=PRODUCTS).contains(&r)));
        }
    }
}
