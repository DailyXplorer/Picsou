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

For new personal installations, group the stateless Chromium connectors in
one optional service. Keep the [shared image](./2026-10-21-shared-sidecar-base-image.md)
and one non-root Unix identity per bank. Each worker loads its original API in
a separate interpreter. No browser process, pending challenge store or profile
is pooled across banks. The app talks to a fixed port per bank on a private
Compose network. The supervisor reserves every port before starting workers,
including inactive ports. A worker only inherits its own socket.

The supervisor runs as root with SETUID, SETGID and KILL to assign identities
and stop the workers. It has no HTTP API. The workers have no effective Linux
capabilities. The container has a read-only filesystem and a temporary directory
per worker. Keep Firefox, interactive displays and persistent profiles separate.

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

### Share a running Chromium process

This would save some startup cost. It would put multiple banks in the same
unsandboxed process under one identity. Separate workers also keep process-local
login state specific to each bank, including the two BPCE connectors.

## Reasoning

Compose already describes the networks, volumes and runtime limits. The launcher
uses that inventory and leaves the Docker socket outside Picsou. The existing
[scheduled import path](./2026-12-14-scheduled-sidecars.md) can use a connector's
authorised session. A bank may require the member again at any time.

## Trade-offs accepted

Grouped workers share the container, network namespace, memory limit and
restart cycle. A worker exit or a selection change interrupts all pending
logins in that service. Dedicated containers remain available for independent
limits and lifecycle. Enabling banks requires shell access on the host.
A bank consent may cover fewer products than direct login.

## Consequences

The launcher starts a fresh installation. Moving an existing installation
requires an explicit data transfer. The [deployment note](../features/docker-deployment.md)
lists the commands and storage locations. New browser services need an individual
Compose profile, a working connector and synthetic tests. Adding a compatible
Chromium bank also requires its runtime files in `docker/Dockerfile.browser`
and its route in `docker/browser.env`. Keep existing ports stable. CI exercises
all Chromium connectors together. The service refuses a route table different
from the one packaged in its image.
