-- An opted-in Desktop session is independent of the server's saved login.
ALTER TABLE revolut_session ADD COLUMN IF NOT EXISTS webview_session_enc TEXT;
