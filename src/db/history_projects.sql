SELECT k.author_email, k.project_key, COALESCE(p.name, k.project_key),
       CASE WHEN v.project_key IS NULL THEN 'private' ELSE 'public' END,
       COUNT(r.path)
FROM (
    SELECT author_email, project_key FROM agentsync_session_projects
    UNION
    SELECT author_email, project_key FROM agentsync_resources
    WHERE agent = 'claude' AND scope = 'project' AND kind = 'histories'
) k
LEFT JOIN agentsync_session_projects p
    ON p.author_email = k.author_email AND p.project_key = k.project_key
LEFT JOIN agentsync_public_projects v
    ON v.author_email = k.author_email AND v.project_key = k.project_key
LEFT JOIN agentsync_resources r
    ON r.author_email = k.author_email AND r.project_key = k.project_key
    AND r.agent = 'claude' AND r.scope = 'project' AND r.kind = 'histories'
    AND r.path LIKE 'claude/projects/%.jsonl' AND r.path NOT LIKE 'claude/projects/%/%/%'
WHERE k.author_email = ? OR v.project_key IS NOT NULL
GROUP BY k.author_email, k.project_key, p.name, v.project_key
ORDER BY COALESCE(p.name, k.project_key), k.author_email, k.project_key
