//! All decisions about pending changes, conflicts and recovery.
//!
//! Nothing here touches a real disk, network or clock: storage goes through
//! the traits in [`disk`], and the network is plain [`protocol`] values.

pub mod client;
mod columns;
pub mod disk;
pub mod parts;
pub mod places;
pub mod protocol;
pub mod server;
