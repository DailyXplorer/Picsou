-- How long each bank connection lasted, so that a long observation outlives the 30 events of
-- sync_history. No bank answer, account, balance, name or secret.
CREATE TABLE IF NOT EXISTS sync_connection (
    id BIGSERIAL PRIMARY KEY,
    member_id BIGINT NOT NULL REFERENCES family_member(id) ON DELETE CASCADE,
    source VARCHAR(32) NOT NULL,
    -- One provider can serve several banks: the local requisition id, 0 for every other source.
    slot BIGINT NOT NULL DEFAULT 0,
    first_seen_at TIMESTAMPTZ NOT NULL,
    signed_in_at TIMESTAMPTZ,
    renewed_at TIMESTAMPTZ,
    synced_at TIMESTAMPTZ,
    interrupted_at TIMESTAMPTZ,
    interruption VARCHAR(64),
    ended_at TIMESTAMPTZ,
    ended_by VARCHAR(16) CHECK (ended_by IN ('signIn', 'removed'))
);
CREATE UNIQUE INDEX IF NOT EXISTS uk_sync_connection_open
    ON sync_connection (member_id, source, slot) WHERE ended_at IS NULL;

CREATE TABLE IF NOT EXISTS sync_connection_day (
    connection_id BIGINT NOT NULL REFERENCES sync_connection(id) ON DELETE CASCADE,
    day DATE NOT NULL,
    synced BIGINT NOT NULL DEFAULT 0,
    renewed BIGINT NOT NULL DEFAULT 0,
    failed BIGINT NOT NULL DEFAULT 0,
    refused BIGINT NOT NULL DEFAULT 0,
    PRIMARY KEY (connection_id, day)
);

-- When Picsou itself was running, to tell a bank that ended a session from a computer that was off.
CREATE TABLE IF NOT EXISTS app_run (
    id BIGSERIAL PRIMARY KEY,
    started_at TIMESTAMPTZ NOT NULL,
    seen_at TIMESTAMPTZ NOT NULL
);
