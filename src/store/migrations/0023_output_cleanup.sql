-- Schema v23 (additive): retryable unlinks for paths whose last retained reference is gone.
CREATE TABLE output_cleanup (
    path TEXT NOT NULL PRIMARY KEY,
    retry_ms INTEGER NOT NULL DEFAULT 0
) STRICT;

CREATE INDEX output_cleanup_due ON output_cleanup (retry_ms, path);
CREATE INDEX events_body_path ON events (body_path) WHERE body_path IS NOT NULL;
CREATE INDEX kept_runs_stdout ON job_runs (stdout_path) WHERE kept = 1 AND stdout_path IS NOT NULL;
CREATE INDEX kept_runs_stderr ON job_runs (stderr_path) WHERE kept = 1 AND stderr_path IS NOT NULL;

-- The queue also excludes reusing a path between the committed final release and unlink.
CREATE TRIGGER events_output_insert BEFORE INSERT ON events
WHEN NEW.body_path IS NOT NULL AND NEW.body_path IN (SELECT path FROM output_cleanup)
BEGIN SELECT RAISE(ABORT, 'event body path is pending deletion'); END;

CREATE TRIGGER events_output_update BEFORE UPDATE OF body_path ON events
WHEN NEW.body_path IS NOT NULL AND NEW.body_path IN (SELECT path FROM output_cleanup)
BEGIN SELECT RAISE(ABORT, 'event body path is pending deletion'); END;

CREATE TRIGGER runs_output_insert BEFORE INSERT ON job_runs
WHEN NEW.kept = 1 AND (NEW.stdout_path IN (SELECT path FROM output_cleanup)
                   OR NEW.stderr_path IN (SELECT path FROM output_cleanup))
BEGIN SELECT RAISE(ABORT, 'run output path is pending deletion'); END;

CREATE TRIGGER runs_output_update BEFORE UPDATE OF kept, stdout_path, stderr_path ON job_runs
WHEN NEW.kept = 1 AND (NEW.stdout_path IN (SELECT path FROM output_cleanup)
                   OR NEW.stderr_path IN (SELECT path FROM output_cleanup))
BEGIN SELECT RAISE(ABORT, 'run output path is pending deletion'); END;
