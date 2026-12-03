CREATE TABLE IF NOT EXISTS agentsync_session_projects (
    author_email VARCHAR(255) NOT NULL,
    project_key VARCHAR(160) NOT NULL,
    name TEXT NOT NULL,
    PRIMARY KEY(author_email,project_key)
);

CREATE TABLE IF NOT EXISTS agentsync_public_projects (
    author_email VARCHAR(255) NOT NULL,
    project_key VARCHAR(160) NOT NULL,
    PRIMARY KEY(author_email,project_key)
);
