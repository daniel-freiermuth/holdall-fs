//! Minimal server: exchanges changes with clients and hands out content.
//!
//! There is no encryption yet, so it must only listen on this machine or
//! inside a VPN.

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
use fileserver_core::protocol::{
    self as protocol, Envelope, Id, LONGEST_WAIT, PROTOCOL, PROTOCOL_HEADER, ReadRequest, Reply, Seq, WaitRequest,
};
use fileserver_core::server::{Limits, Server};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use tokio::sync::watch;
use tokio::time::timeout;

/// Higher levels take longer and save almost nothing here.
const COMPRESSION: i32 = 3;
/// Answers with lists are large. Clients need at most three at once.
const MAX_LISTS: usize = 8;
const MAX_REQUEST: usize = 32 * 1024 * 1024;

struct App {
    folder: PathBuf,
    id: Id,
    core: Mutex<Server<Disk>>,
    /// The number of the last change. Whoever waits for it needs neither the
    /// lock nor the database.
    last_change: watch::Sender<Seq>,
}

type Answer<T> = Result<T, StatusCode>;

fn broken(e: io::Error) -> StatusCode {
    eprintln!("request failed: {e}");
    StatusCode::INTERNAL_SERVER_ERROR
}

fn is_list(request: &protocol::Request) -> bool {
    use protocol::Request::{Feed, Folder, Name};
    matches!(request, Feed { .. } | Folder { .. } | Name { .. })
}

impl App {
    /// A crashed request must not take the others down. It may have left the
    /// memory half changed, but never the disk, so everything is read again.
    fn core(&self) -> MutexGuard<'_, Server<Disk>> {
        self.core.lock().unwrap_or_else(|poisoned| {
            eprintln!("a request has crashed; starting again from the disk");
            let mut server = poisoned.into_inner();
            if server.restart().is_err() {
                std::process::exit(1);
            }
            self.core.clear_poison();
            server
        })
    }

    fn device(&self, headers: &HeaderMap) -> Answer<u32> {
        let token = headers.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()?.strip_prefix("Bearer "));
        devices::find(&self.folder, token.unwrap_or_default()).map_err(broken)?.ok_or(StatusCode::UNAUTHORIZED)
    }

    fn exchange(&self, device: u32, body: &[u8]) -> Answer<Vec<u8>> {
        let envelope: Envelope = postcard::from_bytes(body).map_err(|_| StatusCode::BAD_REQUEST)?;
        if envelope.requests.iter().filter(|r| is_list(r)).count() > MAX_LISTS {
            return Err(StatusCode::BAD_REQUEST);
        }
        let reply: Reply = {
            let mut server = self.core();
            let reply = server.exchange(self.id, true, device, envelope);
            // Memory and disk may differ after a failure; only the disk counts.
            if reply.is_err() && server.restart().is_err() {
                std::process::exit(1);
            }
            let seq = server.position().seq;
            self.last_change.send_if_modified(|last| std::mem::replace(last, seq) != seq);
            reply.map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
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
            let server = self.core();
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

async fn wait(State(app): State<Arc<App>>, headers: HeaderMap, body: Bytes) -> Answer<Vec<u8>> {
    let mut last_change = app.last_change.subscribe();
    blocking(move || app.device(&headers).map(|_| Vec::new())).await?;
    let WaitRequest { known } = postcard::from_bytes(&body).map_err(|_| StatusCode::BAD_REQUEST)?;
    let seq = match timeout(LONGEST_WAIT, last_change.wait_for(|seq| *seq != known)).await {
        Ok(Ok(seq)) => *seq,
        Ok(Err(_)) | Err(_) => known,
    };
    postcard::to_stdvec(&seq).map_err(|e| broken(io::Error::other(e)))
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
    let mut run_id = Id::default();
    getrandom::fill(&mut run_id).map_err(io::Error::other)?;
    let server = Server::start(disk, Limits::default(), run_id);
    let server = server.map_err(|_| io::Error::other("the database can't be read"))?;
    let last_change = watch::Sender::new(server.position().seq);
    let app = Arc::new(App { folder: folder.to_owned(), id, core: Mutex::new(server), last_change });
    let router = Router::new()
        .route("/exchange", post(exchange))
        .route("/read", post(read))
        .route("/wait", post(wait))
        .layer(DefaultBodyLimit::max(MAX_REQUEST))
        .layer(from_fn(check_protocol))
        .with_state(app);
    axum::serve(listener, router).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::panic::{AssertUnwindSafe, catch_unwind};

    #[test]
    fn a_crashed_request_does_not_stop_the_others() {
        let folder = std::env::temp_dir().join(format!("fileserver-crash-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&folder);
        let mut disk = Disk::open(&folder).unwrap();
        let id = disk.identity().unwrap();
        let core = Mutex::new(Server::start(disk, Limits::default(), [1; 16]).unwrap());
        let app = App { folder: folder.clone(), id, core, last_change: watch::Sender::new(0) };
        let crash = catch_unwind(AssertUnwindSafe(|| {
            let _server = app.core();
            panic!("on purpose");
        }));
        assert!(crash.is_err() && app.core.is_poisoned());
        assert_eq!(app.core().state().seq, 0);
        assert!(!app.core.is_poisoned());
        std::fs::remove_dir_all(&folder).unwrap();
    }
}
