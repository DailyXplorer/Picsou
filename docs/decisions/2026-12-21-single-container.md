# ADR: Run the SQLite app with optional bank services

> Date: 2026-12-21
> Status: Active

## Context

A personal installation can already serve the UI, API and six direct connectors
in one Rust process. Adding a browser requires editing Compose profiles and
distributing a shared key. Removing the profile alone leaves its service running.
Two Compose files in the same directory can also share a project name.

## Decision

Use a small launcher around the existing SQLite Compose file. Give new installations
their own project, environment and loopback port by default. Keep the existing
Docker image, PostgreSQL, manual SQLite and Helm entry points compatible.
The host operator chooses the optional services. A member separately authorises
the bank connection in Picsou.

A direct bank can declare a search term in the connector catalog. The consent
flow uses the selected country and institution from Enable Banking. The member
initiates the search and chooses whether to authorise access. Never silently
switch a connected account to a different provider.

Separate sign-in from scheduled reads. If a connector already uses an HTTP
request for its snapshot, give it an isolated request context with the saved
session. Amundi uses this path. When the read needs a page, a connector can
reuse its browser process briefly after sign-in. Bricks closes the login
context first and creates a new guarded context for the matching session.
Both paths respect the [session rules](./2026-12-14-scheduled-sidecars.md).

## Alternatives considered

### Bundle the browsers in the main image

This would simplify the container count for browser users. Every installation
would carry several browser engines, and a browser would share a security
boundary with the database and application keys.

### Let the app start Docker services

An in-app switch would be convenient. It would also require a privileged
control path from a network-facing application to the host.

## Reasoning

Compose already describes the networks, volumes and runtime limits. The launcher
uses that inventory and leaves the Docker socket outside Picsou. The existing
[scheduled import path](./2026-12-14-scheduled-sidecars.md) can use a connector's
authorised session. A bank may require the member again at any time.

## Trade-offs accepted

Each optional browser connector adds a service. Enabling one requires shell
access on the host. A bank consent may cover fewer products than direct login.

## Consequences

The launcher starts a fresh installation. Moving an existing installation
requires an explicit data transfer. The [deployment note](../features/docker-deployment.md)
lists the commands and storage locations. New browser services need an individual
Compose profile, a working connector and synthetic tests.
