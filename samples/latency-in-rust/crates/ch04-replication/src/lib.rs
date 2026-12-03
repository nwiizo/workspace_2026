//! Chapter 4 models and a small replicated key-value store.
//!
//! - [`nines`]: downtime allowed by an availability target (table 4.1).
//! - [`quorum`]: write latency when a primary waits for some of its replicas.
//! - [`kv`]: a primary that pushes writes to replicas over loopback TCP and
//!   acknowledges after zero, a quorum, or all replica acknowledgements.

pub mod kv;
pub mod nines;
pub mod quorum;
