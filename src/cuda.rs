//! Process-wide CUDA context ownership for direct `cudarc` consumers.
//!
//! CUDA's primary context is reference counted. Retaining it independently for
//! short-lived jobs and releasing the final reference between jobs can tear the
//! context down while the driver is still retiring work from a just-destroyed
//! cuBLAS handle. A following job can then observe transient cuBLAS failures
//! while the primary context is being recreated. Keep one process-lifetime
//! owner and clone its `Arc` into each direct CUDA component instead.

use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use cudarc::driver::{CudaContext, DriverError};

static PRIMARY_CONTEXT: OnceLock<Arc<CudaContext>> = OnceLock::new();
static PRIMARY_CONTEXT_INIT: Mutex<()> = Mutex::new(());

/// Return the process-wide CUDA primary context for device zero.
///
/// Initialization failures are deliberately not cached: a transient driver or
/// resource failure may clear, and a later operation must be able to retry.
pub(crate) fn shared_primary_context() -> Result<Arc<CudaContext>, DriverError> {
    if let Some(context) = PRIMARY_CONTEXT.get() {
        return Ok(context.clone());
    }

    let _initialization = PRIMARY_CONTEXT_INIT
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    if let Some(context) = PRIMARY_CONTEXT.get() {
        return Ok(context.clone());
    }

    let context = CudaContext::new(0)?;
    match PRIMARY_CONTEXT.set(context.clone()) {
        Ok(()) => Ok(context),
        Err(context) => Ok(PRIMARY_CONTEXT.get().cloned().unwrap_or(context)),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::shared_primary_context;

    #[test]
    fn primary_context_remains_owned_between_callers() {
        let first = match shared_primary_context() {
            Ok(context) => context,
            Err(error) => {
                eprintln!("CUDA unavailable; skipping shared-context test: {error}");
                return;
            }
        };
        let identity = Arc::as_ptr(&first);
        drop(first);

        let second = shared_primary_context().expect("an initialized CUDA context remains usable");
        assert_eq!(identity, Arc::as_ptr(&second));
    }
}
