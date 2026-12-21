//! One ordered import per member for the scheduler, startup and MCP. A failed
//! source yields its own result so the remaining imports can still run.

mod plan;

pub use plan::{CANONICAL_ORDER, Connector};
pub(crate) use plan::{PLAN, Scope, Source};

use std::collections::HashSet;
use std::panic::AssertUnwindSafe;

use async_trait::async_trait;
use futures::FutureExt;

use super::{enable_banking, exchanges, finary, ibkr, louve, simplefin, wallets, wise, yomoni};
use crate::AppState;
use crate::ledger::reconstruct;
use crate::ledger::sidecar::{SourceSyncResult, SyncStatus};
use crate::ledger::transfers;

/// Each connector decides whether the saved session can run without user input.
#[async_trait]
pub trait SidecarSources: Send + Sync {
    async fn resync_connector(
        &self,
        state: &AppState,
        connector: Connector,
        member_id: i64,
    ) -> SourceSyncResult;
}

impl dyn SidecarSources {
    /// Resolve a single named request at the boundary. An unknown source never
    /// means the member is disconnected.
    pub async fn resync_reporting(
        &self,
        state: &AppState,
        id: &str,
        member_id: i64,
    ) -> SourceSyncResult {
        let connector = PLAN.iter().find_map(|&(source, _)| match source {
            Source::Direct(connector) if connector.id() == id => Some(connector),
            _ => None,
        });
        match connector {
            Some(connector) => self.resync_connector(state, connector, member_id).await,
            None => result(id, SyncStatus::Failed, "Unknown sync source"),
        }
    }
}

/// What every sidecar service reports for a member without a session.
pub struct NoSidecarSessions;

#[async_trait]
impl SidecarSources for NoSidecarSessions {
    async fn resync_connector(
        &self,
        _state: &AppState,
        connector: Connector,
        _member_id: i64,
    ) -> SourceSyncResult {
        result(
            connector.id(),
            SyncStatus::SkippedNotConnected,
            "No active session",
        )
    }
}

/// Scheduled and full member syncs share the same sources and post-import work.
pub async fn resync_scheduled(state: &AppState, member_id: i64) -> Vec<SourceSyncResult> {
    resync_scope(state, member_id, Scope::Full).await
}

pub(crate) async fn resync_scope(
    state: &AppState,
    member_id: i64,
    scope: Scope,
) -> Vec<SourceSyncResult> {
    run_plan(state, member_id, |_, group| {
        scope == Scope::Full || scope == group
    })
    .await
}

/// Explicit picks follow the same order, ignoring unknown ids.
pub async fn resync_for_user(
    state: &AppState,
    member_id: i64,
    sources: Option<&HashSet<String>>,
) -> Vec<SourceSyncResult> {
    run_plan(state, member_id, |source, _| {
        sources.is_none_or(|s| s.contains(source.id()))
    })
    .await
}

async fn run_plan(
    state: &AppState,
    member_id: i64,
    includes: impl Fn(Source, Scope) -> bool,
) -> Vec<SourceSyncResult> {
    let mut results = Vec::new();
    for &(source, group) in PLAN {
        if includes(source, group) {
            results.push(execute_source(state, source, member_id).await);
        }
    }
    after_import(state, member_id, &results).await;
    results
}

async fn after_import(state: &AppState, member_id: i64, results: &[SourceSyncResult]) {
    transfers::after_import(
        &state.db,
        &*state.ledger.dividends,
        member_id,
        state.clock.today(),
        state.clock.now(),
    )
    .await;
    // Back-propagate the ledger into the balance curves of the member's non-sidecar accounts
    // once per cycle, and only when a source actually imported something (sidecar banks are
    // swept by their own queued job): a failure is logged and never fails the sync.
    if !results.iter().any(|r| r.status == SyncStatus::Synced) {
        return;
    }
    if let Err(e) = reconstruct::reconstruct_member_accounts(state, member_id).await {
        tracing::warn!("History reconstruction failed (member={member_id}): {e}");
    }
}

