//! Dynamic DNS updater for OVH `A` records.
//!
//! The DNS path (`ip`, `ovh`, `updater`) is plain blocking code; only the HTTP server and the
//! scheduler are async, on a single thread.

pub mod config;
pub mod http;
pub mod ip;
pub mod log;
pub mod ovh;
pub mod scheduler;
pub mod state;
pub mod updater;
pub mod util;

pub const USER_AGENT: &str = concat!("ovh-dns-updater-rust/", env!("CARGO_PKG_VERSION"));
