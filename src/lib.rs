//! Pure-Rust PDF engine (`pdf`) and minimal PNG encoder (`png`).
//!
//! Built with `--no-default-features`, this library compiles cleanly to
//! `wasm32-unknown-unknown` with only `std` and `unicode-normalization`.

pub mod pdf;
pub mod png;

#[cfg(feature = "desktop")]
pub mod sign;
#[cfg(feature = "desktop")]
pub mod sign_font;
#[cfg(feature = "desktop")]
pub mod sys;
