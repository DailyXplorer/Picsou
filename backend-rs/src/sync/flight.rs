//! One sync at a time per connection.
//!
//! A click that meets the scheduler, two windows, or an MCP call during the daily job each used to
//! ask the bank on their own: two renewals of one session, where the second can be refused for
//! presenting what the first just replaced. Whoever comes second now waits for the sync already
//! running and gets its answer. The sidecar banks have the same rule in their session row, which
//! also holds across a restart; this one covers the connections read directly.

use std::any::Any;
use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard, PoisonError};

use futures::FutureExt;
use futures::future::{BoxFuture, WeakShared};

use crate::sync::member_sync::Source;

/// Source, member, and the bank behind a provider that serves several (0 otherwise).
type Key = (&'static str, i64, i64);

#[derive(Default)]
pub struct Flights(Mutex<HashMap<Key, Box<dyn Any + Send>>>);

impl Flights {
    /// Runs `sync`, or waits for the one already running for this connection and answers with its
    /// outcome; `sync` is then dropped without a single request. Each source always uses one `T`.
    ///
    /// The sync belongs to everyone waiting for it: a closed window stops it only when nobody else
    /// does.
    pub(crate) async fn join<T: Clone + Send + Sync + 'static>(
        &self,
        source: Source,
        member: i64,
        slot: i64,
        sync: impl Future<Output = T> + Send + 'static,
    ) -> T {
        let key = (source.id(), member, slot);
        let flight = {
            let mut flights = self.flights();
            let running = flights
                .get(&key)
                .and_then(|flight| flight.downcast_ref::<WeakShared<BoxFuture<'static, T>>>())
                .and_then(WeakShared::upgrade)
                // One that ended answered those who were waiting. A later request wants news.
                .filter(|flight| flight.peek().is_none());
            running.unwrap_or_else(|| {
                let flight = sync.boxed().shared();
                if let Some(weak) = flight.downgrade() {
                    flights.insert(key, Box::new(weak));
                }
                flight
            })
        };
        flight.await
    }

    /// The member signed in again: a sync still running with the previous access answers those
    /// already waiting, and the next one starts with the new access.
    pub(crate) fn release(&self, source: &'static str, member: i64, slot: i64) {
        self.flights().remove(&(source, member, slot));
    }

    fn flights(&self) -> MutexGuard<'_, HashMap<Key, Box<dyn Any + Send>>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use tokio::sync::Notify;

    use super::*;

    /// A sync that counts its start, waits for the signal and answers with its number.
    fn sync(
        started: &Arc<AtomicUsize>,
        go: &Arc<Notify>,
    ) -> impl Future<Output = usize> + Send + 'static {
        let (started, go) = (started.clone(), go.clone());
        async move {
            let number = started.fetch_add(1, Ordering::SeqCst) + 1;
            go.notified().await;
            number
        }
    }

    #[tokio::test]
    async fn a_second_request_shares_the_running_sync_and_a_later_one_starts_anew() {
        let (flights, started, go) = (Flights::default(), Arc::default(), Arc::default());
        let first = flights.join(Source::Wise, 1, 0, sync(&started, &go));
        let second = flights.join(Source::Wise, 1, 0, sync(&started, &go));
        tokio::pin!(first, second);
        assert!(futures::poll!(first.as_mut()).is_pending());
        assert!(futures::poll!(second.as_mut()).is_pending());
        go.notify_one();
        assert_eq!((first.await, second.await), (1, 1));

        go.notify_one();
        let later = flights.join(Source::Wise, 1, 0, sync(&started, &go));
        assert_eq!(later.await, 2);
    }

    #[tokio::test]
    async fn other_members_banks_and_a_new_sign_in_do_not_wait() {
        let (flights, started, go) = (Flights::default(), Arc::default(), Arc::default());
        let first = flights.join(Source::Wise, 1, 0, sync(&started, &go));
        tokio::pin!(first);
        assert!(futures::poll!(first.as_mut()).is_pending());
        for (member, slot) in [(2, 0), (1, 7)] {
            let other = flights.join(Source::Wise, member, slot, sync(&started, &go));
            tokio::pin!(other);
            assert!(futures::poll!(other.as_mut()).is_pending());
        }
        assert_eq!(started.load(Ordering::SeqCst), 3);
        flights.release(Source::Wise.id(), 1, 0);
        let renewed = flights.join(Source::Wise, 1, 0, sync(&started, &go));
        tokio::pin!(renewed);
        assert!(futures::poll!(renewed.as_mut()).is_pending());
        assert_eq!(started.load(Ordering::SeqCst), 4);
    }

    #[tokio::test]
    async fn a_closed_window_leaves_the_sync_to_those_still_waiting() {
        let (flights, started, go) = (Flights::default(), Arc::default(), Arc::default());
        let mut closed = Box::pin(flights.join(Source::Wise, 1, 0, sync(&started, &go)));
        let waiting = flights.join(Source::Wise, 1, 0, sync(&started, &go));
        tokio::pin!(waiting);
        assert!(futures::poll!(closed.as_mut()).is_pending());
        assert!(futures::poll!(waiting.as_mut()).is_pending());
        drop(closed);
        go.notify_one();
        assert_eq!(waiting.await, 1);
    }
}
