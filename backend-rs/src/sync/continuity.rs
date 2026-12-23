//! How long each bank connection really lasts, measured on this instance only.
//!
//! A connection runs from one sign-in to the next, or to its removal. Its days keep counters, so a
//! long observation outlives the 30 events of `history`. Nothing here drives a sync, asks a bank
//! or leaves the instance: an observation can be wrong or lost without touching a connection.

use std::collections::{BTreeMap, HashSet};

use axum::{Json, extract::State};
use chrono::{DateTime, NaiveDate, TimeDelta, Utc};
use chrono_tz::Tz;
use serde::Serialize;

use crate::db::{self, AsDbHandle, DbHandle};
use crate::ledger::sidecar::SidecarBank;
use crate::sync::member_sync::Source;
use crate::{AppState, auth::Auth, error::AppResult};

/// Longer than the longest consent a bank grants today (180 days), so one is seen whole.
const RETENTION_DAYS: u64 = 200;
/// The run loop beats every five minutes; past two missed beats the computer was off or asleep.
pub const HEARTBEAT: std::time::Duration = std::time::Duration::from_secs(5 * 60);
const MISSED: TimeDelta = TimeDelta::minutes(11);
/// Some sign-ins are observed before their connection is stored, once the member picked accounts.
const SIGN_IN_GRACE: TimeDelta = TimeDelta::hours(1);

/// The connection an observation belongs to.
#[derive(Clone, Copy)]
pub(super) struct Target {
    pub member: i64,
    pub source: &'static str,
    /// Tells apart the banks one provider serves; 0 for a source with one connection per member.
    pub slot: i64,
}

