//! A Desktop grant belongs to one member and one sign-in. Only the authenticated
//! loopback bridge handles its contents. The frontend receives status fields only.
use super::sync::SessionRow;
use crate::AppState;
use crate::connectors::sidecar::{JobResult, SyncError};
use crate::error::{AppError, AppResult};
use zeroize::Zeroizing;

const LIMIT: usize = 256 * 1024;
pub(super) const MISSING: &str = "LOCAL_SESSION_MISSING";

fn prefix(member_id: i64) -> String {
    format!("revolut-webview-v1:{member_id}:")
}

pub(super) fn seal(state: &AppState, member_id: i64, data: &str) -> AppResult<String> {
    if data.trim().is_empty() || data.len() > LIMIT {
        return Err(AppError::internal("Invalid Revolut session size"));
    }
    // Include the purpose and owner inside the authenticated ciphertext.
    let mut plain = Zeroizing::new(prefix(member_id));
    plain.push_str(data);
    Ok(state.crypto.encrypt(&plain)?)
}

pub(super) fn restore(state: &AppState, member_id: i64, encrypted: &str) -> JobResult<String> {
    let url = url::Url::parse(state.connectors.base_url("revolut-auth")).ok();
    if !super::sync::webview_supported(state)
        || url.as_ref().and_then(url::Url::host_str) != Some("127.0.0.1")
    {
        return Err(AppError::internal("Expected a local Revolut WebView bridge").into());
    }
    let missing = || SyncError::with_code(MISSING, MISSING);
    let plain = Zeroizing::new(state.crypto.decrypt(encrypted).map_err(|_| missing())?);
    let data = plain.strip_prefix(&prefix(member_id)).ok_or_else(missing)?;
    Ok(data.to_owned())
}

/// Save a verified rotation even if the subsequent import fails. A late read
/// cannot restore a forgotten grant or expire a more recent connection.
pub(super) async fn replace(
    state: &AppState,
    member_id: i64,
    row: &SessionRow,
    next: Option<&str>,
) -> JobResult<()> {
    let Some(previous) = &row.webview_session_enc else {
        return Ok(());
    };
    let encrypted = next.map(|s| seal(state, member_id, s)).transpose()?;
    let updated = crate::db::query(
        "UPDATE revolut_session SET webview_session_enc = $1 \
         WHERE id = $2 AND member_id = $3 AND webview_session_enc = $4",
    )
    .bind(encrypted)
    .bind(row.id)
    .bind(member_id)
    .bind(previous)
    .execute(&state.db)
    .await?;
    if updated.rows_affected() != 1 {
        return Err(SyncError::with_code("AUTH_ATTEMPT_EXPIRED", "Connection changed").into());
    }
    Ok(())
}
