-- An outstanding intent may still finish after cancellation was requested.
-- Keep this signal independent of the worker's fencing epoch.
ALTER TABLE irminsul.runs ADD COLUMN cancel_requested boolean NOT NULL DEFAULT false;
GRANT UPDATE (cancel_requested) ON irminsul.runs TO irminsul_app;
