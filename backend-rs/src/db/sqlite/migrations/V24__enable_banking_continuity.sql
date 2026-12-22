-- Only a provider response can establish these values. Older rows learn them on refresh.
ALTER TABLE requisition ADD COLUMN consent_valid_until TEXT;
ALTER TABLE account ADD COLUMN eb_savings_key TEXT;
