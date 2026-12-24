//! All decisions about pending changes, conflicts and recovery.
//!
//! Nothing here touches a real disk, network or clock: storage goes through
//! [`disk::Disk`], and the network is plain [`protocol`] values.

pub mod client;
pub mod disk;
pub mod protocol;
pub mod server;
