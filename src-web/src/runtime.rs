//! Service-owned task lifetime and shutdown.

use tokio_util::{sync::CancellationToken, task::TaskTracker};

use crate::state::AppStateRef;

#[cfg(test)]
mod tests;

#[derive(Clone, Default)]
pub(crate) struct WorkerRuntime {
    pub(crate) shutdown: CancellationToken,
    pub(crate) tasks: TaskTracker,
}

/// Owns the lifetime of all service workers, including account sync and event forwarding.
pub struct BackgroundTasks {
    runtime: WorkerRuntime,
}

impl BackgroundTasks {
    pub(crate) fn start(state: AppStateRef) -> Self {
        let runtime = state.runtime.clone();
        runtime.tasks.spawn(crate::run_background_tasks(state));
        // The tracked supervisor registers child tasks before it exits.
        runtime.tasks.close();
        Self { runtime }
    }

    pub fn shutdown_token(&self) -> CancellationToken {
        self.runtime.shutdown.clone()
    }

    pub async fn shutdown(self) {
        self.runtime.shutdown.cancel();
        self.runtime.tasks.wait().await;
    }
}

impl Drop for BackgroundTasks {
    fn drop(&mut self) {
        self.runtime.shutdown.cancel();
    }
}
