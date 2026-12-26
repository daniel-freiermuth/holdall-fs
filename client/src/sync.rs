//! Exchanges changes with the server in the background.

use crate::files::Shared;
use crate::status::{self, halted};
use fileserver_core::client::Unknown;
use fileserver_core::protocol::{Envelope, Reply, Request};
use std::io;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::thread;
use std::time::Duration;

/// Content sent at once; more would be lost when the connection breaks.
const MAX_BODY: usize = 1024 * 1024;
const PAUSE: Duration = Duration::from_secs(1);
const MAX_PAUSE: Duration = Duration::from_secs(5);

fn size(request: &Request) -> usize {
    match request {
        Request::Part { bytes, .. } => bytes.len() + 64,
        _ => 64,
    }
}

impl Shared {
    fn next_requests(&self) -> Result<Vec<Request>, String> {
        self.flush().map_err(|_| "local storage failed")?;
        let mut state = self.lock();
        state.repair().map_err(|_| "local storage failed")?;
        let held = state.being_written().into_iter().collect();
        state.client.set_held(held);
        if let Ok(requests) = state.client.poll() {
            Ok(requests)
        } else {
            state.broken = true;
            Err("local storage failed".into())
        }
    }

    fn send(&self, requests: Vec<Request>) -> Result<u64, String> {
        let envelope = {
            let state = self.lock();
            let known = state.client.state();
            Envelope {
                installation: state.installation,
                server: state.server,
                reached: known.reached,
                next_change: known.next_change,
                requests,
            }
        };
        let (server, position, responses) = match self.remote.exchange(&envelope)? {
            Reply::Ok { server, position, responses } => (server, position, responses),
            Reply::Halt(halt) => {
                self.lock().halted = true;
                return Err(halted(halt).into());
            }
        };
        let mut state = self.lock();
        state.halted = false;
        if state.server.is_none() {
            state.client.disk.db().set("server", &server).map_err(|e| e.to_string())?;
            state.server = Some(server);
        }
        state.repair().map_err(|_| "local storage failed")?;
        let before = state.changes();
        let handle = || {
            state.client.reach(position)?;
            responses.into_iter().try_for_each(|response| state.client.handle(response))
        };
        if handle().is_err() {
            state.broken = true;
            return Err("local storage failed".into());
        }
        let changed = state.changes() != before;
        drop(state);
        if changed {
            self.changed_elsewhere();
        }
        Ok(position.seq)
    }

    /// Returns whether there may be more to do right away.
    fn exchange(&self) -> Result<bool, String> {
        let requests = self.next_requests()?;
        let busy = requests.len() > 1;
        let mut body = Vec::new();
        let mut bytes = 0;
        for request in requests {
            if bytes + size(&request) > MAX_BODY && !body.is_empty() {
                self.send(std::mem::take(&mut body))?;
                bytes = 0;
            }
            bytes += size(&request);
            body.push(request);
        }
        let seq = self.send(body)?;
        Ok(busy || self.lock().client.state().cursor < seq)
    }

    /// Fails if the first contact with the server does, which usually means a
    /// wrong address or token. Later the client also starts without a server.
    pub fn check_first_start(&self) -> io::Result<()> {
        if self.lock().server.is_none() {
            self.exchange().map_err(io::Error::other)?;
        }
        Ok(())
    }

    /// Fetches something before the rest of the list.
    pub fn find_out(&self, unknown: &Unknown) -> Result<(), String> {
        loop {
            let requests = self.lock().client.ask(unknown);
            if requests.is_empty() {
                return Ok(());
            }
            self.send(requests)?;
        }
    }

    pub fn run_in_background(self: &Arc<Self>) {
        if let Err(e) = status::serve(self) {
            // Uploading matters more. Whoever asks is told that nothing runs.
            eprintln!("can't tell the status: {e}");
        }
        let shared = self.clone();
        thread::spawn(move || {
            let mut pause = PAUSE;
            while !shared.ended.load(Ordering::Relaxed) {
                let result = shared.exchange();
                let mut state = shared.lock();
                state.problem = result.as_ref().err().cloned();
                pause = match result {
                    Ok(true) => continue,
                    Ok(false) => PAUSE,
                    Err(_) => (pause * 2).min(MAX_PAUSE),
                };
                if state.problem.is_some() {
                    drop(state);
                    thread::sleep(pause);
                } else {
                    drop(shared.changed.wait_timeout(state, pause));
                }
            }
        });
        // Like a normal file system, everything reaches the disk soon.
        let shared = self.clone();
        thread::spawn(move || {
            let mut cleaned = shared.count_cache().map(|_| ());
            while !shared.ended.load(Ordering::Relaxed) {
                thread::sleep(PAUSE);
                let _ = shared.flush();
                shared.save_downloads();
                let result = shared.clean_cache();
                if let (Ok(()), Err(e)) = (&cleaned, &result) {
                    eprintln!("can't clean up the cache: {e}");
                }
                cleaned = result;
            }
        });
    }
}
