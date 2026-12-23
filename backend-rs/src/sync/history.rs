//! Member-local observations. Only a terminal import counts as a successful read.
//! A bank may rotate a grant and still fail to return a usable portfolio.
use axum::{Json, extract::State};
use chrono::{DateTime, Utc};
use http::StatusCode;
use serde::Serialize;

use crate::ledger::sidecar::{SidecarErrorCode, SourceSyncResult};
use crate::sync::continuity::{self, Change, Target};
use crate::sync::member_sync::Source;
use crate::{AppState, auth::Auth, db, db::AsDbHandle, error::AppResult};

#[derive(Clone, Copy, Debug)]
pub(crate) enum Stage {
    Queue,
    Session,
    Read,
    Collection,
    Import,
}

impl Stage {
    fn name(self) -> &'static str {
        match self {
            Self::Queue => "queue",
            Self::Session => "session",
            Self::Read => "read",
            Self::Collection => "collection",
            Self::Import => "import",
        }
    }
}

pub(crate) enum Event<'a> {
    SignedIn,
    Renewed,
    Synced,
    Failed(Stage, Option<&'a str>),
}

// The sidecar is a separate process. Never persist its detail text, an unknown
// code, raw HTTP errors, identifiers, or a token fingerprint.
fn safe_code(code: &str) -> Option<&'static str> {
    match code {
        "ENABLE_BANKING_SESSION_EXPIRED" => Some("ENABLE_BANKING_SESSION_EXPIRED"),
        "ENABLE_BANKING_NO_ACCOUNTS" => Some("ENABLE_BANKING_NO_ACCOUNTS"),
        "REAUTH_REQUIRED" => Some("REAUTH_REQUIRED"),
        "LOCAL_SESSION_MISSING" => Some("LOCAL_SESSION_MISSING"),
        "HUMAN_VERIFICATION_REQUIRED" => Some("HUMAN_VERIFICATION_REQUIRED"),
        "REVOLUT_TIMEOUT" => Some("REVOLUT_TIMEOUT"),
        _ => code.parse::<SidecarErrorCode>().ok().map(|c| c.as_str()),
    }
}

/// Synchronous importers return different data and errors to their callers.
/// Observe their terminal result once, preserving the original return value.
/// Call only after a connection was found and the import transaction ended.
pub(crate) async fn imported<T, E>(
    state: &AppState,
    member: i64,
    source: Source,
    result: Result<T, E>,
    error_code: impl FnOnce(&E) -> Option<&str>,
) -> Result<T, E> {
    let event = match &result {
        Ok(_) => Event::Synced,
        Err(error) => Event::Failed(Stage::Read, error_code(error)),
    };
    record(state, member, source, None, event).await;
    result
}

pub(crate) async fn record(
    state: &AppState,
    member: i64,
    source: impl Into<Source>,
    started: Option<DateTime<Utc>>,
    event: Event<'_>,
) {
    record_at(state, member, source, 0, started, event).await;
}

/// For a provider that serves several banks: `slot` is the local id of the connection. The history
/// itself never shows it.
pub(crate) async fn record_at(
    state: &AppState,
    member: i64,
    source: impl Into<Source>,
    slot: i64,
    started: Option<DateTime<Utc>>,
    event: Event<'_>,
) {
    // The same typed registry drives scheduling and diagnostics. Retries
    // belong to the original connection and must not invent another bank.
    let source = match source.into() {
        Source::EnableBankingRetry => Source::EnableBanking,
        source => source,
    }
    .id();
    if matches!(event, Event::SignedIn) {
        state.sync.flights.release(source, member, slot);
    }
    // Separate transaction after the authoritative write. A full history
    // table or a failed cleanup must never roll back a renewed grant.
    let target = Target {
        member,
        source,
        slot,
    };
    if append(state, target, started, event).await.is_err() {
        tracing::warn!("Could not store sync diagnostic for {source}");
    }
}

