//! SyncStatusService: read-only status summary of all connections `MemberSyncService` would touch.
//! A failed reader must not hide other connections or expose database errors.

use chrono::{DateTime, SecondsFormat, Utc};

use crate::AppState;
use crate::ledger::sidecar::SidecarBank;
use crate::ledger::sidecar::session::{self, SessionSummary, SidecarSyncStatus};
use crate::sync::member_sync::{Connector, PLAN, Source};

pub async fn describe(state: &AppState, member_id: i64) -> String {
    let mut lines = Vec::new();
    // Batch the common table. If a single row fails to decode, fall back
    // to independent readers so only that bank reports an unreadable status.
    let mut shared = session::shared(&state.db, member_id).await;
    for &(source, _) in PLAN {
        let status = match source {
            Source::Direct(Connector::Revolut) => revolut(state, member_id).await,
            Source::Direct(Connector::Degiro) => degiro(state, member_id).await,
            Source::Direct(Connector::Bank(bank)) => {
                let row = match &mut shared {
                    Ok(rows) if bank.stored_in_sidecar_session() => Ok(rows.remove(&bank)),
                    _ => session::find(&state.db, member_id, bank).await,
                };
                row.map(|row| {
                    row.map(|session| broker(bank, session))
                        .into_iter()
                        .collect()
                })
            }
            Source::EnableBanking => banking(state, member_id).await,
            // A retry uses the very same requisitions, not a second connection.
            Source::EnableBankingRetry => continue,
            Source::Ibkr => ibkr(state, member_id).await,
            Source::SimpleFin => simplefin(state, member_id).await,
            Source::Wise => wise(state, member_id).await,
            Source::Yomoni => yomoni(state, member_id).await,
            Source::Exchanges => exchanges(state, member_id).await,
            Source::Wallets => wallets(state, member_id).await,
            Source::Finary => finary(state, member_id).await,
            Source::Louve => louve(state, member_id).await,
        };
        push_reader(&mut lines, source.id(), status);
    }
    lines.join("\n")
}

fn push_reader(lines: &mut Vec<String>, source: &str, result: Result<Vec<String>, sqlx::Error>) {
    match result {
        Ok(produced) if produced.is_empty() => {
            lines.push(line(source, "NOT_CONNECTED", None, false, None));
        }
        Ok(produced) => lines.extend(produced),
        Err(e) => {
            tracing::warn!("SyncStatusService failed reading {source}: {e}");
            lines.push(line(
                source,
                "FAILED",
                None,
                false,
                Some("status unreadable"),
            ));
        }
    }
}

async fn revolut(state: &AppState, member_id: i64) -> Result<Vec<String>, sqlx::Error> {
    // A WebView creates a marker before its first confirmed import.
    let row: Option<(bool, Option<DateTime<Utc>>)> = crate::db::query_as(
        "SELECT expires_at IS NOT NULL, last_synced_at FROM revolut_session \
         WHERE member_id = $1 AND last_synced_at IS NOT NULL ORDER BY id LIMIT 1",
    )
    .bind(member_id)
    .fetch_optional(&state.db)
    .await?;
    let Some((expired, last_synced_at)) = row else {
        return Ok(vec![line("revolut", "NOT_CONNECTED", None, false, None)]);
    };
    let detail = crate::connectors::revolut::remote_login(state)
        .then_some("sign in from the Sync page to refresh");
    Ok(vec![line(
        "revolut",
        "CONNECTED",
        last_synced_at,
        expired,
        detail,
    )])
}

type RequisitionRow = (
    Option<String>,
    Option<String>,
    String,
    Option<String>,
    Option<DateTime<Utc>>,
    Option<DateTime<Utc>>,
);

async fn banking(state: &AppState, member_id: i64) -> Result<Vec<String>, sqlx::Error> {
    let rows: Vec<RequisitionRow> = crate::db::query_as(
        "SELECT institution_name, institution_id, status::text, error_code, last_synced_at, consent_valid_until \
             FROM requisition WHERE member_id = $1 ORDER BY id",
    )
    .bind(member_id)
    .fetch_all(&state.db)
    .await?;
    if rows.is_empty() {
        return Ok(Vec::new());
    }
    let now = state.clock.now();
    Ok(rows
        .into_iter()
        .map(
            |(inst_name, inst_id, status_raw, error_code, last_synced_at, deadline)| {
                let lbl = format!(
                    "enable-banking/{}",
                    label(inst_name.as_deref(), inst_id.as_deref())
                );
                let no_accounts =
                    error_code.as_deref() == Some(crate::sync::enable_banking::error::NO_ACCOUNTS);
                // The next scheduled check may still be hours away.
                let reauth = status_raw == "EXPIRED"
                    || no_accounts
                    || deadline.is_some_and(|end| end <= now);
                let status = if reauth {
                    "NEEDS_REAUTH"
                } else {
                    match status_raw.as_str() {
                        "FAILED" => "FAILED",
                        "LINKED" => "CONNECTED",
                        _ => "NOT_CONNECTED",
                    }
                };
                line(&lbl, status, last_synced_at, reauth, error_code.as_deref())
            },
        )
        .collect())
}

