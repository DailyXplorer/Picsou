# ADR: Keep sync history per member

> Date: 2026-12-22
> Status: Proposed

## Context

A bank can renew a session and then fail to return a portfolio. A single
status cannot explain both outcomes after the next job overwrites it.

## Decision

Keep 30 observations per member and connector in the instance database.
Use the same source identifiers and sign-in policy for the scheduled plan,
the manual plan and history. Group retries under their original source.
The Rust backend records each event after the relevant change commits.
Only fixed connector names, event kinds, steps, recognised codes and times
belong in the history. The member can clear all their observations.

## Alternatives considered

A browser list misses background imports and disappears on a different device.
Reading process logs would require access to other members' diagnostics
and could expose bank responses.

## Reasoning

The importer knows which changes reached storage. The UI can display the
same evidence on both database engines without reading session material.

## Trade-offs accepted

A crash between commits can leave a gap. A diagnostic write failure must
never invalidate a bank import. The history cannot prove an exact expiry time.

## Consequences

The database cascades deletion of a member to that member's events.
The history has no role in scheduling, retries, or authentication.
