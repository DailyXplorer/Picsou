//! Background imports for banks with queued sessions. The queue future stays
//! unpolled until the member has an eligible session and no job in flight.

use crate::AppState;
use crate::error::{AppError, AppResult};
use crate::ledger::sidecar::{SidecarBank, SourceSyncResult, SyncStatus, session};

pub(crate) async fn report<T>(
    state: &AppState,
    member_id: i64,
    bank: SidecarBank,
    queue: impl Future<Output = AppResult<T>>,
) -> SourceSyncResult {
    let source = bank.source();
    let result = |status, message: &str| SourceSyncResult {
        source: source.to_owned(),
        status,
        message: message.to_owned(),
    };
    let disconnected = || result(SyncStatus::SkippedNotConnected, "No active session");
    let outcome = async {
        let Some(current) = session::find(&state.db, member_id, bank).await? else {
            return Ok(disconnected());
        };
        if !current.active {
            return Ok(match current.error {
                Some(code) if bank.needs_reauth(code) => {
                    result(SyncStatus::NeedsReauth, code.as_str())
                }
                Some(code) => result(SyncStatus::Failed, code.as_str()),
                None => disconnected(),
            });
        }
        // If this job finishes before we could acquire the lock, a second
        // enqueue would repeat the import. The existing job covers this run.
        if current.status.in_flight() {
            return Ok(result(SyncStatus::Queued, "Import already in progress"));
        }
        queue.await?;
        Ok::<_, AppError>(result(SyncStatus::Queued, ""))
    }
    .await;

    match outcome {
        Ok(outcome) => outcome,
        Err(AppError::NotFound(_)) => result(SyncStatus::SkippedNotConnected, "Member not found"),
        Err(AppError::Coded { code, .. }) => {
            // Provider details and undeclared codes must never reach an MCP response.
            match bank.parse(Some(&code)) {
                Some(code) if bank.needs_reauth(code) => {
                    result(SyncStatus::NeedsReauth, code.as_str())
                }
                _ => result(SyncStatus::Failed, "Sync failed"),
            }
        }
        Err(AppError::Status { status, .. })
            if status == http::StatusCode::UNPROCESSABLE_ENTITY =>
        {
            result(SyncStatus::Failed, "Sync failed")
        }
        Err(AppError::Internal(detail)) if detail.starts_with("database") => {
            tracing::error!("Database error during scheduled {source} sync (member={member_id})");
            result(SyncStatus::Failed, "Database error")
        }
        Err(_) => {
            tracing::error!("Unexpected scheduled {source} sync failure (member={member_id})");
            result(SyncStatus::Failed, "Unexpected sync error")
        }
    }
}
