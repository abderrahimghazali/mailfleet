-- One row per recipient of a campaign's current send, fixed when the send
-- starts, so an interrupted send can resume without mailing anyone twice.
CREATE TABLE send_recipients (
  campaign_id TEXT NOT NULL REFERENCES campaigns(id) ON DELETE CASCADE,
  email TEXT NOT NULL COLLATE NOCASE,
  contact_id TEXT,
  first_name TEXT,
  last_name TEXT,
  status TEXT NOT NULL DEFAULT 'Pending' CHECK (status IN ('Pending', 'Sent', 'Failed')),
  ses_message_id TEXT,
  error TEXT,
  attempted_at TEXT,
  PRIMARY KEY (campaign_id, email)
) STRICT, WITHOUT ROWID;
CREATE INDEX idx_send_recipients_status ON send_recipients(campaign_id, status);
