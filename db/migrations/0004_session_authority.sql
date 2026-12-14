CREATE TABLE `operations` (
	`instance_id` text NOT NULL,
	`operation_id` text NOT NULL,
	`session_id` text NOT NULL,
	`turn_id` text,
	`request_digest` text NOT NULL,
	`expected_revision` integer NOT NULL,
	`kind` text NOT NULL,
	`phase` text NOT NULL,
	`result` text,
	`committed_revision` integer,
	`created_at` integer NOT NULL,
	PRIMARY KEY(`instance_id`, `operation_id`)
);
--> statement-breakpoint
CREATE INDEX `operations_by_turn` ON `operations` (`session_id`,`turn_id`);--> statement-breakpoint
CREATE INDEX `operations_by_phase` ON `operations` (`phase`,`session_id`);--> statement-breakpoint
CREATE TABLE `session_authority_metadata` (
	`singleton` integer PRIMARY KEY NOT NULL,
	`instance_id` text NOT NULL
);
--> statement-breakpoint
CREATE TABLE `session_events` (
	`session_id` text NOT NULL,
	`seq` integer NOT NULL,
	`kind` text NOT NULL,
	`turn_id` text,
	`message_id` text,
	`payload` text NOT NULL,
	`created_at` integer NOT NULL,
	PRIMARY KEY(`session_id`, `seq`)
);
--> statement-breakpoint
CREATE TABLE `session_heads` (
	`session_id` text PRIMARY KEY NOT NULL,
	`revision` integer NOT NULL,
	`last_committed_seq` integer NOT NULL,
	`earliest_seq` integer NOT NULL,
	`write_mode` text NOT NULL,
	`active_turn_id` text,
	`deleted_revision` integer,
	`queue_length` integer NOT NULL
);

--> statement-breakpoint
-- The database identity survives worker epochs and SQLite-level snapshots.
INSERT INTO session_authority_metadata(singleton, instance_id) VALUES(1, lower(hex(randomblob(16))));
--> statement-breakpoint
-- Existing snapshots are still readable by v9. Promote each session only on
-- its first durable runtime event or a version-checked edit.
INSERT INTO session_heads(session_id, revision, last_committed_seq, earliest_seq,
                          write_mode, active_turn_id, deleted_revision, queue_length)
SELECT s.id, 0, 0, 0, 'legacy', NULL, NULL,
       CASE WHEN json_valid(d.data) THEN coalesce(json_array_length(d.data, '$.queued_messages'), 0) ELSE 0 END
FROM sessions AS s LEFT JOIN session_details AS d ON d.session_id = s.id;
--> statement-breakpoint
INSERT OR REPLACE INTO session_heads(session_id, revision, last_committed_seq, earliest_seq,
                                     write_mode, active_turn_id, deleted_revision, queue_length)
SELECT session_id, 1, 0, 0, 'daemon', NULL, 1, 0 FROM session_tombstones;
