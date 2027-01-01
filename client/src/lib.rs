//! The client: a normal folder whose files live on the server.

mod cache;
mod disk;
mod download;
mod files;
mod folder;
mod jobs;
mod line;
mod network;
mod programs;
mod recovery;
mod remote;
mod status;
mod sync;
mod upload;

pub use cache::{Policy, parse_size};
pub use files::Shared;
pub use folder::mount;
pub use remote::Remote;
pub use status::{Status, ask as ask_status};