async fn ibkr(state: &AppState, member_id: i64) -> Result<Vec<String>, sqlx::Error> {
    let row: Option<(String, Option<DateTime<Utc>>)> = crate::db::query_as(
        "SELECT status, last_synced_at FROM ibkr_connection WHERE member_id = $1",
    )
    .bind(member_id)
    .fetch_optional(&state.db)
    .await?;
    Ok(row
        .into_iter()
        .map(|(status_raw, last_synced_at)| {
            let reauth = reauth_text(Some(&status_raw));
            let status = if reauth {
                "NEEDS_REAUTH"
            } else if status_raw == "ERROR" {
                "FAILED"
            } else {
                "CONNECTED"
            };
            line("ibkr", status, last_synced_at, reauth, None)
        })
        .collect())
}

async fn simplefin(state: &AppState, member_id: i64) -> Result<Vec<String>, sqlx::Error> {
    let row: Option<(String, Option<DateTime<Utc>>)> = crate::db::query_as(
        "SELECT status, last_synced_at FROM simplefin_connection WHERE member_id = $1",
    )
    .bind(member_id)
    .fetch_optional(&state.db)
    .await?;
    Ok(row
        .into_iter()
        .map(|(status_raw, last_synced_at)| {
            let status = if status_raw == "ERROR" {
                "FAILED"
            } else {
                "CONNECTED"
            };
            line("simplefin", status, last_synced_at, false, None)
        })
        .collect())
}

async fn wise(state: &AppState, member_id: i64) -> Result<Vec<String>, sqlx::Error> {
    let row: Option<(String, Option<DateTime<Utc>>)> = crate::db::query_as(
        "SELECT status, last_synced_at FROM wise_connection WHERE member_id = $1",
    )
    .bind(member_id)
    .fetch_optional(&state.db)
    .await?;
    Ok(connection_status(Source::Wise, row))
}

async fn yomoni(state: &AppState, member_id: i64) -> Result<Vec<String>, sqlx::Error> {
    let row: Option<(String, Option<DateTime<Utc>>)> = crate::db::query_as(
        "SELECT status, last_synced_at FROM yomoni_connection WHERE member_id = $1",
    )
    .bind(member_id)
    .fetch_optional(&state.db)
    .await?;
    Ok(connection_status(Source::Yomoni, row))
}

async fn louve(state: &AppState, member_id: i64) -> Result<Vec<String>, sqlx::Error> {
    // A first consent in progress has a row but no grant. A second attempt
    // leaves the previous grant usable until the member finishes consenting.
    let row = crate::db::query_as(
        "SELECT status, last_synced_at FROM louve_connection \
         WHERE member_id = $1 AND token_state IS NOT NULL",
    )
    .bind(member_id)
    .fetch_optional(&state.db)
    .await?;
    Ok(connection_status(Source::Louve, row))
}

fn connection_status(source: Source, row: Option<(String, Option<DateTime<Utc>>)>) -> Vec<String> {
    let Some((stored, last_sync)) = row else {
        return Vec::new();
    };
    let (status, reauth) = match stored.as_str() {
        "REAUTH_REQUIRED" => ("NEEDS_REAUTH", true),
        "ERROR" => ("FAILED", false),
        _ => ("CONNECTED", false),
    };
    vec![line(source.id(), status, last_sync, reauth, None)]
}

async fn exchanges(state: &AppState, member_id: i64) -> Result<Vec<String>, sqlx::Error> {
    let rows: Vec<(String, String, Option<DateTime<Utc>>)> = crate::db::query_as(
        "SELECT exchange_type::text, status, last_synced_at FROM crypto_exchange_session \
         WHERE member_id = $1 ORDER BY id",
    )
    .bind(member_id)
    .fetch_all(&state.db)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(exchange_type, status_raw, last_synced_at)| {
            let reauth = reauth_text(Some(&status_raw));
            let status = if reauth {
                "NEEDS_REAUTH"
            } else if status_raw == "CONNECTED" {
                "CONNECTED"
            } else {
                status_raw.as_str()
            };
            line(
                &format!("crypto-exchanges/{exchange_type}"),
                status,
                last_synced_at,
                reauth,
                None,
            )
        })
        .collect())
}

