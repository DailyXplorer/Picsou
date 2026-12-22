-- Existing Desktop connections remain memory-only until a new sign-in opts in.
ALTER TABLE revolut_session ADD COLUMN webview_session_enc TEXT;