#[derive(Clone, Copy)]
pub(super) enum Change {
    /// The member signed in: another connection starts, even at the same bank.
    SignedIn,
    Renewed,
    Synced,
    /// A read failed while the session may still be good.
    Failed,
    /// Only the member can go on, for this recognised reason.
    Refused(&'static str),
}

/// Records one change, in the transaction of its history event. `started` is the sign-in time when
/// it is known.
pub(super) async fn observe(
    db: &mut DbHandle<'_>,
    target: Target,
    change: Change,
    started: Option<DateTime<Utc>>,
    at: DateTime<Utc>,
    today: NaiveDate,
) -> sqlx::Result<()> {
    if matches!(change, Change::SignedIn) {
        db::query(
            "UPDATE sync_connection SET ended_at = $4, ended_by = 'signIn' \
             WHERE member_id = $1 AND source = $2 AND slot = $3 AND ended_at IS NULL",
        )
        .bind(target.member)
        .bind(target.source)
        .bind(target.slot)
        .bind(at)
        .execute(&mut *db)
        .await?;
    }
    let open: Option<i64> = db::query_scalar(
        "SELECT id FROM sync_connection \
         WHERE member_id = $1 AND source = $2 AND slot = $3 AND ended_at IS NULL",
    )
    .bind(target.member)
    .bind(target.source)
    .bind(target.slot)
    .fetch_optional(&mut *db)
    .await?;
    let id = match (open, change) {
        (Some(id), _) => id,
        // A login that never worked is not a connection that broke. One stored before Picsou kept
        // these observations is.
        (None, Change::Failed | Change::Refused(_))
            if !stored_connections(&mut *db, target.member)
                .await?
                .contains(&(target.source.to_owned(), target.slot)) =>
        {
            return Ok(());
        }
        (None, _) => db::query_scalar(
            "INSERT INTO sync_connection (member_id, source, slot, first_seen_at, signed_in_at) \
                 VALUES ($1, $2, $3, $4, $5) RETURNING id",
        )
        .bind(target.member)
        .bind(target.source)
        .bind(target.slot)
        .bind(at)
        .bind(started)
        .fetch_one(&mut *db)
        .await?,
    };
    let (column, set) = match change {
        Change::SignedIn => return Ok(()),
        // The bank took the session again, so the member had nothing to do after all. The day keeps
        // its refusal.
        Change::Renewed => (
            "renewed",
            "renewed_at = $2, interrupted_at = NULL, interruption = NULL",
        ),
        Change::Synced => (
            "synced",
            "synced_at = $2, interrupted_at = NULL, interruption = NULL",
        ),
        Change::Failed => ("failed", ""),
        // The first request counts: each later sync meets the same refusal.
        Change::Refused(_) => (
            "refused",
            "interruption = CASE WHEN interrupted_at IS NULL THEN $3 ELSE interruption END, \
             interrupted_at = COALESCE(interrupted_at, $2)",
        ),
    };
    if !set.is_empty() {
        let update = format!("UPDATE sync_connection SET {set} WHERE id = $1");
        let mut update = db::query(&update).bind(id).bind(at);
        if let Change::Refused(code) = change {
            update = update.bind(code);
        }
        update.execute(&mut *db).await?;
    }
    db::query(&format!(
        "INSERT INTO sync_connection_day (connection_id, day, {column}) VALUES ($1, $2, 1) \
         ON CONFLICT (connection_id, day) DO UPDATE SET {column} = sync_connection_day.{column} + 1"
    ))
    .bind(id)
    .bind(today)
    .execute(&mut *db)
    .await?;
    Ok(())
}

/// A sign-in the history leaves out, because it cannot say which of the provider's banks it is.
pub(crate) async fn signed_in(state: &AppState, member: i64, source: Source, slot: i64) {
    state.sync.flights.release(source.id(), member, slot);
    let at = state.clock.now();
    let target = Target {
        member,
        source: source.id(),
        slot,
    };
    let stored = async {
        let mut tx = state.db.begin().await?;
        let today = state.clock.today();
        observe(
            &mut tx.as_handle(),
            target,
            Change::SignedIn,
            Some(at),
            at,
            today,
        )
        .await?;
        tx.commit().await
    };
    if stored.await.is_err() {
        tracing::warn!("Could not store a sign-in observation for {}", source.id());
    }
}

/// Extends the current run, or starts one after a stop or a sleep.
pub async fn heartbeat(state: &AppState) -> sqlx::Result<()> {
    let now = state.clock.now();
    let extended = db::query(
        "UPDATE app_run SET seen_at = $1 WHERE id = (SELECT MAX(id) FROM app_run) \
         AND seen_at >= $2 AND seen_at <= $1",
    )
    .bind(now)
    .bind(now - MISSED)
    .execute(&state.db)
    .await?
    .rows_affected();
    if extended == 0 {
        db::query("INSERT INTO app_run (started_at, seen_at) VALUES ($1, $1)")
            .bind(now)
            .execute(&state.db)
            .await?;
    }
    Ok(())
}

/// Drops what is past the retention.
pub async fn forget_old(state: &AppState) -> sqlx::Result<()> {
    let days = chrono::Days::new(RETENTION_DAYS);
    let cutoff = state.clock.now() - days;
    db::query("DELETE FROM sync_connection WHERE ended_at < $1")
        .bind(cutoff)
        .execute(&state.db)
        .await?;
    db::query("DELETE FROM sync_connection_day WHERE day < $1")
        .bind(state.clock.today() - days)
        .execute(&state.db)
        .await?;
    db::query("DELETE FROM app_run WHERE seen_at < $1")
        .bind(cutoff)
        .execute(&state.db)
        .await?;
    Ok(())
}

/// Erases the member's observations. The runs of the instance go with the last of them.
pub(super) async fn erase(state: &AppState, member: i64) -> sqlx::Result<()> {
    db::query("DELETE FROM sync_connection WHERE member_id = $1")
        .bind(member)
        .execute(&state.db)
        .await?;
    db::query("DELETE FROM app_run WHERE NOT EXISTS (SELECT 1 FROM sync_connection)")
        .execute(&state.db)
        .await?;
    Ok(())
}

/// The connections Picsou holds for the member, by source and slot.
async fn stored_connections(
    db: &mut DbHandle<'_>,
    member: i64,
) -> sqlx::Result<HashSet<(String, i64)>> {
    let rows: Vec<(String, i64)> = db::query_as(
        "SELECT 'enable-banking' AS source, id AS slot FROM requisition WHERE member_id = $1 \
         UNION ALL SELECT bank, 0 FROM sidecar_session WHERE member_id = $1 \
         UNION ALL SELECT 'lbp', 0 FROM lbp_session WHERE member_id = $1 \
         UNION ALL SELECT 'revolut', 0 FROM revolut_session WHERE member_id = $1 \
         UNION ALL SELECT 'degiro', 0 FROM degiro_session WHERE member_id = $1 \
         UNION ALL SELECT 'ibkr', 0 FROM ibkr_connection WHERE member_id = $1 \
         UNION ALL SELECT 'simplefin', 0 FROM simplefin_connection WHERE member_id = $1 \
         UNION ALL SELECT 'wise', 0 FROM wise_connection WHERE member_id = $1 \
         UNION ALL SELECT 'yomoni', 0 FROM yomoni_connection WHERE member_id = $1 \
         UNION ALL SELECT 'louve', 0 FROM louve_connection WHERE member_id = $1",
    )
    .bind(member)
    .fetch_all(db)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(source, slot)| {
            let bank = SidecarBank::ALL.iter().find(|bank| bank.as_str() == source);
            (bank.map_or(source, |bank| bank.source().to_owned()), slot)
        })
        .collect())
}

