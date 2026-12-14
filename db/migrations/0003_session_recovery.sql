CREATE TABLE `session_conflicts` (
	`session_id` text PRIMARY KEY NOT NULL,
	`archived_at` integer NOT NULL,
	`session` text,
	`detail` text,
	`messages` text NOT NULL
);
--> statement-breakpoint
CREATE TABLE `session_tombstones` (
	`session_id` text PRIMARY KEY NOT NULL,
	`deleted_at` integer NOT NULL
);

--> statement-breakpoint
-- Keep the entire original projection, even non-conflicting rows from this
-- session and missing details. Never pick a winner by text, id or position.
WITH conflicted AS (
    SELECT DISTINCT session_id FROM messages
    GROUP BY session_id, position HAVING count(*) > 1
)
INSERT INTO session_conflicts(session_id, archived_at, session, detail, messages)
SELECT c.session_id, unixepoch(),
       CASE WHEN s.id IS NOT NULL THEN json_object(
           'id', s.id, 'project_id', s.project_id, 'title', s.title,
           'auto_title', s.auto_title, 'provider', s.provider, 'model', s.model,
           'status', s.status, 'created_at', s.created_at, 'updated_at', s.updated_at,
           'last_reply_at', s.last_reply_at
       ) END,
       d.data,
       (SELECT json_group_array(json_object(
           'rowid', original_rowid, 'id', id, 'session_id', session_id,
           'turn_id', turn_id, 'position', position, 'role', role,
           'content', content, 'display_content', display_content,
           'attachments', attachments, 'created_at', created_at, 'streaming', streaming
       )) FROM (
           SELECT rowid AS original_rowid, * FROM messages
           WHERE session_id = c.session_id ORDER BY position, rowid
       ))
FROM conflicted AS c
LEFT JOIN sessions AS s ON s.id = c.session_id
LEFT JOIN session_details AS d ON d.session_id = c.session_id;
