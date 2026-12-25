//! All decisions about pending changes, conflicts and recovery.
//!
//! Nothing here touches a real disk, network or clock: storage goes through
//! the traits in [`disk`], and the network is plain [`protocol`] values.

// Must be flawless, see "Quality" in design.md. Nothing may crash by accident;
// where something can't happen, `expect` says why.
#![cfg_attr(
    not(test),
    warn(
        clippy::unwrap_used,
        clippy::indexing_slicing,
        clippy::string_slice,
        clippy::panic,
        clippy::unreachable,
        clippy::wildcard_enum_match_arm,
        clippy::let_underscore_must_use
    )
)]

#[cfg(not(target_pointer_width = "64"))]
compile_error!("sizes of files would not fit into memory addresses");

pub mod client;
mod columns;
pub mod disk;
pub mod parts;
pub mod places;
pub mod protocol;
pub mod server;
