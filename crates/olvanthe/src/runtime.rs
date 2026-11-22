//! The Tokio runtime that runs all database work, off the UI thread.

use std::sync::OnceLock;

use tokio::runtime::Runtime;

static RUNTIME: OnceLock<Runtime> = OnceLock::new();

pub fn init() {
    RUNTIME.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("olv-io")
            .enable_all()
            .build()
            .expect("failed to start the background runtime")
    });
}

pub fn rt() -> &'static Runtime {
    RUNTIME.get().expect("runtime::init was not called")
}