/// Ends the connections the member removed. Read from what is stored rather than reported by each
/// connector: a disconnection, the deletion of the last account and any later way out all delete
/// the stored connection. The end is when Picsou noticed it.
pub async fn close_removed(state: &AppState, member: i64) -> sqlx::Result<()> {
    let now = state.clock.now();
    let open: Vec<(i64, String, i64)> = db::query_as(
        "SELECT id, source, slot FROM sync_connection WHERE member_id = $1 AND ended_at IS NULL \
         AND (synced_at IS NOT NULL OR first_seen_at < $2)",
    )
    .bind(member)
    .bind(now - SIGN_IN_GRACE)
    .fetch_all(&state.db)
    .await?;
    if open.is_empty() {
        return Ok(());
    }
    let stored = stored_connections(&mut state.db.pool_handle(), member).await?;
    for (id, source, slot) in open {
        if !stored.contains(&(source, slot)) {
            db::query(
                "UPDATE sync_connection SET ended_at = $2, ended_by = 'removed' \
                 WHERE id = $1 AND ended_at IS NULL",
            )
            .bind(id)
            .bind(now)
            .execute(&state.db)
            .await?;
        }
    }
    Ok(())
}

#[derive(db::DbFromRow)]
struct Connection {
    id: i64,
    source: String,
    slot: i64,
    first_seen_at: DateTime<Utc>,
    signed_in_at: Option<DateTime<Utc>>,
    renewed_at: Option<DateTime<Utc>>,
    synced_at: Option<DateTime<Utc>>,
    interrupted_at: Option<DateTime<Utc>>,
    interruption: Option<String>,
    ended_at: Option<DateTime<Utc>>,
    ended_by: Option<String>,
}

#[derive(Clone, Copy, db::DbFromRow)]
struct Counters {
    connection_id: i64,
    day: NaiveDate,
    synced: i64,
    failed: i64,
    refused: i64,
}

#[derive(db::DbFromRow)]
struct Run {
    started_at: DateTime<Utc>,
    seen_at: DateTime<Utc>,
}

/// The days of a connection, each counted once under the best thing that happened.
#[derive(Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
struct Days {
    synced: i64,
    refused: i64,
    failed: i64,
    /// Picsou ran without reading this bank.
    idle: i64,
    /// Picsou did not run at all.
    stopped: i64,
}

