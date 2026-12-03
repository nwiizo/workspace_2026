//! Chapter 3 models and servers.
//!
//! - [`propagation`]: the speed-of-light floor for round trips between cities (3.2.1).
//! - [`link`]: fetching many small resources over a link with a round-trip time
//!   and a bandwidth (1.5, and WPE chapter 7).
//! - [`sqlite_server`]: a SQLite database behind a loopback TCP socket, so the same
//!   query can run in-process or one network hop away (3.5, and R2R 1.7).

pub mod link;
pub mod propagation;
pub mod sqlite_server;
