//! Exchanges changes with the server in the background.

use crate::files::{BREAK, LONGEST_TURN, Shared};
use crate::remote::FIRST_REST;
use crate::status::{self, halted};
use holdall_core::client::Unknown;
use holdall_core::protocol::{Envelope, Halt, LONGEST_WAIT, Reply, Request, Response, Seq};
use std::io;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::thread;
use std::time::{Duration, Instant};

/// Sent at once; more would be lost when the connection breaks.
const MAX_BODY: usize = 1024 * 1024;
/// Results handled before looking at the time.
const PORTION: usize = 20;
const PAUSE: Duration = Duration::from_secs(1);
const MAX_PAUSE: Duration = Duration::from_secs(5);
/// After syncing, the disk is left alone for this many times as long.
const REST: u32 = 4;
const LONGEST_REST: Duration = Duration::from_millis(250);
/// While someone else copies many files, news come together at this interval.
const GATHER: Duration = Duration::from_millis(100);

fn size(request: &Request) -> usize {
    match request {
        Request::Part { bytes, .. } => bytes.len() + 64,
        // They stay together: some depend on each other.
        Request::Commit { changes } => changes.len() * 256,
        _ => 64,
    }
}

/// Splits a long answer, so that programs can get their turn in between.
fn in_portions(response: Response) -> Vec<Response> {
    let Response::Results(results) = response else { return vec![response] };
    let mut results = results.into_iter();
    let portion = || Some(results.by_ref().take(PORTION).collect::<Vec<_>>()).filter(|p| !p.is_empty());
    std::iter::from_fn(portion).map(Response::Results).collect()
}

/// Splits what doesn't fit into one message.
fn in_messages(requests: Vec<Request>) -> Vec<Vec<Request>> {
    let (mut messages, mut last, mut bytes) = (Vec::new(), Vec::new(), 0);
    for request in requests {
        if bytes + size(&request) > MAX_BODY && !last.is_empty() {
            messages.push(std::mem::take(&mut last));
            bytes = 0;
        }
        bytes += size(&request);
        last.push(request);
    }
    messages.push(last);
    messages
}

impl Shared {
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
                reached: state.client.reached(),
                next_change: known.next_change,
                requests,
            }
        };
        let (server, position, responses) = match self.remote.exchange(&envelope)? {
            Reply::Ok { server, position, responses } => (server, position, responses),
            Reply::Halt(halt) => {
                let mut state = self.lock();
                let text = halted(&halt).into();
                if let Halt::ServerIsOlder(runs) = halt {
                    state.repair().map_err(|_| "local storage failed")?;
                    if state.client.server_restored(&runs).is_err() {
                        state.broken = true;
                    }
                } else {
                    state.halted = true;
                }
                return Err(text);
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
        let mut handled = state.client.reach(position);
        let mut since = Instant::now();
        for portion in responses.into_iter().flat_map(in_portions) {
            if handled.is_ok() && since.elapsed() > LONGEST_TURN {
                drop(state);
                thread::sleep(BREAK);
                state = self.lock();
                state.repair().map_err(|_| "local storage failed")?;
                since = Instant::now();
            }
            handled = handled.and_then(|()| state.client.handle(portion));
        }
        let changed = state.changes() != before;
        state.broken = handled.is_err();
        drop(state);
        if changed {
            self.changed_elsewhere();
        }
        handled.map_err(|_| "local storage failed")?;
        Ok(position.seq)
    }

    /// Returns when to go on if there may be more to do.
    fn exchange(&self) -> Result<Option<Duration>, String> {
        self.finish_recovery()?;
        let start = Instant::now();
        let durable = self.lock().client.is_durable();
        let requests = self.save_all(true).map_err(|_| "local storage failed")?;
        // While a program saves many files, they are sent together. Otherwise
        // the disk would be busy only with syncing.
        let pause = if durable { Duration::ZERO } else { (start.elapsed() * REST).min(LONGEST_REST) };
        if let [Request::Feed { since }] = requests[..]
            && self.lock().announced == Some(since)
        {
            return Ok(None);
        }
        let busy = requests.len() > 1;
        let mut seq = 0;
        for message in in_messages(requests) {
            seq = self.send(message)?;
        }
        let client = &self.lock().client;
        Ok((busy || client.can_finish_recovery() || client.cursor() < seq).then_some(pause))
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
            let requests = {
                let state = self.lock();
                if state.client.state().recovery.is_some() {
                    return Err("the list of the restored server is still being received".into());
                }
                state.client.ask(unknown)
            };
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
            let mut retry = self.remote.retry(PAUSE, PAUSE);
            let news = self.remote.wait(known);
            let mut state = self.lock();
            if let Ok(seq) = news {
                // Without a connection, only an exchange may say that there is one.
                state.announced = state.announced.and(Some(seq));
                drop(state);
                self.changed.notify_all();
                thread::sleep(GATHER);
            } else {
                state.announced = None;
                drop(state);
                self.changed.notify_all();
                self.remote.rest(&mut retry);
            }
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
            // Broken connections are noticed anyway, only later.
            eprintln!("can't hear about new networks: {}", shared.remote.watch_network());
        });
        let shared = self.clone();
        thread::spawn(move || {
            let mut retry = shared.remote.retry(FIRST_REST, MAX_PAUSE);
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
                let Ok(more) = result else {
                    drop(state);
                    shared.remote.rest(&mut retry);
                    continue;
                };
                retry = shared.remote.retry(FIRST_REST, MAX_PAUSE);
                if let Some(pause) = more {
                    drop(state);
                    thread::sleep(pause);
                } else if state.announced == Some(state.client.cursor()) {
                    drop(shared.changed.wait_timeout(state, PAUSE));
                }
            }
        });
        let shared = self.clone();
        thread::spawn(move || {
            while !shared.ended.load(Ordering::Relaxed) {
                thread::sleep(PAUSE);
                shared.upload_open_files();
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

#[cfg(test)]
mod tests {
    use super::*;
    use holdall_core::protocol::{Action, Change, ChangeId, Content, ROOT};

    #[test]
    fn messages_have_a_limited_size() {
        let part = |size| Request::Part { content: Content::of(b""), offset: 0, bytes: vec![0; size] };
        let commit = |count| {
            let change =
                |_| Change { id: ChangeId { device: 1, number: 1 }, node: ROOT, action: Action::Delete { base: 0 } };
            Request::Commit { changes: (0..count).map(change).collect() }
        };
        let counts = |requests| in_messages(requests).iter().map(Vec::len).collect::<Vec<_>>();
        let half = MAX_BODY / 2;
        assert_eq!(counts(vec![part(half - 64), part(half - 64)]), [2]);
        assert_eq!(counts(vec![part(half - 64), part(half - 63)]), [1, 1]);
        assert_eq!(counts(vec![part(half), part(half), part(10)]), [1, 2]);
        assert_eq!(counts(vec![part(half - 64), commit(half / 256)]), [2]);
        assert_eq!(counts(vec![part(half - 64), commit(half / 256 + 1)]), [1, 1]);
        // Too large for any message, so it is sent alone.
        assert_eq!(counts(vec![part(2 * MAX_BODY), part(10)]), [1, 1]);
    }
}
