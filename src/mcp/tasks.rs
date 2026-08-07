//! Task store for long-running MCP operations (e.g., reindex).
//!
//! Tracks task lifecycle via `DashMap<String, TaskState>` for concurrent access.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use chrono::Utc;
use dashmap::DashMap;
use rmcp::model::{Task, TaskStatus};

/// Internal state for a tracked task.
pub struct TaskState {
    /// MCP task metadata.
    pub task: Task,
    /// The result payload (populated on completion).
    pub result: Option<serde_json::Value>,
    /// Flag that workers check to support cancellation.
    pub cancel_flag: Arc<AtomicBool>,
}

/// Concurrent store for active and completed tasks.
pub struct TaskStore {
    tasks: DashMap<String, TaskState>,
}

impl Default for TaskStore {
    fn default() -> Self {
        Self::new()
    }
}

impl TaskStore {
    pub fn new() -> Self {
        Self {
            tasks: DashMap::new(),
        }
    }

    /// Create a new task in `Working` status. Returns (task_id, cancel_flag).
    pub fn create_task(&self, tool_name: &str) -> (String, Arc<AtomicBool>) {
        let task_id = uuid::Uuid::new_v4().to_string();
        let now = Utc::now().to_rfc3339();
        let cancel_flag = Arc::new(AtomicBool::new(false));

        let task = Task::new(task_id.clone(), TaskStatus::Working, now.clone(), now)
            .with_status_message(format!("{} starting...", tool_name))
            .with_poll_interval(1000);

        self.tasks.insert(
            task_id.clone(),
            TaskState {
                task,
                result: None,
                cancel_flag: Arc::clone(&cancel_flag),
            },
        );

        (task_id, cancel_flag)
    }

    /// Rehydrate a durable queued task after daemon restart. The returned
    /// cancellation flag is installed in the normal live task store, so both
    /// MCP task cancellation and analysis cancellation stop the resumed worker
    /// promptly instead of merely preventing its final database commit.
    pub fn restore_working_task(
        &self,
        task_id: &str,
        tool_name: &str,
        created_at: chrono::DateTime<Utc>,
    ) -> Arc<AtomicBool> {
        if let Some(existing) = self.tasks.get(task_id) {
            return Arc::clone(&existing.cancel_flag);
        }
        let now = Utc::now().to_rfc3339();
        let cancel_flag = Arc::new(AtomicBool::new(false));
        let task = Task::new(
            task_id.to_string(),
            TaskStatus::Working,
            created_at.to_rfc3339(),
            now,
        )
        .with_status_message(format!("{tool_name} resumed after daemon restart"))
        .with_poll_interval(1000);
        self.tasks.insert(
            task_id.to_string(),
            TaskState {
                task,
                result: None,
                cancel_flag: Arc::clone(&cancel_flag),
            },
        );
        cancel_flag
    }

    /// Update the progress message for a task.
    pub fn update_progress(&self, task_id: &str, message: &str) {
        if let Some(mut entry) = self.tasks.get_mut(task_id) {
            if matches!(
                &entry.task.status,
                TaskStatus::Completed | TaskStatus::Failed | TaskStatus::Cancelled
            ) {
                return;
            }
            entry.task = entry.task.clone().with_status_message(message);
            // Update the last_updated_at field
            entry.task.last_updated_at = Utc::now().to_rfc3339();
        }
    }

    /// Mark a task as completed with its result payload.
    pub fn complete_task(&self, task_id: &str, result: serde_json::Value) {
        if let Some(mut entry) = self.tasks.get_mut(task_id) {
            if matches!(
                &entry.task.status,
                TaskStatus::Completed | TaskStatus::Failed | TaskStatus::Cancelled
            ) {
                return;
            }
            entry.task.status = TaskStatus::Completed;
            entry.task.last_updated_at = Utc::now().to_rfc3339();
            entry.task = entry.task.clone().with_status_message("Completed");
            entry.result = Some(result);
        }
    }

    /// Mark a task as failed with an error message.
    pub fn fail_task(&self, task_id: &str, error: &str) {
        if let Some(mut entry) = self.tasks.get_mut(task_id) {
            if matches!(
                &entry.task.status,
                TaskStatus::Completed | TaskStatus::Failed | TaskStatus::Cancelled
            ) {
                return;
            }
            entry.task.status = TaskStatus::Failed;
            entry.task.last_updated_at = Utc::now().to_rfc3339();
            entry.task = entry.task.clone().with_status_message(error);
        }
    }

