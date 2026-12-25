use clap::Parser;
use fileserver_client::{Remote, Shared, mount};
use std::path::PathBuf;
use std::sync::Arc;
use std::{fs, io};

/// Shows the files on the server as a normal folder.
///
/// The file `status` in the data folder tells what is still pending.
#[derive(Parser)]
struct Args {
    /// For example http://127.0.0.1:7070
    #[arg(long)]
    server: String,
    /// File with the token printed by the server's `add-device`.
    #[arg(long)]
    token_file: PathBuf,
    /// Folder for pending changes and the cache.
    #[arg(long)]
    data: PathBuf,
    mountpoint: PathBuf,
}

fn main() -> io::Result<()> {
    let args = Args::parse();
    let token = fs::read_to_string(&args.token_file)?;
    let remote = Remote::new(&args.server, token.trim())?;
    let shared = Arc::new(Shared::open(&args.data, remote)?);
    shared.check_first_start()?;
    shared.run_in_background();
    mount(shared.clone(), &args.mountpoint, |unmount| {
        ctrlc::set_handler(unmount).expect("set only once");
    })?;
    shared.end()
}
