//! Keeps the queue in front of the connection short.
//!
//! Whatever is sent at once waits in the slowest router on the way, and
//! everything after it waits behind. So what nobody waits for only fills a
//! short queue, which costs no speed. What a program waits for goes at once.

use std::collections::BTreeSet;
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

/// Parts of files under way at once, unless programs wait for more.
const MOST: usize = 8;
const FIRST: usize = 2;
/// How long the queue may be.
const LONGEST_QUEUE: Duration = Duration::from_millis(300);

pub(crate) struct Line {
    queue: Mutex<Queue>,
    /// Someone may go, or a program has begun to wait for something.
    changed: Condvar,
}

struct Queue {
    /// As many as the queue should have.
    size: usize,
    running: usize,
    /// Those of them that nobody waited for.
    ahead: usize,
    /// In the order they came.
    waiting: BTreeSet<u64>,
    next: u64,
    /// The shortest time until an answer began, so without any queue.
    fastest: Duration,
    /// Older requests met the longer queue from before.
    shortened: Instant,
}

impl Queue {
    fn new() -> Self {
        Self {
            size: FIRST,
            running: 0,
            ahead: 0,
            waiting: BTreeSet::new(),
            next: 0,
            fastest: Duration::MAX,
            shortened: Instant::now(),
        }
    }

    fn answered(&mut self, sent: Instant, took: Duration) {
        self.fastest = self.fastest.min(took);
        let queue = took.saturating_sub(self.fastest);
        if queue > LONGEST_QUEUE {
            if sent >= self.shortened {
                self.size = (self.size - self.size.div_ceil(4)).max(1);
                self.shortened = Instant::now();
            }
        } else if queue < LONGEST_QUEUE / 2 && self.running >= self.size {
            self.size = (self.size + 1).min(MOST);
        }
    }
}

/// One request under way, until it is dropped.
pub(crate) struct Place<'a> {
    line: &'a Line,
    ahead: bool,
}

impl Line {
    pub(crate) fn new() -> Self {
        Self { queue: Mutex::new(Queue::new()), changed: Condvar::new() }
    }

    fn queue(&self) -> MutexGuard<'_, Queue> {
        self.queue.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Returns when the request may be sent: at once if a program waits for it,
    /// otherwise when the queue is short enough. One always may, so that
    /// nothing waits for ever.
    pub(crate) fn enter(&self, is_awaited: impl Fn() -> bool) -> Place<'_> {
        let mut queue = self.queue();
        let number = queue.next;
        queue.next += 1;
        queue.waiting.insert(number);
        let ahead = loop {
            if is_awaited() {
                break false;
            }
            let has_space = queue.ahead == 0 || queue.running < queue.size;
            if has_space && queue.waiting.first() == Some(&number) {
                break true;
            }
            queue = self.changed.wait(queue).unwrap_or_else(PoisonError::into_inner);
        };
        queue.waiting.remove(&number);
        queue.running += 1;
        queue.ahead += usize::from(ahead);
        drop(queue);
        self.changed.notify_all();
        Place { line: self, ahead }
    }

    /// A program has begun to wait for something that may still be queued.
    pub(crate) fn hurry(&self) {
        // Whoever has just looked must be asleep first, or it would miss this.
        drop(self.queue());
        self.changed.notify_all();
    }

    /// The answer to a request began after `took`.
    pub(crate) fn answered(&self, sent: Instant, took: Duration) {
        self.queue().answered(sent, took);
        self.changed.notify_all();
    }

    /// Another network may be much slower or faster.
    pub(crate) fn measure_again(&self) {
        let mut queue = self.queue();
        queue.size = FIRST;
        queue.fastest = Duration::MAX;
        queue.shortened = Instant::now();
    }
}

