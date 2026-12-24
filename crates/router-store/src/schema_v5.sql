-- Size of what the orchestrator itself sent to the agent.
ALTER TABLE steps ADD COLUMN prompt_bytes INTEGER;
PRAGMA user_version = 5;
