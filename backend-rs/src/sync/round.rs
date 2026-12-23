//! One round over a member's connections, whoever starts it.
//!
//! The daily job, the catch-up after a start, an MCP full sync and "Sync all" run the same plan
//! with the same rules. A request that meets a running round joins it, and the dialog reads its
//! progress here. It stays in memory: a restart ends the round, and each connection keeps its own
//! last result in the database.

use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard, PoisonError};

use axum::http::StatusCode;
use axum::{Json, extract::State};
use chrono::{DateTime, Utc};
use serde::Serialize;

use crate::AppState;
use crate::auth::Auth;
use crate::connectors::sidecar::web;
use crate::error::AppResult;
use crate::http::client_ip::ClientIp;
use crate::http::rate_limit::policies;
use crate::ledger::sidecar::SyncStatus;
use crate::sync::member_sync::{self, PLAN};

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Round {
    running: bool,
    started_at: DateTime<Utc>,
    /// In plan order. Enable Banking has two steps: its consents, then those that failed before.
    steps: Vec<Step>,
}

#[derive(Clone, Serialize)]
struct Step {
    source: &'static str,
    /// Absent until the step ends.
    #[serde(skip_serializing_if = "Option::is_none")]
    outcome: Option<SyncStatus>,
}

/// The current round of each member, or their last one.
#[derive(Default)]
pub struct Rounds(Mutex<HashMap<i64, Round>>);

impl Rounds {
    pub(crate) fn begin(&self, member: i64, started_at: DateTime<Utc>) -> Running<'_> {
        let steps = PLAN.iter().map(|&(source, _)| Step {
            source: source.connection().id(),
            outcome: None,
        });
        let round = Round {
            running: true,
            started_at,
            steps: steps.collect(),
        };
        self.rounds().insert(member, round);
        Running {
            rounds: self,
            member,
        }
    }

    fn rounds(&self) -> MutexGuard<'_, HashMap<i64, Round>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Ends the round when dropped, so a round that panics or is cancelled never reads as running.
pub(crate) struct Running<'a> {
    rounds: &'a Rounds,
    member: i64,
}

impl Running<'_> {
    /// `rank` is the place of the step in the plan.
    pub(crate) fn done(&self, rank: usize, outcome: SyncStatus) {
        if let Some(round) = self.rounds.rounds().get_mut(&self.member) {
            round.steps[rank].outcome = Some(outcome);
        }
    }
}

impl Drop for Running<'_> {
    fn drop(&mut self) {
        if let Some(round) = self.rounds.rounds().get_mut(&self.member) {
            round.running = false;
        }
    }
}

/// Starts a round, or joins the one already running.
pub(crate) async fn start(
    State(state): State<AppState>,
    auth: Auth,
    ip: ClientIp,
) -> AppResult<(StatusCode, Json<Option<Round>>)> {
    web::consume(
        &state,
        &policies::SYNC_ALL,
        &ip,
        "Too many syncs. Please wait before trying again.",
    )?;
    let mut round = member_sync::round(&state, auth.member_id);
    // The first poll registers the round, so the answer already describes it.
    let _ = futures::poll!(&mut round);
    // Its own task: closing the window does not stop it.
    tokio::spawn(round);
    Ok((StatusCode::ACCEPTED, view(&state, auth.member_id)))
}

/// The current round or the last one, null when there was none since Picsou started.
pub(crate) async fn progress(State(state): State<AppState>, auth: Auth) -> Json<Option<Round>> {
    view(&state, auth.member_id)
}

fn view(state: &AppState, member: i64) -> Json<Option<Round>> {
    Json(state.sync.rounds.rounds().get(&member).cloned())
}
