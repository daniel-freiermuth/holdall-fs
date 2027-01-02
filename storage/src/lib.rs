//! Storage on a real disk, shared by client and server.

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

mod client;
mod contents;
mod database;
mod nodes;
mod server;

pub use contents::{Contents, content_name, create_new, has_one_name, hash_file, hash_tree, parse_name};
pub use database::{Db, Journal, Reader, Write};