#[serde_with::skip_serializing_none]
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct Life {
    id: i64,
    first_seen_at: DateTime<Utc>,
    signed_in_at: Option<DateTime<Utc>>,
    renewed_at: Option<DateTime<Utc>>,
    synced_at: Option<DateTime<Utc>>,
    interrupted_at: Option<DateTime<Utc>>,
    code: Option<String>,
    cause: Option<&'static str>,
    /// How long Picsou was off or asleep between the last good read and the interruption.
    stopped_minutes: Option<i64>,
    ended_at: Option<DateTime<Utc>>,
    ended_by: Option<String>,
    longest_streak: i64,
    days: Days,
}

/// One bank, with its connections from the newest to the oldest.
#[serde_with::skip_serializing_none]
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Observed {
    source: String,
    #[serde(skip)]
    slot: i64,
    /// The bank behind a provider that serves several.
    name: Option<String>,
    /// The end the provider announced for its consent.
    valid_until: Option<DateTime<Utc>>,
    observed_days: usize,
    interruptions: usize,
    connections: Vec<Life>,
}

/// What an interruption says about its origin. The code alone cannot tell more: a session the bank
/// ended early and one that reached its term answer alike.
fn cause(code: &str) -> &'static str {
    match code {
        "LOCAL_SESSION_MISSING" | "INVALID_SESSION_STATE" => "localSession",
        "SESSION_EXPIRED" | "REAUTH_REQUIRED" | "ENABLE_BANKING_SESSION_EXPIRED" => "bankRefused",
        "INVALID_CREDENTIALS" | "ACTION_REQUIRED" | "ENABLE_BANKING_NO_ACCOUNTS" => {
            "actionRequired"
        }
        _ => "unknown",
    }
}

/// The instance as it ran: on which days, and the gaps in between.
struct Uptime {
    days: HashSet<NaiveDate>,
    gaps: Vec<(DateTime<Utc>, DateTime<Utc>)>,
}

impl Uptime {
    fn new(runs: &[Run], zone: Tz) -> Self {
        let local = |at: DateTime<Utc>| at.with_timezone(&zone).date_naive();
        Self {
            days: runs
                .iter()
                .flat_map(|run| {
                    let last = local(run.seen_at);
                    local(run.started_at)
                        .iter_days()
                        .take_while(move |day| *day <= last)
                })
                .collect(),
            gaps: runs
                .windows(2)
                .map(|pair| (pair[0].seen_at, pair[1].started_at))
                .collect(),
        }
    }

    fn stopped(&self, from: DateTime<Utc>, to: DateTime<Utc>) -> TimeDelta {
        self.gaps
            .iter()
            .map(|&(start, end)| (end.min(to) - start.max(from)).max(TimeDelta::zero()))
            .sum()
    }
}

/// Sums a connection up, with the days it was observed on.
fn sum_up(
    connection: &Connection,
    counters: &BTreeMap<NaiveDate, Counters>,
    uptime: &Uptime,
    today: NaiveDate,
    zone: Tz,
) -> (Life, Vec<NaiveDate>) {
    let local = |at: DateTime<Utc>| at.with_timezone(&zone).date_naive();
    let first = local(connection.first_seen_at).max(today - chrono::Days::new(RETENTION_DAYS));
    let last = match (connection.interrupted_at, connection.ended_at) {
        // Past that day Picsou waits for the member: the bank is not observed any more.
        (Some(at), _) => local(at),
        // Its removal was noticed later than it happened.
        (None, Some(_)) => counters.keys().next_back().copied().unwrap_or(first),
        (None, None) => today,
    };
    let mut days = Days::default();
    let mut observed = Vec::new();
    let (mut streak, mut longest_streak) = (0, 0);
    for day in first.iter_days().take_while(|day| *day <= last) {
        let seen = counters.get(&day);
        let (count, ran) = match seen {
            Some(seen) if seen.synced > 0 => (&mut days.synced, true),
            Some(seen) if seen.refused > 0 => (&mut days.refused, true),
            Some(seen) if seen.failed > 0 => (&mut days.failed, true),
            // Today is not over: its sync may still come.
            _ if day == today => continue,
            _ if uptime.days.contains(&day) => (&mut days.idle, true),
            _ => (&mut days.stopped, false),
        };
        *count += 1;
        if ran {
            observed.push(day);
        }
        streak = if seen.is_some_and(|seen| seen.synced > 0) {
            streak + 1
        } else {
            0
        };
        longest_streak = longest_streak.max(streak);
    }
    let life = Life {
        id: connection.id,
        first_seen_at: connection.first_seen_at,
        signed_in_at: connection.signed_in_at,
        renewed_at: connection.renewed_at,
        synced_at: connection.synced_at,
        interrupted_at: connection.interrupted_at,
        code: connection.interruption.clone(),
        cause: connection
            .interrupted_at
            .map(|_| cause(connection.interruption.as_deref().unwrap_or_default())),
        stopped_minutes: connection.interrupted_at.map(|at| {
            let from = connection.synced_at.unwrap_or(connection.first_seen_at);
            uptime.stopped(from, at).num_minutes()
        }),
        ended_at: connection.ended_at,
        ended_by: connection.ended_by.clone(),
        longest_streak,
        days,
    };
    (life, observed)
}

