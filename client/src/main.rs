use clap::{Parser, Subcommand};
use holdall_client::{Policy, Remote, Shared, ask_status, mount, parse_size};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;
use std::{fs, io, process};

/// Less than what the system usually grants when the session ends.
const TIME_TO_FINISH: Duration = Duration::from_secs(5);

/// Shows the files on the server as a normal folder.
#[derive(Parser)]
struct Args {
    /// Folder for pending changes and the cache.
    #[arg(long)]
    data: PathBuf,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Show the folder until this program is ended.
    Mount {
        /// For example <http://127.0.0.1:7070>
        #[arg(long)]
        server: String,
        /// File with the token printed by the server's `add-device`.
        #[arg(long)]
        token_file: PathBuf,
        /// How much downloaded content to keep. Pending changes don't count.
        #[arg(long, value_parser = parse_size, default_value = "100G")]
        cache_size: u64,
        /// Remove downloaded content if less than this is free on the disk.
        #[arg(long, value_parser = parse_size, default_value = "5G")]
        keep_free: u64,
        /// After how many seconds to upload changes to files that stay open,
        /// such as logs. Longer for those above 100 MB. Needs a disk with
        /// instant copies, such as Btrfs or XFS.
        #[arg(long, default_value_t = 600)]
        upload_open_after: u64,
        mountpoint: PathBuf,
    },
    /// Tell whether everything is safely on the server. Only then, the exit
    /// code is 0.
    Status,
}

fn show(data: &Path, remote: Remote, policy: Policy, pause: Duration, mountpoint: &Path) -> io::Result<()> {
    let shared = Arc::new(Shared::open(data, remote, policy, pause)?);
    shared.check_first_start()?;
    shared.run_in_background();
    let ending = shared.clone();
    mount(shared.clone(), mountpoint, |mut unmount| {
        let end = move || {
            // While someone uses the folder, this only hides it, and `mount`
            // would return after the last one has left.
            unmount();
            ending.wait_for_writers(TIME_TO_FINISH);
            process::exit(match ending.end() {
                Ok(()) => 0,
                Err(e) => {
                    eprintln!("not everything could be made durable: {e}");
                    1
                }
            });
        };
        ctrlc::set_handler(end).expect("set only once");
    })?;
    shared.end()
}

fn main() -> io::Result<ExitCode> {
    let args = Args::parse();
    match args.command {
        Command::Mount { server, token_file, cache_size, keep_free, upload_open_after, mountpoint } => {
            let token = fs::read_to_string(token_file)?;
            let remote = Remote::new(&server, token.trim())?;
            let policy = Policy { max_size: cache_size, keep_free };
            show(&args.data, remote, policy, Duration::from_secs(upload_open_after), &mountpoint)?;
            Ok(ExitCode::SUCCESS)
        }
        Command::Status => {
            let Some(status) = ask_status(&args.data)? else {
                println!("Not running. Changes that are still pending are uploaded once the client runs again.");
                return Ok(ExitCode::FAILURE);
            };
            print!("{}", status.text);
            Ok(if status.safe { ExitCode::SUCCESS } else { ExitCode::FAILURE })
        }
    }
}
