pub mod config;
pub mod domain;
pub mod infra;
pub mod plugins;
pub mod service;

/// HTTP `User-Agent` header value derived from the crate version at compile time.
pub const USER_AGENT: &str = concat!("ddns-monitor/", env!("CARGO_PKG_VERSION"));