async fn append(
    state: &AppState,
    target: Target,
    started: Option<DateTime<Utc>>,
    event: Event<'_>,
) -> sqlx::Result<()> {
    let at = state.clock.now();
    let Target { member, source, .. } = target;
    let (kind, stage, code, change) = match event {
        Event::SignedIn => ("signedIn", None, None, Change::SignedIn),
        Event::Renewed => ("renewed", None, None, Change::Renewed),
        Event::Synced => ("synced", None, None, Change::Synced),
        Event::Failed(step, raw) => {
            let code = raw.and_then(safe_code);
            let refused =
                code.filter(|code| SourceSyncResult::requires_sign_in(source, Some(code), None));
            let stage = match (step, code) {
                (Stage::Read, _) if refused.is_some() => Stage::Session,
                (Stage::Read, Some("PORTFOLIO_INCOMPLETE")) => Stage::Collection,
                _ => step,
            };
            let change = refused.map_or(Change::Failed, Change::Refused);
            ("failed", Some(stage.name()), code, change)
        }
    };
    let mut tx = state.db.begin().await?;
    // A Revolut login may reuse its storage row. Carry forward only a
    // witnessed sign-in. Never infer the start from the first scheduled read.
    let started: Option<DateTime<Utc>> = db::query_scalar(
        "INSERT INTO sync_history (member_id, source, occurred_at, started_at, kind, stage, code) \
         VALUES ($1, $2, $3, COALESCE($4, (SELECT started_at FROM sync_history \
          WHERE member_id = $1 AND source = $2 ORDER BY id DESC LIMIT 1)), $5, $6, $7) \
         RETURNING started_at",
    )
    .bind(member)
    .bind(source)
    .bind(at)
    .bind(if kind == "signedIn" {
        Some(started.unwrap_or(at))
    } else {
        started
    })
    .bind(kind)
    .bind(stage)
    .bind(code)
    .fetch_one(&mut tx)
    .await?;
    let today = state.clock.today();
    continuity::observe(&mut tx.as_handle(), target, change, started, at, today).await?;
    // Use insertion order even if the device clock changes or two events
    // share the same timestamp.
    db::query(
        "DELETE FROM sync_history WHERE member_id = $1 AND source = $2 \
        AND id < (SELECT id FROM sync_history WHERE member_id = $1 AND source = $2 \
        ORDER BY id DESC LIMIT 1 OFFSET 29)",
    )
    .bind(member)
    .bind(source)
    .execute(&mut tx)
    .await?;
    tx.commit().await
}

#[derive(db::DbFromRow, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Entry {
    source: String,
    at: DateTime<Utc>,
    started_at: Option<DateTime<Utc>>,
    kind: String,
    stage: Option<String>,
    code: Option<String>,
    needs_reauth: bool,
}

pub(crate) async fn list(State(state): State<AppState>, auth: Auth) -> AppResult<Json<Vec<Entry>>> {
    let mut entries: Vec<Entry> = db::query_as(
        "SELECT source, occurred_at AS at, started_at, kind, stage, code, FALSE AS needs_reauth \
         FROM sync_history WHERE member_id = $1 ORDER BY id DESC",
    )
    .bind(auth.member_id)
    .fetch_all(&state.db)
    .await?;
    for entry in &mut entries {
        let Some(code) = entry.code.as_deref() else {
            continue;
        };
        entry.needs_reauth = SourceSyncResult::requires_sign_in(&entry.source, Some(code), None);
    }
    Ok(Json(entries))
}

pub(crate) async fn clear(State(state): State<AppState>, auth: Auth) -> AppResult<StatusCode> {
    db::query("DELETE FROM sync_history WHERE member_id = $1")
        .bind(auth.member_id)
        .execute(&state.db)
        .await?;
    continuity::erase(&state, auth.member_id).await?;
    Ok(StatusCode::NO_CONTENT)
}
