-- Skills and project instructions were stored under the label 'codex' although
-- they sync with the same tool as everything else. Files only the old label
-- can hold stay behind for `agentsync remove-codex-data`.
DO $migration$
BEGIN
    IF EXISTS (
        SELECT 1 FROM agentsync_resources
        WHERE agent = 'codex'
          AND ((kind = 'skills' AND (path LIKE 'skills/%' OR path LIKE '.claude/skills/%'))
               OR (kind = 'instructions' AND scope = 'project'))
    ) THEN
        -- Both labels hold a file when an older version ran after the rename.
        -- Keep the newest copy.
        DELETE FROM agentsync_resources stale
        USING agentsync_resources other
        WHERE stale.author_email = other.author_email AND stale.kind = other.kind
          AND stale.scope = other.scope AND stale.project_key = other.project_key
          AND stale.path = other.path
          AND stale.kind IN ('skills', 'instructions')
          AND ((stale.agent = 'claude' AND other.agent = 'codex'
                AND COALESCE(stale.source_modified_at, stale.updated_at)
                    < COALESCE(other.source_modified_at, other.updated_at))
               OR (stale.agent = 'codex' AND other.agent = 'claude'
                   AND COALESCE(stale.source_modified_at, stale.updated_at)
                       <= COALESCE(other.source_modified_at, other.updated_at)));
        UPDATE agentsync_resources SET agent = 'claude'
        WHERE agent = 'codex'
          AND ((kind = 'skills' AND (path LIKE 'skills/%' OR path LIKE '.claude/skills/%'))
               OR (kind = 'instructions' AND scope = 'project'));
    END IF;
    IF EXISTS (SELECT 1 FROM agentsync_skill_versions WHERE agent = 'codex') THEN
        -- Continue the numbering of versions already saved under the new label.
        UPDATE agentsync_skill_versions renamed
        SET agent = 'claude',
            version = renamed.version + COALESCE((
                SELECT max(current.version) FROM agentsync_skill_versions current
                WHERE current.agent = 'claude'
                  AND current.author_email = renamed.author_email
                  AND current.scope = renamed.scope
                  AND current.project_key = renamed.project_key
                  AND current.skill_name = renamed.skill_name
            ), 0)
        WHERE renamed.agent = 'codex';
    END IF;
END
$migration$;
