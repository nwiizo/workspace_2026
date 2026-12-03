//! An e-commerce product page API, built naively on purpose and then improved
//! one step at a time.
//!
//! - [`data`]: the SQLite schema and generated catalog.
//! - [`db`]: the database, either one TCP hop away or embedded in-process.
//! - [`reco`]: a separate recommendation service with an occasional slow reply.
//! - [`api`]: `GET /products/{id}`, the page every step measures.

pub mod api;
pub mod data;
pub mod db;
pub mod reco;
