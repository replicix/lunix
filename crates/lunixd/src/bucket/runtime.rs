//! The bucket runtime (M16 3.1): a multi-thread tokio runtime of its own,
//! named `lunixd-s3`, built at the first backend use and stopped last.
//!
//! It runs the bucket clients' tasks only. Every blocking call into a client
//! (the `lunix-s3` facade) comes from a plain thread and enters it with
//! `Handle::block_on`; a queue thread never does.

use std::sync::{Mutex, OnceLock};

use tokio::runtime::{Builder, Handle, Runtime};

use crate::lock;

/// Why the runtime is not available.
#[derive(Debug, thiserror::Error)]
pub enum RuntimeError {
    /// The runtime could not be built.
    #[error("cannot start the bucket runtime: {0}")]
    Build(String),
    /// A blocking bucket call was made from a thread with a runtime context.
    #[error("a blocking bucket call from a runtime thread")]
    OnRuntimeThread,
}

/// The lazily built runtime.
#[derive(Debug)]
pub struct BucketRuntime {
    threads: usize,
    rt: OnceLock<Runtime>,
    init: Mutex<()>,
}

impl BucketRuntime {
    /// A runtime of `threads` workers, not yet built.
    pub fn new(threads: usize) -> Self {
        Self {
            threads,
            rt: OnceLock::new(),
            init: Mutex::new(()),
        }
    }

    /// True once the first use built it.
    pub fn is_built(&self) -> bool {
        self.rt.get().is_some()
    }

    /// The handle, building the runtime on the first call.
    ///
    /// # Errors
    /// [`RuntimeError::Build`] when the threads cannot start.
    pub fn handle(&self) -> Result<Handle, RuntimeError> {
        if let Some(rt) = self.rt.get() {
            return Ok(rt.handle().clone());
        }
        let _g = lock(&self.init);
        if let Some(rt) = self.rt.get() {
            return Ok(rt.handle().clone());
        }
        let rt = Builder::new_multi_thread()
            .worker_threads(self.threads)
            .thread_name("lunixd-s3")
            .enable_all()
            .build()
            .map_err(|e| RuntimeError::Build(e.to_string()))?;
        let handle = rt.handle().clone();
        // The init mutex makes this the only `set`; a failure would mean the
        // cell was filled behind it, and the runtime that lost is dropped
        // without blocking.
        if let Err(lost) = self.rt.set(rt) {
            lost.shutdown_background();
        }
        Ok(handle)
    }

    /// Stops the runtime without waiting for its tasks: called after every
    /// volume released its clients.
    pub fn shutdown(mut self) {
        self.stop();
    }

    fn stop(&mut self) {
        if let Some(rt) = self.rt.take() {
            rt.shutdown_background();
        }
    }
}

impl Drop for BucketRuntime {
    fn drop(&mut self) {
        // Dropping a runtime inside an async context panics; this never does.
        self.stop();
    }
}
