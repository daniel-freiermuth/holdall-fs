//! The client: a normal folder whose files live on the server.

mod disk;
mod download;
mod files;
mod folder;
mod remote;
mod status;
mod sync;

pub use files::Shared;
pub use folder::mount;
pub use remote::Remote;
