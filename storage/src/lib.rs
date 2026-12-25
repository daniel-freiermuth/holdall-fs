//! Storage on a real disk, shared by client and server.

mod contents;
mod database;

pub use contents::{Contents, hash_file};
pub use database::{Db, Row};
