//! Chapter 5 models: partitioning functions, skewed keys, and the queueing
//! delay a hot partition causes.
//!
//! - [`zipf`]: a Zipf sampler for skewed access.
//! - [`partition`]: key-range and key-hash partitioning.
//! - [`queues`]: one FIFO server per partition, simulated event by event.

pub mod partition;
pub mod queues;
pub mod zipf;
