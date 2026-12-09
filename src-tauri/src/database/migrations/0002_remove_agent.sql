DROP TABLE agent_messages;
DROP TABLE agent_sessions;
UPDATE settings SET data = json_remove(data, '$.ai_settings');
