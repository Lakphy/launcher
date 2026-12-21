CREATE TABLE `subagent_history` (
	`id` integer PRIMARY KEY AUTOINCREMENT NOT NULL,
	`session_id` text NOT NULL,
	`runtime_id` text NOT NULL,
	`generation` text NOT NULL,
	`provider_id` text NOT NULL,
	`turn_id` text,
	`metadata` text NOT NULL,
	`output_bytes` integer DEFAULT 0 NOT NULL
);
--> statement-breakpoint
CREATE INDEX `subagents_by_session` ON `subagent_history` (`session_id`,`id`);--> statement-breakpoint
CREATE UNIQUE INDEX `subagent_instance` ON `subagent_history` (`session_id`,`generation`,`provider_id`);--> statement-breakpoint
CREATE TABLE `subagent_output` (
	`record_id` integer NOT NULL,
	`start_byte` integer NOT NULL,
	`content` text NOT NULL,
	PRIMARY KEY(`record_id`, `start_byte`)
);
