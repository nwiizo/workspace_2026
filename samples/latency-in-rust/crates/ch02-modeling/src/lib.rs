//! Chapter 2 models and the stalling server used by the measurement binaries.
//!
//! - [`little`]: Little's law and the step-by-step queue of figures 2.2 and 2.3.
//! - [`amdahl`]: Amdahl's law and the order-endpoint example.
//! - [`fanout`]: tail latency under parallel and quorum accumulation.
//! - [`stall_server`]: a loopback server with periodic pauses, for coordinated omission.

pub mod amdahl;
pub mod fanout;
pub mod little;
pub mod stall_server;
