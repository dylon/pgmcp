//! Language-neutral semantic fact snapshots and higher-order program analyses.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use tokio::sync::{Mutex, OwnedMutexGuard};

pub mod engine;
pub mod model;
pub mod rust_expand;
pub mod scip;
pub mod store;

pub(crate) use engine::refresh;
pub use engine::{campaign_audit, generate_equivalence_harness};

/// Acquire the shared index-generation boundary without making a queued
/// analysis unresponsive to MCP cancellation.
pub(crate) async fn acquire_cancellable_reindex_lock(
    lock: Arc<Mutex<()>>,
    cancel: Arc<AtomicBool>,
) -> Result<OwnedMutexGuard<()>, String> {
    loop {
        if cancel.load(Ordering::Acquire) {
            return Err("analysis cancelled while waiting for the index generation".to_string());
        }
        match tokio::time::timeout(
            std::time::Duration::from_millis(200),
            Arc::clone(&lock).lock_owned(),
        )
        .await
        {
            Ok(guard) => return Ok(guard),
            Err(_) => continue,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn queued_index_lock_acquisition_observes_cancellation() {
        let lock = Arc::new(Mutex::new(()));
        let held = Arc::clone(&lock).lock_owned().await;
        let cancel = Arc::new(AtomicBool::new(false));
        let waiter = tokio::spawn(acquire_cancellable_reindex_lock(
            Arc::clone(&lock),
            Arc::clone(&cancel),
        ));

        tokio::task::yield_now().await;
        cancel.store(true, Ordering::Release);
        let error = tokio::time::timeout(std::time::Duration::from_secs(1), waiter)
            .await
            .expect("cancelled waiter must finish promptly")
            .expect("waiter must not panic")
            .expect_err("cancelled waiter must not acquire the lock");
        assert!(error.contains("cancelled"));
        drop(held);
    }
}
