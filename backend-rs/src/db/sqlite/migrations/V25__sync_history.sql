-- One bounded timeline per member and connector. No bank payloads or free-form messages.
CREATE TABLE sync_history (
    id INTEGER PRIMARY KEY,
    member_id INTEGER NOT NULL REFERENCES family_member(id) ON DELETE CASCADE,
    source VARCHAR(32) NOT NULL,
    occurred_at TEXT NOT NULL,
    started_at TEXT,
    kind VARCHAR(16) NOT NULL,
    stage VARCHAR(16),
    code VARCHAR(64)
);
CREATE INDEX sync_history_recent ON sync_history (member_id, source, id DESC);
