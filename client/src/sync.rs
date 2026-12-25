//! Exchanges changes with the server in the background.

use crate::files::{Shared, State};
use crate::status::{halted, publish};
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
        let State { client, disk, .. } = &mut *state;
        match client.poll(disk) {
            Ok(requests) => Ok(requests),
            Err(_) => {
                state.broken = true;
                Err("local storage failed".into())
            }
        }
    }

    fn send(&self, requests: Vec<Request>) -> Result<u64, String> {
        let envelope = {
            let state = self.lock();
            let known = state.client.state();
            Envelope {
                installation: state.installation,
                server: state.server,
                cursor: known.cursor,
                next_change: known.next_change,
                requests,
            }
        };
        let (server, seq, responses) = match self.remote.exchange(&envelope)? {
            Reply::Ok { server, seq, responses } => (server, seq, responses),
            Reply::Halt(halt) => return Err(halted(halt).into()),
        };
        let mut state = self.lock();
        if state.server.is_none() {
            state.disk.db().set("server", &server).map_err(|e| e.to_string())?;
            state.server = Some(server);
        }
        state.repair().map_err(|_| "local storage failed")?;
        for response in responses {
            let State { client, disk, .. } = &mut *state;
            if client.handle(disk, response).is_err() {
                state.broken = true;
                return Err("local storage failed".into());
            }
        }
        Ok(seq)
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

    /// Fetches the complete file list if that never happened before. Until
    /// then the folder can't be shown: it would look empty.
    pub fn load_list(&self) -> io::Result<()> {
        if self.lock().disk.db().setting("listed")?.is_some() {
            return Ok(());
        }
        while self.exchange().map_err(io::Error::other)? {}
        self.lock().disk.db().set("listed", &[])
    }

    pub fn run_in_background(self: &Arc<Self>) {
        let shared = self.clone();
        thread::spawn(move || {
            let mut pause = PAUSE;
            while !shared.ended.load(Ordering::Relaxed) {
                let result = shared.exchange();
                let mut state = shared.lock();
                state.problem = result.as_ref().err().cloned();
                publish(&mut state);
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
            while !shared.ended.load(Ordering::Relaxed) {
                thread::sleep(PAUSE);
                let _ = shared.flush();
                publish(&mut shared.lock());
            }
        });
    }
}
