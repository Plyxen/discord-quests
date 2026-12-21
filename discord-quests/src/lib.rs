//! Discord Quests, a quest board for Sunbird with optional quest automation (off by default).

pub mod model;

#[cfg(target_arch = "wasm32")]
mod plugin;