    /// Cancel a task. Sets the cancel flag and updates status.
    pub fn cancel_task(&self, task_id: &str) -> Option<Task> {
        if let Some(mut entry) = self.tasks.get_mut(task_id) {
            if matches!(
                &entry.task.status,
                TaskStatus::Completed | TaskStatus::Failed | TaskStatus::Cancelled
            ) {
                return Some(entry.task.clone());
            }
            entry.cancel_flag.store(true, Ordering::Release);
            entry.task.status = TaskStatus::Cancelled;
            entry.task.last_updated_at = Utc::now().to_rfc3339();
            entry.task = entry
                .task
                .clone()
                .with_status_message("Cancelled by client");
            Some(entry.task.clone())
        } else {
            None
        }
    }

    /// Get a task's current metadata.
    pub fn get_task(&self, task_id: &str) -> Option<Task> {
        self.tasks.get(task_id).map(|e| e.task.clone())
    }

    /// Get a task's result payload.
    pub fn get_result(&self, task_id: &str) -> Option<serde_json::Value> {
        self.tasks.get(task_id).and_then(|e| e.result.clone())
    }

    /// List all tasks.
    pub fn list_tasks(&self) -> Vec<Task> {
        self.tasks.iter().map(|e| e.task.clone()).collect()
    }
}

/// Reconstruct standard MCP task metadata from the durable analysis-run row.
/// This is used only when the in-memory task has been evicted or the daemon
/// restarted; live tasks continue to use their cancellation flag in TaskStore.
pub fn task_from_durable_analysis(row: &crate::analysis::store::DurableAnalysisTask) -> Task {
    let status = match row.status.as_str() {
        "completed" => TaskStatus::Completed,
        "failed" => TaskStatus::Failed,
        "cancelled" => TaskStatus::Cancelled,
        _ => TaskStatus::Working,
    };
    let updated = row
        .completed_at
        .or(row.started_at)
        .unwrap_or(row.created_at)
        .to_rfc3339();
    let message = row
        .error
        .clone()
        .or_else(|| {
            row.progress
                .get("message")
                .and_then(serde_json::Value::as_str)
                .map(str::to_string)
        })
        .or_else(|| {
            row.progress
                .get("phase")
                .and_then(serde_json::Value::as_str)
                .map(str::to_string)
        })
        .unwrap_or_else(|| row.status.clone());
    Task::new(
        row.task_id.clone(),
        status,
        row.created_at.to_rfc3339(),
        updated,
    )
    .with_status_message(message)
    .with_poll_interval(1000)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancellation_is_terminal() {
        let store = TaskStore::new();
        let (task_id, _) = store.create_task("reindex");
        store.cancel_task(&task_id).expect("task exists");
        store.update_progress(&task_id, "late progress");
        store.complete_task(&task_id, serde_json::json!({"late": true}));
        store.fail_task(&task_id, "late failure");

        let task = store.get_task(&task_id).expect("task exists");
        assert_eq!(task.status, TaskStatus::Cancelled);
        assert_eq!(task.status_message.as_deref(), Some("Cancelled by client"));
        assert!(store.get_result(&task_id).is_none());
    }

    #[test]
    fn completed_task_cannot_be_cancelled() {
        let store = TaskStore::new();
        let (task_id, _) = store.create_task("reindex");
        store.complete_task(&task_id, serde_json::json!({"ok": true}));
        let task = store.cancel_task(&task_id).expect("task exists");

        assert_eq!(task.status, TaskStatus::Completed);
        assert_eq!(
            store.get_result(&task_id),
            Some(serde_json::json!({"ok": true}))
        );
    }

    #[test]
    fn restored_task_uses_the_normal_cancellation_flag() {
        let store = TaskStore::new();
        let task_id = uuid::Uuid::new_v4().to_string();
        let cancel = store.restore_working_task(&task_id, "analysis_refresh", Utc::now());
        store.cancel_task(&task_id).expect("restored task exists");
        assert!(cancel.load(Ordering::Acquire));
        assert_eq!(
            store.get_task(&task_id).expect("restored task").status,
            TaskStatus::Cancelled
        );
    }
}
