//! Minimal server: exchanges changes with clients and hands out content.
//!
//! There is no encryption yet, so it must only listen on this machine or
//! inside a VPN.

pub mod devices;
mod disk;

use axum::Router;
use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::routing::post;
use disk::Disk;
use fileserver_core::protocol::{Envelope, Id, ReadRequest, Reply};
use fileserver_core::server::{Limits, Server};
use std::fs::File;
use std::io;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

const MAX_REQUEST: usize = 32 * 1024 * 1024;
const MAX_READ: u64 = 1024 * 1024;

struct App {
    folder: PathBuf,
    id: Id,
    core: Mutex<(Server, Disk)>,
}

type Answer<T> = Result<T, StatusCode>;

fn broken(e: io::Error) -> StatusCode {
    eprintln!("request failed: {e}");
    StatusCode::INTERNAL_SERVER_ERROR
}

fn start(disk: &mut Disk) -> io::Result<Server> {
    Server::start(disk, Limits::default()).map_err(|_| io::Error::other("the database can't be read"))
}

impl App {
    fn device(&self, headers: &HeaderMap) -> Answer<u32> {
        let token = headers.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()?.strip_prefix("Bearer "));
        devices::find(&self.folder, token.unwrap_or_default()).map_err(broken)?.ok_or(StatusCode::UNAUTHORIZED)
    }

    fn exchange(&self, device: u32, body: &[u8]) -> Answer<Vec<u8>> {
        let envelope: Envelope = postcard::from_bytes(body).map_err(|_| StatusCode::BAD_REQUEST)?;
        let mut core = self.core.lock().expect("a request has crashed");
        let (server, disk) = &mut *core;
        let reply: Reply = match server.exchange(disk, self.id, true, device, envelope) {
            Ok(reply) => reply,
            Err(_) => {
                // Memory and disk may differ now; only the disk counts.
                *server = start(disk).unwrap_or_else(|e| {
                    eprintln!("{e}");
                    std::process::exit(1)
                });
                return Err(StatusCode::INTERNAL_SERVER_ERROR);
            }
        };
        postcard::to_stdvec(&reply).map_err(|e| broken(io::Error::other(e)))
    }

    fn read(&self, body: &[u8]) -> Answer<Vec<u8>> {
        let request: ReadRequest = postcard::from_bytes(body).map_err(|_| StatusCode::BAD_REQUEST)?;
        let path = {
            let core = self.core.lock().expect("a request has crashed");
            if !core.0.has_version(request.node, request.content) {
                return Err(StatusCode::NOT_FOUND);
            }
            core.1.path(request.content)
        };
        let len = request.content.size.saturating_sub(request.offset).min(MAX_READ);
        let mut bytes = vec![0; len as usize];
        let file = File::open(path).map_err(broken)?;
        file.read_exact_at(&mut bytes, request.offset).map_err(broken)?;
        Ok(bytes)
    }
}

async fn blocking(work: impl FnOnce() -> Answer<Vec<u8>> + Send + 'static) -> Answer<Vec<u8>> {
    tokio::task::spawn_blocking(work).await.unwrap_or(Err(StatusCode::INTERNAL_SERVER_ERROR))
}

async fn exchange(State(app): State<Arc<App>>, headers: HeaderMap, body: Bytes) -> Answer<Vec<u8>> {
    blocking(move || app.exchange(app.device(&headers)?, &body)).await
}

async fn read(State(app): State<Arc<App>>, headers: HeaderMap, body: Bytes) -> Answer<Vec<u8>> {
    blocking(move || {
        app.device(&headers)?;
        app.read(&body)
    })
    .await
}

/// Serves until the process ends.
pub async fn serve(folder: &Path, listener: tokio::net::TcpListener) -> io::Result<()> {
    let mut disk = Disk::open(folder)?;
    let id = disk.identity()?;
    let server = start(&mut disk)?;
    let app = Arc::new(App { folder: folder.to_owned(), id, core: Mutex::new((server, disk)) });
    let router = Router::new()
        .route("/exchange", post(exchange))
        .route("/read", post(read))
        .layer(DefaultBodyLimit::max(MAX_REQUEST))
        .with_state(app);
    axum::serve(listener, router).await
}
