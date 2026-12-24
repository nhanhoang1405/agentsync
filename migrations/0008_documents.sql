-- Memory and configuration files, older copies of synced files, and projects
-- that must not sync.
DO $migration$
BEGIN
    IF NOT EXISTS (
        SELECT 1 FROM pg_constraint
        WHERE conname = 'agentsync_resources_private_kinds_check'
          AND conrelid = 'agentsync_resources'::regclass
    ) THEN
        ALTER TABLE agentsync_resources
            DROP CONSTRAINT IF EXISTS agentsync_resources_kind_check;
        ALTER TABLE agentsync_resources
            ADD CONSTRAINT agentsync_resources_kind_check
            CHECK (kind IN ('tools', 'skills', 'histories', 'instructions', 'memory', 'config')),
            ADD CONSTRAINT agentsync_resources_private_kinds_check
            CHECK (kind NOT IN ('histories', 'memory', 'config') OR visibility = 'private');
    END IF;
END
$migration$;

CREATE TABLE IF NOT EXISTS agentsync_file_versions (
    version_key VARCHAR(64) PRIMARY KEY,
    author_email VARCHAR(255) NOT NULL,
    kind VARCHAR(32) NOT NULL,
    scope VARCHAR(16) NOT NULL,
    project_key VARCHAR(160) NOT NULL,
    path TEXT NOT NULL,
    content BYTEA NOT NULL,
    content_sha256 VARCHAR(64) NOT NULL,
    saved_at BIGINT NOT NULL
);
CREATE INDEX IF NOT EXISTS agentsync_file_versions_idx
    ON agentsync_file_versions (author_email, kind, project_key);

CREATE TABLE IF NOT EXISTS agentsync_excluded_projects (
    author_email VARCHAR(255) NOT NULL,
    project_key VARCHAR(160) NOT NULL,
    name TEXT NOT NULL,
    PRIMARY KEY(author_email,project_key)
);
