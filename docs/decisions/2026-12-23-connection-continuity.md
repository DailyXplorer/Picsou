# ADR: Sum up each connection for 200 days

> Date: 2026-12-23
> Status: Proposed

## Context

The [sync history](./2026-12-22-sync-history.md) keeps 30 events per connector. With a daily sync
that renews its session, this covers about two weeks, and the sign-in that started the period is
gone. Nobody could tell whether a bank asks to sign in again every 30, 90 or 180 days, nor
whether a gap came from the bank or from a Picsou that was not running.

## Decision

Keep one row per connection, from a sign-in to the next, with counters per day. Update it in the
transaction that records the event, so both always agree. Record when the instance runs, one beat
every five minutes, to tell a stopped Picsou from a silent bank. Drop what is older than 200 days.
Store connector names, times, counters and recognised error codes, nothing a bank returned.

## Alternatives considered

- **Keep every event for 200 days.** The same facts for many more rows, and each screen would
  have to rebuild the connections from them.
- **Compute the duration from the refusal.** The refusal is only noticed at the next sync, so the
  figure would count days during which the session may have been dead.
- **Ask the bank now and then whether the session is alive.** These requests could lengthen the
  session they measure, and some banks count them.

## Reasoning

The question is how long a connection lasts, so the connection is the thing to store. Day counters
answer "how many days did it work" at a fixed cost, whatever the number of syncs.

## Trade-offs accepted

- A connection older than this feature has no known sign-in; its duration starts at the first
  observation and is a minimum.
- A removal is noticed at the next daily job or when the summary is read, not at the instant.
- An early revocation and an expiry look the same when the bank answers with one code.

## Consequences

Clearing the history clears the summary too. The summary has no role in scheduling, retries or
authentication.
