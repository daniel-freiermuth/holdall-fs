//! Minimal server: exchanges changes with clients and hands out content.
//!
//! There is no encryption yet, so it must only listen on this machine or
//! inside a VPN.

pub mod devices;
mod disk;
mod trees;

use axum::Router;
use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::middleware::{Next, from_fn};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use disk::Disk;
use fileserver_core::disk::{Database, ServerLists};
use fileserver_core::parts;
use fileserver_core::protocol::{Envelope, Id, PROTOCOL, PROTOCOL_HEADER, ReadRequest, Reply};
use fileserver_core::server::{Limits, Server};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// Higher levels take longer and save almost nothing here.
const COMPRESSION: i32 = 3;
const MAX_REQUEST: usize = 32 * 1024 * 1024;

struct App {
    folder: PathBuf,
    id: Id,
    core: Mutex<Server<Disk>>,
}

type Answer<T> = Result<T, StatusCode>;

fn broken(e: io::Error) -> StatusCode {
    eprintln!("request failed: {e}");
    StatusCode::INTERNAL_SERVER_ERROR
}

impl App {
    fn device(&self, headers: &HeaderMap) -> Answer<u32> {
        let token = headers.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()?.strip_prefix("Bearer "));
        devices::find(&self.folder, token.unwrap_or_default()).map_err(broken)?.ok_or(StatusCode::UNAUTHORIZED)
    }

    fn exchange(&self, device: u32, body: &[u8]) -> Answer<Vec<u8>> {
        let envelope: Envelope = postcard::from_bytes(body).map_err(|_| StatusCode::BAD_REQUEST)?;
        let reply: Reply = {
            let mut server = self.core.lock().expect("a request has crashed");
            match server.exchange(self.id, true, device, envelope) {
                Ok(reply) => reply,
                Err(_) => {
                    // Memory and disk may differ now; only the disk counts.
                    if server.restart().is_err() {
                        std::process::exit(1);
                    }
                    return Err(StatusCode::INTERNAL_SERVER_ERROR);
                }
            }
        };
        let bytes = postcard::to_stdvec(&reply).map_err(|e| broken(io::Error::other(e)))?;
        zstd::bulk::compress(&bytes, COMPRESSION).map_err(broken)
    }

    fn read(&self, body: &[u8]) -> Answer<Vec<u8>> {
        let request: ReadRequest = postcard::from_bytes(body).map_err(|_| StatusCode::BAD_REQUEST)?;
        if request.part >= parts::count(request.content.size) {
            return Err(StatusCode::NOT_FOUND);
        }
        let (path, trees) = {
            let server = self.core.lock().expect("a request has crashed");
            if !server.disk.lists().has_version(request.node, request.content) {
                return Err(StatusCode::NOT_FOUND);
            }
            (server.disk.path(request.content), server.disk.trees.clone())
        };
        let part = trees.read_part(&path, request.content, request.part).map_err(broken)?;
        postcard::to_stdvec(&part).map_err(|e| broken(io::Error::other(e)))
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

/// Refuses clients of another version before anything of theirs is read.
async fn check_protocol(request: Request, next: Next) -> Response {
    let version = request.headers().get(PROTOCOL_HEADER).and_then(|v| v.to_str().ok()?.parse().ok());
    let mut response =
        if version == Some(PROTOCOL) { next.run(request).await } else { StatusCode::UPGRADE_REQUIRED.into_response() };
    response.headers_mut().insert(PROTOCOL_HEADER, HeaderValue::from(PROTOCOL));
    response
}

/// Serves until the process ends.
pub async fn serve(folder: &Path, listener: tokio::net::TcpListener) -> io::Result<()> {
    let mut disk = Disk::open(folder)?;
    let id = disk.identity()?;
    let server = Server::start(disk, Limits::default());
    let server = server.map_err(|_| io::Error::other("the database can't be read"))?;
    let app = Arc::new(App { folder: folder.to_owned(), id, core: Mutex::new(server) });
    let router = Router::new()
        .route("/exchange", post(exchange))
        .route("/read", post(read))
        .layer(DefaultBodyLimit::max(MAX_REQUEST))
        .layer(from_fn(check_protocol))
        .with_state(app);
    axum::serve(listener, router).await
}
