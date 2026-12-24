-- Which content a check ran on, and the tests it reported.
ALTER TABLE test_results ADD COLUMN stage TEXT NOT NULL DEFAULT 'change';
ALTER TABLE test_results ADD COLUMN tree TEXT NOT NULL DEFAULT '';
ALTER TABLE test_results ADD COLUMN tests TEXT NOT NULL DEFAULT '{}';
ALTER TABLE test_results ADD COLUMN signature TEXT NOT NULL DEFAULT '';
-- The exact versions an approval applied to.
ALTER TABLE decisions ADD COLUMN source_tree TEXT;
ALTER TABLE decisions ADD COLUMN target_commit TEXT;
ALTER TABLE decisions ADD COLUMN accepted TEXT;
PRAGMA user_version = 2;