impl Drop for Place<'_> {
    fn drop(&mut self) {
        let mut queue = self.line.queue();
        queue.running -= 1;
        queue.ahead -= usize::from(self.ahead);
        drop(queue);
        self.line.changed.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc::{RecvTimeoutError, channel};
    use std::thread;

    const SOON: Duration = Duration::from_millis(100);

    #[test]
    fn only_what_nobody_waits_for_has_to_queue() {
        let line = Line::new();
        let mut places: Vec<_> = (0..FIRST).map(|_| line.enter(|| false)).collect();
        let awaited = AtomicBool::new(false);
        thread::scope(|scope| {
            let (entered, others) = channel();
            for number in [1, 2] {
                let (entered, line, awaited) = (entered.clone(), &line, &awaited);
                scope.spawn(move || {
                    let place = line.enter(|| number == 2 && awaited.load(Ordering::Relaxed));
                    entered.send((number, place)).unwrap();
                });
                // Limited, in case it doesn't wait at all.
                let start = Instant::now();
                while line.queue().waiting.len() < number && start.elapsed() < Duration::from_secs(5) {
                    thread::yield_now();
                }
            }
            assert!(matches!(others.recv_timeout(SOON), Err(RecvTimeoutError::Timeout)), "the queue is full");
            // Opening a file doesn't wait for them.
            places.push(line.enter(|| true));

            // A program gets to what was only read ahead so far.
            awaited.store(true, Ordering::Relaxed);
            line.hurry();
            let (number, second) = others.recv_timeout(Duration::from_secs(10)).unwrap();
            assert_eq!(number, 2);

            // There must be space again for the first one, counting all.
            drop(second);
            places.pop();
            assert!(others.recv_timeout(SOON).is_err());
            places.pop();
            assert_eq!(others.recv_timeout(Duration::from_secs(10)).unwrap().0, 1);
        });
        drop(places);
        let queue = line.queue();
        assert_eq!((queue.running, queue.ahead, queue.waiting.len()), (0, 0, 0));
    }

    #[test]
    fn something_nobody_waits_for_always_goes_on() {
        let line = Line::new();
        let _awaited: Vec<_> = (0..MOST).map(|_| line.enter(|| true)).collect();
        let first = line.enter(|| false);
        thread::scope(|scope| {
            let second = scope.spawn(|| drop(line.enter(|| false)));
            thread::sleep(SOON);
            let went = second.is_finished();
            drop(first);
            assert!(!went, "only one may");
        });
    }

    #[test]
    fn the_queue_follows_the_connection() {
        let ms = Duration::from_millis;
        let mut queue = Queue::new();
        let mut answered = |running, took| {
            queue.running = running;
            queue.answered(Instant::now(), ms(took));
            queue.size
        };
        // Nothing is known about the first one, however long it took.
        assert_eq!(answered(2, 1000), 3);
        assert_eq!(answered(2, 50), 3, "it isn't full, so this tells nothing");
        assert_eq!(answered(3, 199), 4);
        assert_eq!(answered(4, 200), 4, "long enough");
        assert_eq!(answered(4, 350), 4, "not too long yet");
        for _ in 0..10 {
            answered(8, 50);
        }
        assert_eq!(answered(8, 50), MOST);
        assert_eq!([0; 6].map(|_| answered(8, 351)), [6, 4, 3, 2, 1, 1]);

        // Requests from before have met the longer queue.
        let sent = Instant::now();
        queue.size = 8;
        queue.shortened = Instant::now();
        queue.answered(sent.checked_sub(ms(1)).unwrap(), ms(5000));
        assert_eq!(queue.size, 8);
    }

    #[test]
    fn a_new_network_is_measured_again() {
        let line = Line::new();
        line.queue().running = 3;
        line.answered(Instant::now(), Duration::from_millis(1));
        line.answered(Instant::now(), Duration::from_millis(1));
        assert!(line.queue().size > FIRST);
        line.measure_again();
        assert_eq!(line.queue().size, FIRST);
        line.answered(Instant::now(), Duration::from_secs(2));
        assert!(line.queue().size >= FIRST, "a satellite isn't a queue");
    }
}
