//! Component wrapper for the shared, pure saved-message assembler.

#[cfg(feature = "component")]
mod component;

pub use tobkiri_pack_saved_messages::{Error, build};
