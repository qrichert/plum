-- The last action in a folder decision identifies its Undo group.
-- All other commands, including older history, undo one file at a time.
ALTER TABLE actions ADD COLUMN folder_batch INTEGER;
CREATE INDEX folder_batch ON actions(folder_batch)
    WHERE folder_batch IS NOT NULL;

PRAGMA user_version = 14;
