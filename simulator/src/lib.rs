//! Runs the core with a simulated disk, network and users. Every run is
//! decided by its seed, so a failure can be repeated exactly.

mod disk;
mod rng;
mod run;
mod seeds;
mod tables;

pub use disk::{Crash, Job, PART, SimDisk, ask, compare_parts, handle, sync, work};
pub use rng::Rng;
pub use run::{Config, SERVER_LIMITS, Stats, client_limits, run};
pub use seeds::for_each_seed;
pub use tables::{ClientTables, ServerTables, Tables};
