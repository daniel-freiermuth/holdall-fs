//! Exchanges changes with the server in the background.

use crate::files::Shared;
use crate::status::{self, halted};
use fileserver_core::client::Unknown;
use fileserver_core::protocol::{Envelope, LONGEST_WAIT, Reply, Request, Seq};
use std::io;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::thread;
use std::time::{Duration, Instant};

/// Content sent at once; more would be lost when the connection breaks.
const MAX_BODY: usize = 1024 * 1024;
const PAUSE: Duration = Duration::from_secs(1);
const MAX_PAUSE: Duration = Duration::from_secs(5);
/// While someone else copies many files, news come together at this interval.
const GATHER: Duration = Duration::from_millis(100);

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

    fn send(&self, requests: Vec<Request>) -> Result<Seq, String> {
        let sent = self.try_send(requests);
        let mut state = self.lock();
        let was_connected = state.announced.is_some();
        state.announced = sent.as_ref().ok().copied();
        if !was_connected && sent.is_ok() {
            // `wait_for_news` can go on.
            self.changed.notify_all();
        }
        sent
    }

    fn try_send(&self, requests: Vec<Request>) -> Result<Seq, String> {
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
        if let [Request::Feed { since }] = requests[..]
            && self.lock().announced == Some(since)
        {
            return Ok(false);
        }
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

    /// Lets the server tell when something has changed, and notices when the
    /// connection breaks. Should this fail, the server is asked every second.
    fn wait_for_news(&self) {
        while !self.ended.load(Ordering::Relaxed) {
            let state = self.lock();
            let Some(known) = state.announced else {
                drop(self.changed.wait_timeout(state, PAUSE));
                continue;
            };
            drop(state);
            let news = self.remote.wait(known);
            let mut state = self.lock();
            let pause = match news {
                Ok(seq) if seq == known => continue,
                Ok(seq) => {
                    // Without a connection, only an exchange may say that there is one.
                    state.announced = state.announced.and(Some(seq));
                    GATHER
                }
                Err(_) => {
                    state.announced = None;
                    PAUSE
                }
            };
            drop(state);
            self.changed.notify_all();
            thread::sleep(pause);
        }
    }

    pub fn run_in_background(self: &Arc<Self>) {
        if let Err(e) = status::serve(self) {
            // Uploading matters more. Whoever asks is told that nothing runs.
            eprintln!("can't tell the status: {e}");
        }
        let shared = self.clone();
        thread::spawn(move || shared.wait_for_news());
        let shared = self.clone();
        thread::spawn(move || {
            let mut pause = PAUSE;
            let mut asked = Instant::now();
            while !shared.ended.load(Ordering::Relaxed) {
                if asked.elapsed() > LONGEST_WAIT {
                    // Whatever goes wrong with waiting, nothing is missed for long.
                    shared.lock().announced = None;
                    asked = Instant::now();
                }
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
                } else if state.announced == Some(state.client.state().cursor) {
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
