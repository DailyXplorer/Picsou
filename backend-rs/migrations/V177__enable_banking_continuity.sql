-- Only a provider response can establish these values. Older rows learn them on refresh.
ALTER TABLE requisition ADD COLUMN IF NOT EXISTS consent_valid_until TIMESTAMPTZ;
ALTER TABLE account ADD COLUMN IF NOT EXISTS eb_savings_key VARCHAR(64);
