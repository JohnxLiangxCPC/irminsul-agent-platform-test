-- Earlier attempts have no trusted classification. Keep them non-replayable.
ALTER TABLE irminsul.steps ADD COLUMN action text NOT NULL DEFAULT 'unclassified'
    CHECK (action IN ('unclassified', 'model', 'read'));
ALTER TABLE irminsul.steps ALTER COLUMN action DROP DEFAULT;
GRANT INSERT, UPDATE (state) ON irminsul.steps TO irminsul_app;
