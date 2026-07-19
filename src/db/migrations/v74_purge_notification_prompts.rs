//! Migration step 74: purge system-generated "prompts" that the observe endpoint
//! wrongly persisted before the SF4 guard, cascading away the garbage session
//! mandates derived from them.
//!
//! # The bug (SF4)
//!
//! Claude Code fires the UserPromptSubmit hook with a background-task-completion
//! `<task-notification>` (or a `[SYSTEM NOTIFICATION - NOT USER INPUT]` block) as
//! the "prompt" when a task finishes. `session_observe` persisted, embedded, and
//! ran mandate extraction over that text — so the embedded agent-report /
//! notification prose produced garbage `session_mandates` such as
//! `Never: "BUT it has never run"` and `FromNowOn: "A task-notification fires each
//! time this agent stops"`, which were then re-injected into every prompt.
//! `src/sessions::is_system_generated_prompt` now short-circuits these at the
//! endpoint, so this step is a one-time cleanup of the rows already written.
//!
//! # Why the delete is safe + precise
//!
//! `session_mandates.source_prompt_id` references `session_prompts(id)`
//! `ON DELETE CASCADE`, so deleting a notification prompt automatically removes
//! exactly the mandates derived from it — no risk of dropping a mandate from a
//! genuine user prompt. `memory_observations.source_prompt_id` is
//! `ON DELETE SET NULL`, so any observation keeps its content with a nulled
//! source. The predicates are anchored to the prompt head (`LIKE '<task…>%'` /
//! `LIKE '[SYSTEM NOTIFICATION%'`) or the unique harness boilerplate sentence, so
//! a real user prompt that merely *mentions* notifications is not matched.
//!
//! Idempotent: a second run matches nothing once the rows are gone.

use sqlx::PgPool;

pub(super) const PURGE_NOTIFICATION_PROMPTS: i32 = 74;
pub(super) const PURGE_NOTIFICATION_PROMPTS_NAME: &str = "purge_notification_prompts";

pub(super) async fn apply(pool: &PgPool) -> Result<(), sqlx::Error> {
    sqlx::query(
        "DELETE FROM session_prompts
          WHERE prompt_text LIKE '<task-notification>%'
             OR prompt_text LIKE '[SYSTEM NOTIFICATION%'
             OR prompt_text LIKE '%This is an automated background-task event, NOT a message from the user%'",
    )
    .execute(pool)
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn step_version_is_stable() {
        assert_eq!(PURGE_NOTIFICATION_PROMPTS, 74);
        assert_eq!(
            PURGE_NOTIFICATION_PROMPTS_NAME,
            "purge_notification_prompts"
        );
    }
}
