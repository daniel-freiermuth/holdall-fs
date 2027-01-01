//! Work for several threads in the background, in the order it came.

use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Mutex, PoisonError};

pub(crate) struct Jobs<T> {
    sender: Sender<T>,
    receiver: Mutex<Receiver<T>>,
}

impl<T> Jobs<T> {
    pub(crate) fn new() -> Self {
        let (sender, receiver) = mpsc::channel();
        Self { sender, receiver: Mutex::new(receiver) }
    }

    pub(crate) fn add(&self, job: T) {
        self.sender.send(job).expect("the receiver exists as long");
    }

    /// Waits until there is one.
    pub(crate) fn next(&self) -> T {
        let receiver = self.receiver.lock().unwrap_or_else(PoisonError::into_inner);
        receiver.recv().expect("the sender exists as long")
    }
}
