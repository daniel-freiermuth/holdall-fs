//! Storage on a real disk, shared by client and server.

mod client;
mod contents;
mod database;
mod nodes;
mod server;

pub use contents::{Contents, hash_file};
pub use database::Db;
