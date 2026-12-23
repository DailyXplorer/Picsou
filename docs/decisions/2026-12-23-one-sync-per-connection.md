# ADR: Join the sync already running for a connection

> Date: 2026-12-23
> Status: Proposed

## Context

A click, the daily job, the catch-up after a start and an MCP call can ask for the same connection
at the same moment. The sidecar banks already covered this: their session row says QUEUED or
RUNNING, and a second request does nothing. The connections read directly had no such rule. Two
syncs could then present one refresh token twice, and the provider refuses the second. Enable
Banking could count two reads against its daily quota.

## Decision

Keep one running sync per connection in memory (`backend-rs/src/sync/flight.rs`). A request that
finds one waits for it and gets its answer, without a request of its own. A new sign-in lets go of
the running sync, so a later request never waits for the previous access. Revolut's daily read steps
aside while a member is choosing accounts, since both use one browser profile.

## Alternatives considered

- **Refuse the second request.** The member who clicked would see an error for a sync that works.
- **Run the second after the first.** It would ask the bank again for what was just read.
- **Store a lease in the database.** It would also cover several instances on one database, which
  Picsou does not support, and a crash would leave a lease to expire.

## Trade-offs accepted

- The rule holds within one process. A restart ends every running sync, so nothing is left behind.
- The sync belongs to those waiting for it. When all of them leave, it stops, as before.
- A request that arrives just after the end starts a new sync: rate limits still apply.