pub(crate) async fn report(
    State(state): State<AppState>,
    auth: Auth,
) -> AppResult<Json<Vec<Observed>>> {
    let member = auth.member_id;
    close_removed(&state, member).await?;
    let connections: Vec<Connection> = db::query_as(
        "SELECT id, source, slot, first_seen_at, signed_in_at, renewed_at, synced_at, \
         interrupted_at, interruption, ended_at, ended_by \
         FROM sync_connection WHERE member_id = $1 ORDER BY id DESC",
    )
    .bind(member)
    .fetch_all(&state.db)
    .await?;
    let mut counters: BTreeMap<i64, BTreeMap<NaiveDate, Counters>> = BTreeMap::new();
    let rows: Vec<Counters> = db::query_as(
        "SELECT d.connection_id, d.day, d.synced, d.failed, d.refused FROM sync_connection_day d \
         JOIN sync_connection c ON c.id = d.connection_id WHERE c.member_id = $1",
    )
    .bind(member)
    .fetch_all(&state.db)
    .await?;
    for row in rows {
        counters
            .entry(row.connection_id)
            .or_default()
            .insert(row.day, row);
    }
    let runs: Vec<Run> = db::query_as("SELECT started_at, seen_at FROM app_run ORDER BY id")
        .fetch_all(&state.db)
        .await?;
    let consents: Vec<(i64, Option<String>, Option<DateTime<Utc>>)> = db::query_as(
        "SELECT id, institution_name, consent_valid_until FROM requisition WHERE member_id = $1",
    )
    .bind(member)
    .fetch_all(&state.db)
    .await?;

    let zone = state.clock.zone();
    let uptime = Uptime::new(&runs, zone);
    let none = BTreeMap::new();
    let mut banks: Vec<(Observed, HashSet<NaiveDate>)> = Vec::new();
    for connection in &connections {
        let days = counters.get(&connection.id).unwrap_or(&none);
        let (life, observed) = sum_up(connection, days, &uptime, state.clock.today(), zone);
        let known = banks
            .iter()
            .position(|(bank, _)| bank.source == connection.source && bank.slot == connection.slot);
        let index = known.unwrap_or_else(|| {
            let consent = consents
                .iter()
                .find(|(id, _, _)| *id == connection.slot)
                .filter(|_| connection.source == Source::EnableBanking.id());
            banks.push((
                Observed {
                    source: connection.source.clone(),
                    slot: connection.slot,
                    name: consent.and_then(|(_, name, _)| name.clone()),
                    valid_until: consent.and_then(|(_, _, until)| *until),
                    observed_days: 0,
                    interruptions: 0,
                    connections: Vec::new(),
                },
                HashSet::new(),
            ));
            banks.len() - 1
        });
        let (bank, seen) = &mut banks[index];
        seen.extend(observed);
        bank.observed_days = seen.len();
        bank.interruptions += usize::from(life.interrupted_at.is_some());
        bank.connections.push(life);
    }
    Ok(Json(banks.into_iter().map(|(bank, _)| bank).collect()))
}
