use clap::{Parser, Subcommand};
use std::io;
use std::net::SocketAddr;
use std::path::PathBuf;

#[derive(Parser)]
struct Args {
    /// Folder with the database and all content.
    #[arg(long)]
    data: PathBuf,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Add a device and print its token.
    AddDevice { name: String },
    /// Run the server. It doesn't encrypt; that's up to a reverse proxy on the
    /// same machine.
    Serve {
        #[arg(long, default_value = "127.0.0.1:7070")]
        listen: SocketAddr,
    },
}

#[tokio::main]
async fn main() -> io::Result<()> {
    let args = Args::parse();
    match args.command {
        Command::AddDevice { name } => println!("{}", fileserver_server::devices::add(&args.data, &name)?),
        Command::Serve { listen } => {
            let listener = tokio::net::TcpListener::bind(listen).await?;
            eprintln!("listening on {}", listener.local_addr()?);
            fileserver_server::serve(&args.data, listener).await?;
        }
    }
    Ok(())
}