async fn execute_source(state: &AppState, source: Source, member_id: i64) -> SourceSyncResult {
    let run = AssertUnwindSafe(run_source(state, source, member_id)).catch_unwind();
    match run.await {
        Ok(result) => result,
        Err(_) => {
            let source = source.id();
            tracing::error!("{source} sync failed unexpectedly for member {member_id}");
            result(source, SyncStatus::Failed, "Unexpected sync error")
        }
    }
}

async fn run_source(state: &AppState, source: Source, member_id: i64) -> SourceSyncResult {
    match source {
        Source::EnableBanking => enable_banking::resync_all_reporting(state, member_id).await,
        Source::EnableBankingRetry => {
            enable_banking::retry_failed_reporting(state, member_id).await
        }
        Source::Ibkr => ibkr::resync_reporting(state, member_id).await,
        Source::SimpleFin => simplefin::resync_reporting(state, member_id).await,
        Source::Wise => wise::resync_reporting(state, member_id).await,
        Source::Yomoni => yomoni::resync_reporting(state, member_id).await,
        Source::Exchanges => exchanges::resync_all_reporting(state, member_id).await,
        Source::Wallets => match wallets::resync_all(state, member_id).await {
            Ok(summary) => wallets_result(&summary),
            Err(e) => {
                tracing::error!("Could not list the wallets of member {member_id}: {e}");
                result("wallets", SyncStatus::Failed, "Unexpected sync error")
            }
        },
        Source::Finary => match finary::auto_sync(state, member_id).await {
            Ok(response) => finary_result(response.status),
            Err(e) => {
                tracing::error!("Finary sync failed unexpectedly for member {member_id}: {e}");
                result("finary", SyncStatus::Failed, "Unexpected sync error")
            }
        },
        Source::Louve => louve::resync_reporting(state, member_id).await,
        Source::Direct(connector) => {
            state
                .sync
                .sidecars()
                .resync_connector(state, connector, member_id)
                .await
        }
    }
}

fn wallets_result(summary: &wallets::ResyncSummary) -> SourceSyncResult {
    if summary.total == 0 {
        result("wallets", SyncStatus::SkippedNotConnected, "No wallets")
    } else if !summary.failed.is_empty() {
        result("wallets", SyncStatus::Failed, "Some wallet chains failed")
    } else {
        result("wallets", SyncStatus::Synced, "")
    }
}

fn finary_result(status: finary::AutoSyncStatus) -> SourceSyncResult {
    use finary::AutoSyncStatus::*;
    match status {
        Ok => result("finary", SyncStatus::Synced, ""),
        TotpRequired => result("finary", SyncStatus::NeedsReauth, "TOTP required"),
        NeedsMapping => result(
            "finary",
            SyncStatus::Synced,
            "Manual mapping still required",
        ),
        NotConnected => result(
            "finary",
            SyncStatus::SkippedNotConnected,
            "No connected Finary session",
        ),
    }
}

fn result(source: &str, status: SyncStatus, message: &str) -> SourceSyncResult {
    SourceSyncResult {
        source: source.to_owned(),
        status,
        message: message.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finary_statuses_map_as_member_sync_does() {
        use finary::AutoSyncStatus::*;
        assert_eq!(finary_result(Ok).status, SyncStatus::Synced);
        assert_eq!(
            finary_result(NeedsMapping).message,
            "Manual mapping still required"
        );
        assert_eq!(finary_result(TotpRequired).status, SyncStatus::NeedsReauth);
        assert_eq!(
            finary_result(NotConnected).status,
            SyncStatus::SkippedNotConnected
        );
    }

    #[test]
    fn wallet_summary_maps_to_one_result() {
        let summary = |total, failed: Vec<wallets::Chain>| wallets::ResyncSummary {
            total,
            succeeded: total - failed.len(),
            failed,
        };
        assert_eq!(wallets_result(&summary(0, vec![])).message, "No wallets");
        assert_eq!(
            wallets_result(&summary(2, vec![])).status,
            SyncStatus::Synced
        );
        let first = wallets::Chain::ALL[0];
        assert_eq!(
            wallets_result(&summary(2, vec![first])).message,
            "Some wallet chains failed"
        );
    }
}
