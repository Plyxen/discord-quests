//! Quest Companion, a read-only quest board for Sunbird.

pub mod model;

#[cfg(target_arch = "wasm32")]
mod plugin;
