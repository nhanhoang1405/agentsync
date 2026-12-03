-- Skills and sessions removed from the archive. Sync skips local copies that
-- are not newer than the removal, so other devices do not upload them again.
CREATE TABLE IF NOT EXISTS agentsync_removed_resources (
    author_email VARCHAR(255) NOT NULL,
    kind VARCHAR(32) NOT NULL,
    project_key VARCHAR(160) NOT NULL,
    name VARCHAR(255) NOT NULL,
    removed_at BIGINT NOT NULL,
    PRIMARY KEY(author_email,kind,project_key,name)
);
