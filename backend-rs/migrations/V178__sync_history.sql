-- One bounded timeline per member and connector. No bank payloads or free-form messages.
CREATE TABLE sync_history (
    id BIGSERIAL PRIMARY KEY,
    member_id BIGINT NOT NULL REFERENCES family_member(id) ON DELETE CASCADE,
    source VARCHAR(32) NOT NULL,
    occurred_at TIMESTAMPTZ NOT NULL,
    started_at TIMESTAMPTZ,
    kind VARCHAR(16) NOT NULL,
    stage VARCHAR(16),
    code VARCHAR(64)
);
CREATE INDEX sync_history_recent ON sync_history (member_id, source, id DESC);
