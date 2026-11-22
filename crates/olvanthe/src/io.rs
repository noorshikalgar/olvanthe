//! The bridge between the Tokio runtime (all database and network work) and
//! the UI thread.
//!
//! Tokio threads never wake UI tasks directly. They leave results in a slot
//! or a mailbox, and the UI picks them up on a short tick. That keeps GPUI's
//! deterministic test scheduler happy, and it batches streaming rows into one
//! repaint per frame instead of one per batch.

use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use gpui_kit::BackgroundExecutor;

use crate::runtime::rt;

/// How often the UI checks for results: about one frame.
pub const TICK: Duration = Duration::from_millis(16);

/// A value being computed on Tokio. `Err` holds a panic message.
pub struct Pending<T>(Arc<Mutex<Option<Result<T, String>>>>);

/// Runs `fut` on the Tokio runtime.
pub fn spawn<T: Send + 'static>(fut: impl Future<Output = T> + Send + 'static) -> Pending<T> {
    let slot = Arc::new(Mutex::new(None));
    let out = slot.clone();
    rt().spawn(async move {
        let result = tokio::spawn(fut).await.map_err(|e| {
            if e.is_panic() {
                "the background task crashed".to_owned()
            } else {
                "the background task was cancelled".to_owned()
            }
        });
        *out.lock().unwrap() = Some(result);
    });
    Pending(slot)
}

impl<T> Pending<T> {
    fn take(&self) -> Option<Result<T, String>> {
        self.0.lock().unwrap().take()
    }

    /// Waits, checking once per [`TICK`].
    pub async fn wait(self, executor: &BackgroundExecutor) -> Result<T, String> {
        loop {
            if let Some(v) = self.take() {
                return v;
            }
            executor.timer(TICK).await;
        }
    }
}

/// Messages from Tokio to the UI, drained once per [`TICK`].
pub struct Mailbox<T>(Arc<Mutex<Vec<T>>>);

impl<T> Clone for Mailbox<T> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl<T> Mailbox<T> {
    pub fn new() -> Self {
        Self(Arc::new(Mutex::new(Vec::new())))
    }

    pub fn push(&self, msg: T) {
        self.0.lock().unwrap().push(msg);
    }

    pub fn drain(&self) -> Vec<T> {
        std::mem::take(&mut *self.0.lock().unwrap())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mailbox_drains_in_order() {
        let m = Mailbox::new();
        m.clone().push(1);
        m.push(2);
        assert_eq!(m.drain(), vec![1, 2]);
        assert!(m.drain().is_empty());
    }
}
