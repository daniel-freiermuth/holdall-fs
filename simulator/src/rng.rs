use std::cell::Cell;

thread_local! {
    static DECISIONS: Cell<u64> = const { Cell::new(0) };
}

/// How many random numbers this thread has used so far.
pub(crate) fn decisions() -> u64 {
    DECISIONS.get()
}

enum Source {
    /// `SplitMix64`: small, and stable across versions, so seeds stay valid.
    Seed(u64),
    /// Somebody else decides, e.g. a fuzzer. Zeros follow.
    Bytes(Vec<u8>),
}

pub struct Rng(Source);

impl Rng {
    pub fn new(seed: u64) -> Self {
        Self(Source::Seed(seed))
    }

    pub fn from_bytes(bytes: &[u8]) -> Self {
        // Taken from the end.
        Self(Source::Bytes(bytes.iter().rev().copied().collect()))
    }

    /// Nobody decides any more.
    pub fn is_used_up(&self) -> bool {
        matches!(&self.0, Source::Bytes(bytes) if bytes.is_empty())
    }

    /// `up_to` is the highest number that makes a difference.
    fn next(&mut self, up_to: u64) -> u64 {
        DECISIONS.set(DECISIONS.get() + 1);
        match &mut self.0 {
            Source::Seed(state) => {
                *state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
                let mut z = *state;
                z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
                z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
                z ^ (z >> 31)
            }
            // As few as possible: then each byte decides one thing, and a fuzzer
            // can find out what.
            Source::Bytes(bytes) => {
                let count = up_to.checked_ilog2().map_or(0, |bits| bits / 8 + 1);
                (0..count).fold(0, |number, _| number << 8 | u64::from(bytes.pop().unwrap_or(0)))
            }
        }
    }

    pub fn next_u64(&mut self) -> u64 {
        self.next(u64::MAX)
    }

    pub fn below(&mut self, n: usize) -> usize {
        (self.next(n as u64 - 1) % n as u64) as usize
    }

    pub fn percent(&mut self, p: usize) -> bool {
        self.below(100) < p
    }

    pub fn pick<'a, T>(&mut self, items: &'a [T]) -> Option<&'a T> {
        if items.is_empty() { None } else { Some(&items[self.below(items.len())]) }
    }
}
