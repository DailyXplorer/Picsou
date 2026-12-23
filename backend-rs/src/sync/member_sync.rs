//! One ordered import per member for the scheduler, startup and MCP. A failed
//! source yields its own result so the remaining imports can still run.

mod plan;

pub use plan::{CANONICAL_ORDER, Connector};
pub(crate) use plan::{PLAN, Scope, Source};

use std::collections::HashSet;
use std::panic::AssertUnwindSafe;

use async_trait::async_trait;
use futures::FutureExt;

use super::flight::Flight;
use super::{enable_banking, exchanges, finary, ibkr, louve, simplefin, wallets, wise, yomoni};
use crate::AppState;
use crate::ledger::reconstruct;
use crate::ledger::sidecar::{SidecarErrorCode, SourceSyncResult, SyncStatus};
use crate::ledger::transfers;

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ManualStep {
    source: &'static str,
    sign_in_codes: Vec<&'static str>,
}

/// The UI can start existing manual routes in plan order without learning
/// scheduler-only privileges or collecting account identifiers here. The
/// adapters still enforce member scope, rate limits and interactive challenges.
pub(crate) async fn manual_plan(_auth: crate::auth::Auth) -> axum::Json<Vec<ManualStep>> {
    let mut steps = Vec::new();
    for &(source, _) in PLAN {
        // The retry pass is internal. Finary requires a separate user preview.
        if matches!(source, Source::EnableBankingRetry | Source::Finary) {
            continue;
        }
        let source = source.id();
        let sign_in_codes = SidecarErrorCode::ALL
            .iter()
            .map(|code| code.as_str())
            .chain([
                "LOCAL_SESSION_MISSING",
                "REAUTH_REQUIRED",
                "ENABLE_BANKING_NO_ACCOUNTS",
                "ENABLE_BANKING_SESSION_EXPIRED",
            ])
            .filter(|code| SourceSyncResult::requires_sign_in(source, Some(code), None))
            .collect();
        steps.push(ManualStep {
            source,
            sign_in_codes,
        });
    }
    axum::Json(steps)
}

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

/// A stored API connection can run without a browser. Do not send an
/// explicitly refused token again in the background. ERROR alone is not a
/// refusal and a member can still deliberately retry through the manual API.
pub(crate) async fn sync_stored<C, T, E, F>(
    source: Source,
    connection: sqlx::Result<Option<C>>,
    status: impl FnOnce(&C) -> &str,
    run: impl FnOnce(C) -> F,
    code: impl FnOnce(&E) -> Option<&str>,
) -> SourceSyncResult
where
    F: Future<Output = Result<T, E>>,
{
    let id = source.id();
    let stored = match connection {
        Ok(Some(stored)) => stored,
        Ok(None) => return result(id, SyncStatus::SkippedNotConnected, "No connection"),
        Err(_) => {
            tracing::error!("Could not load {id} connection");
            return result(id, SyncStatus::Failed, "Unexpected sync error");
        }
    };
    if status(&stored) == "REAUTH_REQUIRED" {
        return result(id, SyncStatus::NeedsReauth, "Reauthentication required");
    }
    match run(stored).await {
        Ok(_) => result(id, SyncStatus::Synced, ""),
        Err(error) => SourceSyncResult::from_sync_exception(id, code(&error), None),
    }
}

/// Every source of the member, joining the round already running if there is one.
pub async fn resync_scheduled(state: &AppState, member_id: i64) -> Vec<SourceSyncResult> {
    round(state, member_id).await
}

pub(crate) fn round(state: &AppState, member_id: i64) -> Flight<Vec<SourceSyncResult>> {
    let app = state.clone();
    let run = async move {
        let running = app.sync.rounds.begin(member_id, app.clock.now());
        run_plan(&app, member_id, |_, _| true, &|rank, status| {
            running.done(rank, status)
        })
        .await
    };
    state.sync.flights.join("all", member_id, 0, run)
}

pub(crate) async fn resync_scope(
    state: &AppState,
    member_id: i64,
    scope: Scope,
) -> Vec<SourceSyncResult> {
    if scope == Scope::Full {
        return round(state, member_id).await;
    }
    run_plan(state, member_id, |_, group| scope == group, &|_, _| ()).await
}

/// Explicit picks follow the same order, ignoring unknown ids.
pub async fn resync_for_user(
    state: &AppState,
    member_id: i64,
    sources: Option<&HashSet<String>>,
) -> Vec<SourceSyncResult> {
    let picked = |source: Source, _| sources.is_none_or(|s| s.contains(source.id()));
    run_plan(state, member_id, picked, &|_, _| ()).await
}

#[derive(Clone, Copy, PartialEq)]
enum Lane {
    /// Revolut must own its IBANs before Enable Banking matches them.
    Revolut,
    /// No reason to wait for Revolut, whose read can take minutes.
    Others,
    /// Finary maps its accounts onto those the banks imported.
    Last,
}

const fn lane(source: Source) -> Lane {
    match source {
        Source::Direct(Connector::Revolut) | Source::EnableBanking | Source::EnableBankingRetry => {
            Lane::Revolut
        }
        Source::Finary => Lane::Last,
        _ => Lane::Others,
    }
}

/// Runs the chosen steps and gives their results in plan order. `done` hears of each one as it
/// ends, with its place in the plan.
async fn run_plan(
    state: &AppState,
    member_id: i64,
    includes: impl Fn(Source, Scope) -> bool,
    done: &(dyn Fn(usize, SyncStatus) + Sync),
) -> Vec<SourceSyncResult> {
    let steps: Vec<(usize, Source)> = PLAN
        .iter()
        .enumerate()
        .filter(|&(_, &(source, group))| includes(source, group))
        .map(|(rank, &(source, _))| (rank, source))
        .collect();
    let run = |lane| run_lane(state, member_id, &steps, lane, done);
    let (mut results, others) = tokio::join!(run(Lane::Revolut), run(Lane::Others));
    results.extend(others);
    results.extend(run(Lane::Last).await);
    results.sort_by_key(|&(rank, _)| rank);
    let results: Vec<_> = results.into_iter().map(|(_, result)| result).collect();
    after_import(state, member_id, &results).await;
    results
}

async fn run_lane(
    state: &AppState,
    member_id: i64,
    steps: &[(usize, Source)],
    wanted: Lane,
    done: &(dyn Fn(usize, SyncStatus) + Sync),
) -> Vec<(usize, SourceSyncResult)> {
    let mut results = Vec::new();
    for &(rank, source) in steps {
        if lane(source) == wanted {
            let result = execute_source(state, source, member_id).await;
            done(rank, result.status);
            results.push((rank, result));
        }
    }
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
            // The common boundary also catches adapters that fail before
            // returning a typed result. Never retain the panic payload.
            use super::history::{self, Event, Stage};
            history::record(
                state,
                member_id,
                source,
                None,
                Event::Failed(Stage::Read, Some("INTERNAL_ERROR")),
            )
            .await;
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
