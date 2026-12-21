//! One authorised renewal after an explicit session expiry. The provider
//! decides how to renew and whether the member must be present.

use futures::future::BoxFuture;
use zeroize::Zeroizing;

use super::{SyncJob, SyncStrategy, SyncTemplate, error, session};
use crate::AppState;
use crate::connectors::sidecar::{JobError, JobResult, SidecarInitiate};
use crate::db::AsDbHandle;
use crate::ledger::sidecar::{SidecarBank, SidecarErrorCode};

pub(crate) enum Renewal {
    Granted(String),
    NeedsMember,
}

/// A provider may return a replacement session or renew its own profile.
/// Only an explicit expiry can release the saved login. The second result
/// is final, even when the provider immediately reports another expiry.
pub(crate) async fn after_expiry<T>(
    first: JobResult<T>,
    renew: impl Future<Output = JobResult<Option<T>>>,
) -> JobResult<T> {
    match first {
        Err(JobError::Sync(e)) if e.code() == Some(SidecarErrorCode::SessionExpired.as_str()) => {
            renew.await?.ok_or(JobError::Sync(e))
        }
        other => other,
    }
}

impl Renewal {
    pub(crate) fn from_login(login: SidecarInitiate) -> JobResult<Self> {
        // A challenge always wins, even if a partial session accompanies it.
        if login.mfa_required {
            return Ok(Self::NeedsMember);
        }
        Self::from_state(login.session_state)
    }

    pub(crate) fn from_state(state: Option<String>) -> JobResult<Self> {
        let session = state
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| error(SidecarErrorCode::InvalidData, "Renewal returned no session"))?;
        Ok(Self::Granted(session))
    }
}

impl<S: SyncStrategy> SyncTemplate<S> {
    /// Only the initial read gets the scheduled transport retry. Neither a
    /// failed login nor a second expiry can restart this sequence.
    pub(crate) async fn read_with_renewal<T, E: Into<JobError>>(
        &self,
        state: &AppState,
        job: &SyncJob,
        read: impl for<'a> Fn(&'a AppState, &'a SyncJob, &'a str) -> BoxFuture<'a, Result<T, E>>,
        renew: impl Future<Output = JobResult<Renewal>>,
    ) -> JobResult<T> {
        let first = job
            .read_snapshot(state, || read(state, job, &job.plain_state))
            .await;
        after_expiry(first, async {
            let Renewal::Granted(fresh) = renew.await? else {
                return Ok(None);
            };
            // The bank can retire the old state even if the new snapshot fails.
            self.save_renewal(state, job, &fresh).await?;
            read(state, job, &fresh).await.map(Some).map_err(Into::into)
        })
        .await
    }

    /// The transaction ends before any network call. AMEX also holds its
    /// profile lock while it starts the remote login.
    pub(crate) async fn running_credentials(
        &self,
        state: &AppState,
        job: &SyncJob,
    ) -> JobResult<Option<String>> {
        let mut tx = state.db.begin().await?;
        let current =
            session::find_by_id_for_update(&mut tx, job.session_id, job.member_id).await?;
        tx.commit().await?;
        Ok(current
            .filter(|s| s.bank == self.bank && s.active && s.is_running())
            .and_then(|s| s.encrypted_credentials))
    }

    pub(crate) async fn stored_login<C>(
        &self,
        state: &AppState,
        job: &SyncJob,
        parse: impl FnOnce(&str) -> Option<C>,
    ) -> JobResult<C> {
        let expired = || error(SidecarErrorCode::SessionExpired, "No usable stored login");
        let encrypted = self
            .running_credentials(state, job)
            .await?
            .ok_or_else(expired)?;
        let login = state
            .crypto
            .decrypt(&encrypted)
            .map(Zeroizing::new)
            .ok()
            .and_then(|plain| parse(&plain));
        // CORUM forgets unreadable credentials. The other providers keep
        // their existing interactive recovery policy.
        if login.is_none() && self.bank == SidecarBank::Corum {
            self.forget_attempted_login(state, job, &encrypted).await?;
        }
        Ok(login.ok_or_else(expired)?)
    }

    /// A newer opt-in on the same row must survive a late refusal.
    pub(crate) async fn forget_attempted_login(
        &self,
        state: &AppState,
        job: &SyncJob,
        attempted: &str,
    ) -> JobResult<()> {
        let mut tx = state.db.begin().await?;
        self.lock_member_if_needed(&mut tx.as_handle(), job.member_id)
            .await?;
        if let Some(mut current) =
            session::find_by_id_for_update(&mut tx, job.session_id, job.member_id).await?
            && current.bank == self.bank
            && current.active
            && current.is_running()
            && current.encrypted_credentials.as_deref() == Some(attempted)
        {
            current.encrypted_credentials = None;
            session::save(&mut tx, &current, state.clock.now()).await?;
        }
        tx.commit().await?;
        Ok(())
    }
}
