/**
 * Launcher local state schema.
 *
 * Drizzle is a build-time tool here: `bun run db:generate` diffs this file and
 * writes plain SQL into `db/migrations`, which the Rust app applies at startup
 * (see `apply_migrations` in `src/persistence.rs`). drizzle-orm never ships in
 * the binary — Rust owns every query.
 *
 * Session history is kept out of the `sessions` row: the row holds only what
 * the session list renders, so listing is a scan over narrow rows. The
 * transcript lives in `session_details` and messages in `messages`, both
 * fetched only when a session is opened.
 */

import { index, integer, primaryKey, sqliteTable, text, uniqueIndex } from "drizzle-orm/sqlite-core";

export const projects = sqliteTable("projects", {
  id: text("id").primaryKey(),
  name: text("name").notNull(),
  path: text("path").notNull(),
  /** Order shown in the sidebar. */
  position: integer("position").notNull(),
  /** When the project was added, unix seconds. */
  createdAt: integer("created_at").notNull(),
});

export const sessions = sqliteTable(
  "sessions",
  {
    id: text("id").primaryKey(),
    projectId: text("project_id").notNull(),
    /** Explicit user title; "New task" means the automatic fallback is active. */
    title: text("title").notNull(),
    /** Provider-generated title, with the first prompt as a local fallback. */
    autoTitle: text("auto_title"),
    provider: text("provider").notNull(),
    model: text("model"),
    status: text("status").notNull(),
    /** Session creation time, unix seconds. */
    createdAt: integer("created_at").notNull(),
    /** Any mutation, unix seconds — including title edits and truncation. */
    updatedAt: integer("updated_at").notNull(),
    /** Completion of the most recent assistant turn, unix seconds. */
    lastReplyAt: integer("last_reply_at"),
  },
  (table) => [
    index("sessions_by_project").on(table.projectId, table.updatedAt),
    index("sessions_by_updated_at").on(table.updatedAt),
    index("sessions_by_last_reply_at").on(table.lastReplyAt),
  ],
);

/**
 * Conversation messages, one row each.
 *
 * Split out of `sessions.data` so appending to a long conversation writes one
 * small row instead of rewriting the whole history, and so a message can be
 * read or counted without deserializing a transcript.
 */
export const messages = sqliteTable(
  "messages",
  {
    id: text("id").primaryKey(),
    sessionId: text("session_id").notNull(),
    turnId: text("turn_id"),
    /** Ordinal within the session; conversation order, not wall-clock. */
    position: integer("position").notNull(),
    role: text("role").notNull(),
    content: text("content").notNull(),
    /** User-visible text before provider-facing attachment mentions. */
    displayContent: text("display_content"),
    /** JSON-serialized MessageAttachment array. */
    attachments: text("attachments").notNull().default("[]"),
    createdAt: integer("created_at").notNull(),
    streaming: integer("streaming", { mode: "boolean" }).notNull(),
  },
  (table) => [index("messages_by_session").on(table.sessionId, table.position)],
);

/**
 * The rest of `AgentSession` as JSON — transcript blocks, turns, provider
 * cursor.
 *
 * Split from `sessions` because it is large and rarely read: keeping it in the
 * row would mean listing sessions pages through every transcript, and every
 * title edit rewrites a transcript-sized row.
 */
export const sessionDetails = sqliteTable("session_details", {
  sessionId: text("session_id").primaryKey(),
  data: text("data").notNull(),
});

/** Explicit deletions outlive the process and late saves from offline clients. */
export const sessionTombstones = sqliteTable("session_tombstones", {
  sessionId: text("session_id").primaryKey(),
  deletedAt: integer("deleted_at").notNull(),
});

/**
 * Immutable recovery snapshots for legacy sessions with multiple messages at
 * one position. Preserve raw column values, including the original attachment
 * and detail JSON, before allowing subsequent snapshots to replace any rows.
 */
export const sessionConflicts = sqliteTable("session_conflicts", {
  sessionId: text("session_id").primaryKey(),
  archivedAt: integer("archived_at").notNull(),
  session: text("session"),
  detail: text("detail"),
  messages: text("messages").notNull(),
});

/** Persistent identity of this database, independent of the transport epoch. */
export const sessionAuthorityMetadata = sqliteTable("session_authority_metadata", {
  singleton: integer("singleton").primaryKey(),
  instanceId: text("instance_id").notNull(),
});

export const sessionHeads = sqliteTable("session_heads", {
  sessionId: text("session_id").primaryKey(),
  revision: integer("revision").notNull(),
  lastCommittedSeq: integer("last_committed_seq").notNull(),
  earliestSeq: integer("earliest_seq").notNull(),
  writeMode: text("write_mode").notNull(),
  activeTurnId: text("active_turn_id"),
  deletedRevision: integer("deleted_revision"),
  queueLength: integer("queue_length").notNull(),
});

export const sessionEvents = sqliteTable(
  "session_events",
  {
    sessionId: text("session_id").notNull(),
    seq: integer("seq").notNull(),
    kind: text("kind").notNull(),
    turnId: text("turn_id"),
    messageId: text("message_id"),
    payload: text("payload").notNull(),
    createdAt: integer("created_at").notNull(),
  },
  (table) => [primaryKey({ columns: [table.sessionId, table.seq] })],
);

export const operations = sqliteTable(
  "operations",
  {
    instanceId: text("instance_id").notNull(),
    operationId: text("operation_id").notNull(),
    sessionId: text("session_id").notNull(),
    turnId: text("turn_id"),
    requestDigest: text("request_digest").notNull(),
    expectedRevision: integer("expected_revision").notNull(),
    kind: text("kind").notNull(),
    phase: text("phase").notNull(),
    result: text("result"),
    committedRevision: integer("committed_revision"),
    createdAt: integer("created_at").notNull(),
  },
  (table) => [
    primaryKey({ columns: [table.instanceId, table.operationId] }),
    index("operations_by_turn").on(table.sessionId, table.turnId),
    index("operations_by_phase").on(table.phase, table.sessionId),
  ],
);

/** Read-only child roster. A new driver may reuse both runtime and child ids. */
export const subagentHistory = sqliteTable(
  "subagent_history",
  {
    id: integer("id").primaryKey({ autoIncrement: true }),
    sessionId: text("session_id").notNull(),
    runtimeId: text("runtime_id").notNull(),
    generation: text("generation").notNull(),
    providerId: text("provider_id").notNull(),
    turnId: text("turn_id"),
    metadata: text("metadata").notNull(),
    outputBytes: integer("output_bytes").notNull().default(0),
  },
  (table) => [
    index("subagents_by_session").on(table.sessionId, table.id),
    uniqueIndex("subagent_instance").on(table.sessionId, table.generation, table.providerId),
  ],
);

/** UTF-8 byte offsets allow seeking without reading an entire child log. */
export const subagentOutput = sqliteTable(
  "subagent_output",
  {
    recordId: integer("record_id").notNull(),
    startByte: integer("start_byte").notNull(),
    content: text("content").notNull(),
  },
  (table) => [primaryKey({ columns: [table.recordId, table.startByte] })],
);
