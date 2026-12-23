# ADR: Join the sync already running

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

Do the same one level up. The daily job, the catch-up, an MCP full sync and "Sync all" start or join
one round per member on the server (`backend-rs/src/sync/round.rs`). The dialog used to call one
route per bank and held its own list of who could take part; it now asks for a round and shows it.

## Alternatives considered

- **Refuse the second request.** The member who clicked would see an error for a sync that works.
- **Run the second after the first.** It would ask the bank again for what was just read.
- **Keep the loop in the dialog.** Each new connector would need its rules in two places, and
  the two had already drifted: the dialog sent a remembered Revolut login, the daily job did not.
- **Store a lease in the database.** It would also cover several instances on one database, which
  Picsou does not support, and a crash would leave a lease to expire.

## Trade-offs accepted

- The rule holds within one process. A restart ends every running sync, so nothing is left behind.
- The sync belongs to those waiting for it. When all of them leave, it stops, as before.
- "Sync all" no longer starts a Revolut login. The row says the session expired, and its own
  button signs in.
- A request that arrives just after the end starts a new sync: rate limits still apply.