async fn wallets(state: &AppState, member_id: i64) -> Result<Vec<String>, sqlx::Error> {
    let rows: Vec<(String, Option<DateTime<Utc>>)> = crate::db::query_as(
        "SELECT chain::text, last_synced_at FROM wallet_address WHERE member_id = $1 ORDER BY id",
    )
    .bind(member_id)
    .fetch_all(&state.db)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(chain, last_synced_at)| {
            line(
                &format!("wallets/{chain}"),
                "CONNECTED",
                last_synced_at,
                false,
                None,
            )
        })
        .collect())
}

async fn finary(state: &AppState, member_id: i64) -> Result<Vec<String>, sqlx::Error> {
    let row: Option<(String, Option<DateTime<Utc>>)> = crate::db::query_as(
        "SELECT status, last_synced_at FROM finary_session WHERE member_id = $1 ORDER BY id LIMIT 1",
    )
    .bind(member_id)
    .fetch_optional(&state.db)
    .await?;
    Ok(row
        .into_iter()
        .map(|(status_raw, last_synced_at)| {
            let reauth = reauth_text(Some(&status_raw));
            let status = if reauth {
                "NEEDS_REAUTH"
            } else if status_raw == "CONNECTED" {
                "CONNECTED"
            } else {
                status_raw.as_str()
            };
            line("finary", status, last_synced_at, reauth, None)
        })
        .collect())
}

async fn degiro(state: &AppState, member_id: i64) -> Result<Vec<String>, sqlx::Error> {
    let row: Option<(String, Option<DateTime<Utc>>, Option<String>)> = crate::db::query_as(
        "SELECT status, last_synced_at, last_error FROM degiro_session WHERE member_id = $1",
    )
    .bind(member_id)
    .fetch_optional(&state.db)
    .await?;
    Ok(row
        .into_iter()
        .map(|(status_raw, last_synced_at, last_error)| {
            let reauth = status_raw == "REAUTH_REQUIRED" || reauth_text(last_error.as_deref());
            let status = match status_raw.as_str() {
                "REAUTH_REQUIRED" => "NEEDS_REAUTH",
                "FAILED" => {
                    if reauth {
                        "NEEDS_REAUTH"
                    } else {
                        "FAILED"
                    }
                }
                _ => "CONNECTED",
            };
            let detail = last_error.as_deref().map(|_| {
                if reauth {
                    "Reauthentication required"
                } else {
                    "Sync failed"
                }
            });
            line("degiro", status, last_synced_at, reauth, detail)
        })
        .collect())
}

fn broker(bank: SidecarBank, session: SessionSummary) -> String {
    let reauth = session.error.is_some_and(|code| bank.needs_reauth(code));
    let status = if reauth {
        "NEEDS_REAUTH"
    } else if !session.active && session.error.is_none() {
        "NOT_CONNECTED"
    } else if session.status == SidecarSyncStatus::Failed || session.status.in_flight() {
        session.status.as_str()
    } else if !session.active {
        "NOT_CONNECTED"
    } else {
        "CONNECTED"
    };
    line(
        bank.source(),
        status,
        session.succeeded,
        reauth,
        session.error.map(|code| code.as_str()),
    )
}

fn reauth_text(value: Option<&str>) -> bool {
    let Some(value) = value.filter(|v| !v.trim().is_empty()) else {
        return false;
    };
    let upper = value.to_ascii_uppercase();
    [
        "AUTH",
        "SESSION",
        "CREDENTIAL",
        "MFA",
        "FRAUD",
        "REAUTH",
        "TOTP",
        "VALIDATION",
    ]
    .iter()
    .any(|needle| upper.contains(needle))
}

fn line(
    source: &str,
    status: &str,
    last_sync: Option<DateTime<Utc>>,
    reauth: bool,
    detail: Option<&str>,
) -> String {
    let last_sync_str = last_sync.map_or_else(
        || "none".to_owned(),
        |ts| ts.to_rfc3339_opts(SecondsFormat::AutoSi, true),
    );
    let mut text = format!("{source}: {status} lastSync={last_sync_str} reauth={reauth}");
    let cleaned = one_line(detail);
    if !cleaned.is_empty() {
        text.push_str(" — ");
        text.push_str(&cleaned);
    }
    text
}

fn label(preferred: Option<&str>, fallback: Option<&str>) -> String {
    let cleaned = one_line(preferred);
    if !cleaned.is_empty() {
        return cleaned;
    }
    let cleaned = one_line(fallback);
    if cleaned.is_empty() {
        "unknown".to_owned()
    } else {
        cleaned
    }
}

fn one_line(value: Option<&str>) -> String {
    let Some(value) = value else {
        return String::new();
    };
    let cleaned = value.replace(['\n', '\r'], " ");
    let trimmed = cleaned.trim();
    if trimmed.chars().count() > 80 {
        trimmed.chars().take(80).collect()
    } else {
        trimmed.to_owned()
    }
}
