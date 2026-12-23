-- How long each bank connection lasted, so that a long observation outlives the 30 events of
-- sync_history. No bank answer, account, balance, name or secret.
CREATE TABLE IF NOT EXISTS sync_connection (
    id INTEGER PRIMARY KEY,
    member_id INTEGER NOT NULL REFERENCES family_member(id) ON DELETE CASCADE,
    source VARCHAR(32) NOT NULL,
    -- One provider can serve several banks: the local requisition id, 0 for every other source.
    slot INTEGER NOT NULL DEFAULT 0,
    first_seen_at TEXT NOT NULL,
    signed_in_at TEXT,
    renewed_at TEXT,
    synced_at TEXT,
    interrupted_at TEXT,
    interruption VARCHAR(64),
    ended_at TEXT,
    ended_by VARCHAR(16) CHECK (ended_by IN ('signIn', 'removed'))
);
CREATE UNIQUE INDEX IF NOT EXISTS uk_sync_connection_open
    ON sync_connection (member_id, source, slot) WHERE ended_at IS NULL;

CREATE TABLE IF NOT EXISTS sync_connection_day (
    connection_id INTEGER NOT NULL REFERENCES sync_connection(id) ON DELETE CASCADE,
    day TEXT NOT NULL,
    synced INTEGER NOT NULL DEFAULT 0,
    renewed INTEGER NOT NULL DEFAULT 0,
    failed INTEGER NOT NULL DEFAULT 0,
    refused INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (connection_id, day)
);

-- When Picsou itself was running, to tell a bank that ended a session from a computer that was off.
CREATE TABLE IF NOT EXISTS app_run (
    id INTEGER PRIMARY KEY,
    started_at TEXT NOT NULL,
    seen_at TEXT NOT NULL
);
