//! Read-only session metadata shared by the scheduler and MCP.

use std::collections::HashMap;
use std::fmt;
use std::str::FromStr;

use chrono::{DateTime, Utc};
use serde::Serialize;

use super::{SidecarBank, SidecarErrorCode};
use crate::db::{self, Db, DbFromRow};

/// SidecarSyncStatus: the lifecycle of one sync, stored in `sync_status`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum SidecarSyncStatus {
    Idle,
    Queued,
    Running,
    Success,
    Failed,
}

impl SidecarSyncStatus {
    pub(crate) fn in_flight(self) -> bool {
        matches!(self, Self::Queued | Self::Running)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Idle => "IDLE",
            Self::Queued => "QUEUED",
            Self::Running => "RUNNING",
            Self::Success => "SUCCESS",
            Self::Failed => "FAILED",
        }
    }
}

impl fmt::Display for SidecarSyncStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for SidecarSyncStatus {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Ok(match value {
            "IDLE" => Self::Idle,
            "QUEUED" => Self::Queued,
            "RUNNING" => Self::Running,
            "SUCCESS" => Self::Success,
            "FAILED" => Self::Failed,
            other => return Err(format!("unknown sync status {other}")),
        })
    }
}

/// Eligibility and status never need cookies, identifiers or saved credentials.
pub(crate) struct SessionSummary {
    pub active: bool,
    pub status: SidecarSyncStatus,
    pub succeeded: Option<DateTime<Utc>>,
    pub error: Option<SidecarErrorCode>,
}

#[derive(DbFromRow)]
struct Row {
    bank: String,
    is_active: bool,
    sync_status: String,
    last_successful_sync_at: Option<DateTime<Utc>>,
    last_sync_error: Option<String>,
}

impl Row {
    fn decode(self) -> sqlx::Result<(SidecarBank, SessionSummary)> {
        let invalid = || sqlx::Error::Decode("invalid bank session status".into());
        let bank: SidecarBank = self.bank.parse().map_err(|_| invalid())?;
        let error = self
            .last_sync_error
            .as_deref()
            .map(|code| bank.parse(Some(code)).ok_or_else(invalid))
            .transpose()?;
        Ok((
            bank,
            SessionSummary {
                active: self.is_active,
                status: self.sync_status.parse().map_err(|_| invalid())?,
                succeeded: self.last_successful_sync_at,
                error,
            },
        ))
    }
}

const FIELDS: &str = "is_active, sync_status, last_successful_sync_at, last_sync_error";

/// Read one bank just before queueing. The queue checks the current row again under lock.
pub(crate) async fn find(
    db: &Db,
    member_id: i64,
    bank: SidecarBank,
) -> sqlx::Result<Option<SessionSummary>> {
    let row: Option<Row> = if bank.stored_in_sidecar_session() {
        db::query_as(&format!(
            "SELECT bank, {FIELDS} FROM sidecar_session WHERE bank = $1 AND member_id = $2"
        ))
        .bind(bank.as_str())
        .bind(member_id)
        .fetch_optional(db)
        .await?
    } else {
        db::query_as(&format!(
            "SELECT 'LBP' AS bank, {FIELDS} FROM lbp_session WHERE member_id = $1"
        ))
        .bind(member_id)
        .fetch_optional(db)
        .await?
    };
    row.map(|row| row.decode().map(|(_, summary)| summary))
        .transpose()
}

/// A read-only report can take one snapshot of all the shared table's banks.
pub(crate) async fn shared(
    db: &Db,
    member_id: i64,
) -> sqlx::Result<HashMap<SidecarBank, SessionSummary>> {
    let rows: Vec<Row> = db::query_as(&format!(
        "SELECT bank, {FIELDS} FROM sidecar_session WHERE member_id = $1"
    ))
    .bind(member_id)
    .fetch_all(db)
    .await?;
    rows.into_iter().map(Row::decode).collect()
}
