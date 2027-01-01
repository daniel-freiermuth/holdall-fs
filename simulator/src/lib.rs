//! Runs the core with a simulated disk, network and users. Every run is
//! decided by its seed, so a failure can be repeated exactly.

mod disk;
mod foreign;
mod hostile_client;
mod hostile_server;
mod rng;
mod run;
mod seeds;
mod tables;

pub use disk::{Crash, Job, PART, SimDisk, ask, compare_parts, handle, sync, work};
pub use foreign::{FOREIGN, answer_to_client, message_to_server};
pub use hostile_client::hostile_client;
pub use hostile_server::hostile_server;
pub use rng::Rng;
pub use run::{Config, SERVER_LIMITS, Stats, client_limits, run};
pub use seeds::for_each_seed;
pub use tables::{ClientTables, ServerTables, Tables};
