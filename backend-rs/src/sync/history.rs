//! Member-local observations. Only a terminal import counts as a successful read.
//! A bank may rotate a grant and still fail to return a usable portfolio.
use axum::{Json, extract::State};
use chrono::{DateTime, Utc};
use http::StatusCode;
use serde::Serialize;

use crate::ledger::sidecar::{SidecarBank, SidecarErrorCode};
use crate::{AppState, auth::Auth, db, error::AppResult};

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
        "LOCAL_SESSION_MISSING" => Some("LOCAL_SESSION_MISSING"),
        "HUMAN_VERIFICATION_REQUIRED" => Some("HUMAN_VERIFICATION_REQUIRED"),
        "REVOLUT_TIMEOUT" => Some("REVOLUT_TIMEOUT"),
        _ => code.parse::<SidecarErrorCode>().ok().map(|c| c.as_str()),
    }
}

pub(crate) async fn record(
    state: &AppState,
    member: i64,
    source: &'static str,
    started: Option<DateTime<Utc>>,
    event: Event<'_>,
) {
    // Separate transaction after the authoritative write. A full history
    // table or a failed cleanup must never roll back a renewed grant.
    if append(state, member, source, started, event).await.is_err() {
        tracing::warn!("Could not store sync diagnostic for {source}");
    }
}

async fn append(
    state: &AppState,
    member: i64,
    source: &'static str,
    started: Option<DateTime<Utc>>,
    event: Event<'_>,
) -> sqlx::Result<()> {
    let at = state.clock.now();
    let (kind, stage, code) = match event {
        Event::SignedIn => ("signedIn", None, None),
        Event::Renewed => ("renewed", None, None),
        Event::Synced => ("synced", None, None),
        Event::Failed(step, raw) => ("failed", Some(step.name()), raw.and_then(safe_code)),
    };
    let mut tx = state.db.begin().await?;
    // A Revolut login may reuse its storage row. Carry forward only a
    // witnessed sign-in. Never infer the start from the first scheduled read.
    db::query(
        "INSERT INTO sync_history (member_id, source, occurred_at, started_at, kind, stage, code) \
         VALUES ($1, $2, $3, COALESCE($4, (SELECT started_at FROM sync_history \
          WHERE member_id = $1 AND source = $2 ORDER BY id DESC LIMIT 1)), $5, $6, $7)",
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
    .execute(&mut tx)
    .await?;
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
        entry.needs_reauth = match (SidecarBank::from_source(&entry.source), code.parse()) {
            (Some(bank), Ok(error)) => bank.needs_reauth(error),
            _ => matches!(code, "SESSION_EXPIRED" | "LOCAL_SESSION_MISSING"),
        };
    }
    Ok(Json(entries))
}

pub(crate) async fn clear(State(state): State<AppState>, auth: Auth) -> AppResult<StatusCode> {
    db::query("DELETE FROM sync_history WHERE member_id = $1")
        .bind(auth.member_id)
        .execute(&state.db)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}
