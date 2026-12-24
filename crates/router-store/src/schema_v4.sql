-- Whether the work of a step held up: judged by checks and people, not by the
-- agent having finished. NULL where nothing is known.
ALTER TABLE steps ADD COLUMN kind TEXT;
ALTER TABLE steps ADD COLUMN outcome TEXT;
ALTER TABLE steps ADD COLUMN outcome_reason TEXT;
PRAGMA user_version = 4;
