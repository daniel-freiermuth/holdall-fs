//! Keeps the queue in front of the connection short.
//!
//! Whatever is sent at once waits in the slowest router on the way, and
//! everything after it waits behind. So what nobody waits for only fills a
//! short queue, which costs no speed. What a program waits for goes at once.
//! Both directions have their own queue.

use std::collections::BTreeSet;
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

/// Parts of files under way at once, unless programs wait for more. TCP takes
/// every lost packet for a jam, and the connection slows down; the others go on.
pub(crate) const MOST: usize = 8;
const FIRST_READS: usize = 2;
/// At 10 KB/s, even a single part takes 25 s.
const FIRST_UPLOADS: usize = 1;
/// How long the queue may be.
const LONGEST_QUEUE: Duration = Duration::from_millis(300);
/// After a failure. Then more and more.
const FIRST_REST: Duration = Duration::from_millis(100);
const LONGEST_REST: Duration = Duration::from_secs(5);

pub(crate) struct Line {
    queue: Mutex<Queue>,
    /// Someone may go, or a program has begun to wait for something.
    changed: Condvar,
}

struct Queue {
    /// The size while nothing is known about the connection.
    first: usize,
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
    /// By the last measurement, it may have more.
    has_space: bool,
    /// Older requests met the longer queue from before.
    shortened: Instant,
    /// How long to wait after the last failure.
    rest: Duration,
}

impl Queue {
    fn new(first: usize) -> Self {
        Self {
            first,
            size: first,
            running: 0,
            ahead: 0,
            waiting: BTreeSet::new(),
            next: 0,
            fastest: Duration::MAX,
            has_space: false,
            shortened: Instant::now(),
            rest: Duration::ZERO,
        }
    }

    /// Several usually fail together, which counts once.
    fn failed(&mut self, sent: Instant) -> Duration {
        if sent >= self.shortened {
            self.size = 1;
            self.shortened = Instant::now();
            self.rest = (self.rest * 2).clamp(FIRST_REST, LONGEST_REST);
        }
        self.rest.max(FIRST_REST)
    }

    fn measured(&mut self, sent: Instant, took: Duration) {
        self.fastest = self.fastest.min(took);
        let queue = took.saturating_sub(self.fastest);
        self.has_space = queue < LONGEST_QUEUE / 2;
        if queue > LONGEST_QUEUE && sent >= self.shortened {
            self.size = (self.size - self.size.div_ceil(4)).max(1);
            self.shortened = Instant::now();
        }
    }

    /// Something has arrived, so the queue had its full length meanwhile.
    fn grow(&mut self) {
        if self.has_space && self.running >= self.size {
            self.size = (self.size + 1).min(MOST);
        }
    }

    fn answered(&mut self, sent: Instant, took: Duration) {
        self.measured(sent, took);
        self.grow();
    }
}

/// One request under way, until it is dropped.
pub(crate) struct Place<'a> {
    line: &'a Line,
    ahead: bool,
}

impl Line {
    fn new(first: usize) -> Self {
        Self { queue: Mutex::new(Queue::new(first)), changed: Condvar::new() }
    }

    pub(crate) fn for_reads() -> Self {
        Self::new(FIRST_READS)
    }

    pub(crate) fn for_uploads() -> Self {
        Self::new(FIRST_UPLOADS)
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

    /// How many requests should be under way.
    pub(crate) fn size(&self) -> usize {
        self.queue().size
    }

    /// Something else was answered after `took`. That doesn't tell yet whether
    /// the queue has its full length.
    pub(crate) fn measured(&self, sent: Instant, took: Duration) {
        self.queue().measured(sent, took);
    }

    /// Something was sent completely.
    pub(crate) fn succeeded(&self) {
        let mut queue = self.queue();
        queue.rest = Duration::ZERO;
        queue.grow();
        drop(queue);
        self.changed.notify_all();
    }

    /// Something couldn't be sent. Returns how long to wait before trying again.
    pub(crate) fn failed(&self, sent: Instant) -> Duration {
        self.queue().failed(sent)
    }

    /// Another network may be much slower or faster.
    pub(crate) fn measure_again(&self) {
        let mut queue = self.queue();
        queue.size = queue.first;
        queue.fastest = Duration::MAX;
        queue.has_space = false;
        queue.shortened = Instant::now();
        queue.rest = Duration::ZERO;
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
        let line = Line::for_reads();
        let mut places: Vec<_> = (0..FIRST_READS).map(|_| line.enter(|| false)).collect();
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
        let line = Line::for_reads();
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
        let mut queue = Queue::new(FIRST_READS);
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

    /// The first measurements come before the queue is long. At 10 KB/s, several
    /// parts would be on their way by then, and hold up everything for minutes.
    #[test]
    fn more_is_sent_only_after_something_has_arrived() {
        let line = Line::for_uploads();
        let short = Duration::from_millis(50);
        assert_eq!(line.size(), 1);
        let place = line.enter(|| false);
        line.succeeded();
        assert_eq!(line.size(), 1, "nothing was measured yet");
        line.measured(Instant::now(), short);
        line.measured(Instant::now(), short);
        assert_eq!(line.size(), 1);
        line.succeeded();
        assert_eq!(line.size(), 2);
        line.succeeded();
        assert_eq!(line.size(), 2, "only one was on its way");
        let _second = line.enter(|| false);
        line.measured(Instant::now(), short * 20);
        line.succeeded();
        assert_eq!(line.size(), 1);
        drop(place);
    }

    /// Otherwise a server that refuses everything would be asked without a break.
    #[test]
    fn rests_get_longer_while_everything_fails() {
        let line = Line::for_reads();
        let ms = |rest: Duration| rest.as_millis();
        // It met the shorter queue from before, but has to rest, too.
        let before = Instant::now().checked_sub(Duration::from_secs(1)).unwrap();
        line.queue().size = 5;
        assert_eq!((ms(line.failed(before)), line.size()), (100, 5));
        let sent = Instant::now();
        assert_eq!((ms(line.failed(sent)), line.size()), (100, 1));
        // Several that were under way at the same time.
        assert_eq!([(); 3].map(|()| ms(line.failed(sent))), [100; 3]);
        let rests = [(); 7].map(|()| ms(line.failed(Instant::now())));
        assert_eq!(rests, [200, 400, 800, 1600, 3200, 5000, 5000]);
        line.succeeded();
        assert_eq!(ms(line.failed(Instant::now())), 100);
    }

    #[test]
    fn a_new_network_is_measured_again() {
        let line = Line::for_reads();
        line.queue().running = 3;
        line.answered(Instant::now(), Duration::from_millis(1));
        line.answered(Instant::now(), Duration::from_millis(1));
        assert!(line.queue().size > FIRST_READS);
        line.failed(Instant::now());
        line.measure_again();
        assert_eq!(line.failed(Instant::now()), FIRST_REST);
        line.measure_again();
        assert_eq!(line.queue().size, FIRST_READS);
        line.answered(Instant::now(), Duration::from_secs(2));
        assert!(line.queue().size >= FIRST_READS, "a satellite isn't a queue");
    }
}
