use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::Notify;

/// Stops one call, from any thread.
#[derive(Default)]
pub struct Stop {
    wanted: AtomicBool,
    signal: Notify,
}

impl Stop {
    pub fn set(&self) {
        self.wanted.store(true, Ordering::SeqCst);
        self.signal.notify_one();
    }

    pub fn is_set(&self) -> bool {
        self.wanted.load(Ordering::SeqCst)
    }

    pub async fn wait(&self) {
        self.signal.notified().await;
    }
}
