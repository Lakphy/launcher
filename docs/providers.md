# Provider integrations

This guide covers how Launcher starts each coding agent, keeps a conversation
alive, and handles approvals, follow-ups and recovery over the agent's protocol.

How each of them names a session — which are read from the provider, which are
polled off disk, and the one Launcher generates itself — is in
[titles.md](titles.md).

The [driver interface](../crates/launcher-core/src/driver/mod.rs) connects
[twelve providers](../crates/launcher-protocol/src/model.rs) through seven
transports. Each supports a session that spans multiple turns.

| Transport | File | Providers |
| --- | --- | --- |
| Codex app-server (JSON-RPC over stdio) | [driver/codex.rs](../crates/launcher-core/src/driver/codex.rs) | Codex CLI |
| Agent Client Protocol (JSON-RPC over stdio) | [driver/acp.rs](../crates/launcher-core/src/driver/acp.rs) | Antigravity (`agy`), Cursor CLI, Fx, Grok Build, Kimi Code |
| OpenCode background service (HTTP + server-sent events) | [driver/opencode.rs](../crates/launcher-core/src/driver/opencode.rs) | OpenCode |
| Pi RPC mode (NDJSON request/response over stdio) | [driver/pi.rs](../crates/launcher-core/src/driver/pi.rs) | Pi, Oh My Pi |
| Claude streaming-input session (NDJSON over stdio) | [driver/claude.rs](../crates/launcher-core/src/driver/claude.rs) | Claude Code |
| Amp streaming-JSON session (NDJSON over stdio) | [driver/amp.rs](../crates/launcher-core/src/driver/amp.rs) | Amp |
| Harness client API (typed HTTP + downlink streams) | [driver/deepseek.rs](../crates/launcher-core/src/driver/deepseek.rs) | DeepSeek Harness |

## Subagents

The provider creates the children. Launcher associates each child with its
parent and, where available, the tool call that dispatched it. A single call
can launch several children. The parent's tool card records the call, while
each child's output and status travel separately as `BackgroundWork` events.
Late updates to an existing card leave the current text or reasoning open.
Approvals and questions still use the provider's original request identifiers.

| Provider | Source of child details | Individual stop |
| --- | --- | --- |
| Codex CLI | App-server collaboration calls, `subAgentActivity` and descendant thread events | `turn/interrupt` for the child's active thread and turn |
| Claude Code | Agent or Task calls, task notifications and forwarded child messages | `stop_task` with a live task ID |
| OpenCode | Child sessions, task metadata and session-scoped event streams | Abort after verifying the child belongs to the parent |
| DeepSeek Harness | Child descriptors, history and multiplexed session events | `subagent.interrupt` for a running continuable session |
| Pi | The subagent extension's single, parallel or chained tool results | No separate stop in these tool results |
| Oh My Pi | Subagent event subscription, with task results as a fallback | `cancel_subagent` for a subscribed child with a session |
| Amp | Task calls, child messages with `parent_tool_use_id` and results | No separate stop in this stream |
| Cursor CLI | ACP child sessions, including Cursor's legacy capability negotiation | When the child advertises cancellation |
| Grok Build | ACP child sessions or the xAI subagent extension | When child cancellation is supported |
| Antigravity | ACP child sessions or the delegated batch and its member tasks | When the child advertises cancellation |
| Kimi Code | ACP child sessions or agent tool calls and results | When the child advertises cancellation |
| Fx | ACP child sessions or delegation and the later agent report | When the child advertises cancellation |

Details depend on the installed CLI, model and extensions. A tool-only
integration can report a task and its result without providing live text or
a child control. Launcher never substitutes a parent interrupt for a missing
child control.

### Subagent history

On desktop and web, the right panel overview lists active **Subagents**.
Choose **More** beside the count to see current and past runs for this
session, even when the count is zero. On mobile, open **Subagents** and
choose **History**. Saved runs are read-only and available even when the
provider is offline. A child whose last status was live when its runtime
ended appears as lost until the provider reports a new run.

The daemon stores each child's metadata in `subagent_history` and the public
output it receives in `subagent_output` in the session database. Each driver
instance has a fresh generation so that repeated provider IDs cannot overwrite
older runs. A full output snapshot replaces earlier output for that run,
deltas append, and status updates preserve the output. The daemon commits
these changes before broadcasting them. Deleting the session also deletes its
child records and output. Existing sessions keep their parent transcripts.
The upgrade cannot recover output discarded by earlier versions or withheld
by a provider.

Clients check the `subagentHistory` capability. `listSubagents` reads up to
24 metadata rows at a time, newest first. `readSubagentOutput` seeks by
record ID and UTF-8 byte offset in pages of up to 32 KiB. Use the returned
offset to continue. Neither page size limits how much history is saved.
An attachment still supplies a separate live snapshot for fast reconnects.
It includes active children, up to 24 recently settled children, and at most
128 KiB of output per child. Its sequence prevents duplicate replay.

## The driver contract

The daemon owns the provider runtime. Its [local driver](../crates/launcher-core/src/driver/mod.rs)
receives `DriverStartOptions` with the binary, working directory, access mode,
model, effort, service tier, context window, agent preset, Computer Use flag and
resume cursor. Desktop, web and mobile clients attach to the daemon. The
[wire protocol](../crates/launcher-protocol/src/protocol.rs) and
[event codec](../crates/launcher-protocol/src/driver_wire.rs) carry commands and
ordered events across that boundary.

The [daemon](../crates/launcher-core/src/daemon/authority.rs) forwards the first
text delta immediately and batches adjacent deltas of the same kind. A request,
activity or turn boundary ends a batch. Pending `Permission` and
`UserInputRequested` events can be restored on attach. `RequestResolved`
withdraws a provider request, and a late answer cannot revive it.

The v9 handshake negotiates `supportsProviderReceipts` and `providerReceipts`.
A warm client can submit a single prompt with its original display text, attachment
references, expected configuration and last acknowledged revision. The session gate
checks that configuration before a provider sees the prompt. Older clients retain
the snapshot path. New events use a compatible sequence-preserving projection
when replaying to those clients.

For live input, `DriverControl::supports_steer` describes whether a transport
can inject a message into a running turn. The daemon associates a submission
with a turn and a stable message ID. The driver's result becomes a
`SteerReceipt` shared by observers.

| Driver outcome | Follow-up handling |
| --- | --- |
| `SteerAccepted` | The message joins the active turn. The evidence varies by transport, as documented below. |
| `SteerRejected` or no steering capability | Keep a single copy in the follow-up queue. |
| `SteerUnconfirmed` or a turn ending before an acknowledgement | Retain the uncertain outcome for review. Automatic replay could execute the same instruction twice. |

The pending submission is durable before the driver receives it. An accepted
receipt records the strongest evidence available from that transport. Amp
reports a successful write, Claude and Codex wait for a matching message echo,
and other drivers report their protocol acknowledgement. Only the daemon
decides whether to queue. The captured text and attachment references travel
with the same ID when the daemon takes over after a disconnect.

Promoting an existing queue row to a live message keeps that ID until a
receipt moves it. A separate request ID distinguishes an explicit retry from
a duplicate RPC. A submission racing a settled turn can only join the queue
of the last matching turn. A failed or interrupted turn never triggers an
automatic drain. Modern steer requests use the same settings check as a
prompt. The offline worker also verifies the saved access mode and explicit
model choices before dispatch.

Every driver normalizes its tool events into one `ActivityItem`
(`Reasoning | Command | FileChange | Search | Plan | Tool`) via
[driver/activity.rs](../crates/launcher-core/src/driver/activity.rs), so the transcript renders
provider-agnostic rows. Tool titles prefer a `title` argument when the tool
supplies one, then fall back to the command, the query, or a de-camel-cased
tool name.

### Runtime lifetime in the app

The [desktop runtime](../src/app/runtime.rs) keeps a handle for each attached
session. Switching views or detaching an observer leaves ongoing work with
the daemon. Deleting a session, replacing a provider, losing a process or
failing to restore a Pi fork can end the runtime.

Stop drops the runtime for Codex, whose app-server owns the Computer Use process
tree, and for Amp, which offers no interrupt on its stream — for both, stopping
means ending the process, and the next prompt resumes the native thread
(`thread/resume`, `threads continue`). Every other provider has a protocol
interrupt and keeps its runtime (`retain_runtime_after_cancel`).

The daemon returns the configuration revision and field outcomes in
`OptionsApplied`. `DriverControl::apply_options` returns true for a confirmed
change or one the transport can send on the next turn. A failed or unsupported
live change requires a restart before another prompt uses the new settings.
The desktop rechecks launch options after worktree preparation. An edit that
arrived during startup can restart the driver in the prepared directory.

| Transport | Live model settings | Access mode changes |
| --- | --- | --- |
| Codex | Model, effort and service tier ride on `turn/start`. | Restart |
| Pi and Oh My Pi | Wait for `set_model` and `set_thinking_level` responses. | Full access only |
| ACP | Wait for model selection and the provider's applicable config requests. | Restart |
| OpenCode | Switch the session model and variant. | Update local permission handling |
| DeepSeek Harness | Use `session.selectModel` with optional effort. | Update native permission boundary and local handling |
| Claude | Wait for `set_model` for model and context window. Effort changes require a restart. | Restart |
| Amp | Model, effort and fast mode are launch arguments. | Full access only |

`TurnFinished` normally leaves the runtime available. The daemon checks idle
sessions at five-minute intervals. A desktop attached to an older daemon
continues to use its own idle sweep. The daemon considers retirement
after 30 minutes and requires a resume cursor. Active turns, pending questions,
unsettled steers, queued input, live background work, cancellation, active goals
and stalled writes protect a session from idle retirement. Two or more
connected observers also keep a runtime alive.

### Command output and instance boundaries

Completed command results larger than 4 KiB receive a UTF-8 preview of up to
256 bytes and a session-scoped reference. Expanded details read the body using
`readToolOutput`. [The local cache](../crates/launcher-core/src/persistence/tool_outputs.rs)
keeps up to 1 MiB per body and up to 512 results or 32 MiB per session.
The result, cache eviction and event journal commit in one transaction.
A failed cache write falls back to inline output. A failed journal write
rolls back that batch, including eviction. Eviction preserves the preview. A fork inherits the preview and drops the
original session's reference. Background process streams have separate limits.

[Instance identity](../crates/launcher-core/src/provider_instance.rs) includes
the provider, executable path and provider configuration roots. Where available
it includes a stable account identifier. File timestamps also invalidate the
model catalog without changing the identity on routine token refreshes.
Older quota samples without an owner remain in the database. A newly selected
instance starts its own history. CLI discovery alone cannot establish sign-in or
model access. Some providers expose no stable account ID, so an account switch
in the same directory may require a refresh.

### How the long-lived processes actually die

For ordinary stdio shutdown, closing the input stream lets the CLI exit.

1. The driver is dropped, which sends `CommandMessage::Shutdown` (and drops the
   command `Sender`, so a missed send has the same effect).
2. The writer thread breaks out of its loop and returns, dropping the
   `ChildStdin` it owns.
3. The provider sees EOF on stdin and exits.
4. Its stdout closes, ending the reader thread, and `ProcessExited` is emitted.

Reader and process threads drain output and reap children. The ACP SDK
manages its stdio process. [DeepSeek's pool](../crates/launcher-core/src/deepseek_pool.rs)
owns the Harness server and shuts it down when the last lease is released.

**OpenCode is different again**: Launcher does not own the process at all. Its
background service belongs to the user and outlives every Launcher task, so
dropping a runtime only unsubscribes that session from the shared event stream
([opencode_service.rs](../crates/launcher-core/src/opencode_service.rs)). Launcher never
signals the service, never calls its stop route, and never writes its
registration file.

Stopping Amp ends its process. A Grok fork uses a separate short-lived server.

## At a glance

The table is generated from the shared provider contract by `cargo run -p launcher-protocol --bin export_types`.
It describes the upper bound for each driver. A running session uses its live steering
flag, available models and accepted access mode. Models refers to discovery, and
Window refers to a selectable context window. A history fork uses bounded text,
while a copy fork duplicates provider state before truncation.

<!-- provider-matrix -->
| Provider | CLI | Access | Mid-turn | Fork | Models | Tier | Window | Computer Use | MCP |
|---|---|---|---|---|---|---|---|---|---|
| Amp | `amp` | Full only | steer | history | no | yes | no | no | yes |
| Antigravity | `agy` | selectable | steer | history | yes | no | no | no | yes |
| Claude Code | `claude` | selectable | steer | native | yes | no | yes | no | yes |
| Codex CLI | `codex` | selectable | steer | native | yes | yes | no | yes | yes |
| Cursor CLI | `cursor-agent` | selectable | steer | history | yes | yes | yes | no | yes |
| DeepSeek Harness | `dsh` | selectable | steer | native | yes | no | no | no | no |
| Fx | `fx` | selectable | queue | unavailable | yes | no | no | no | no |
| OpenCode | `opencode` | selectable | steer | native | yes | no | no | yes | yes |
| Grok Build | `grok` | selectable | steer | copy | yes | no | no | yes | yes |
| Kimi Code | `kimi` | selectable | queue | unavailable | yes | no | no | no | yes |
| Oh My Pi | `omp` | Full only | steer | native | yes | no | no | no | yes |
| Pi | `pi` | Full only | steer | native | yes | no | no | yes | yes |
<!-- /provider-matrix -->

Every provider holds a session across turns. A conversation fork copies history
through the selected response into a new task. Both tasks use the same workspace
with its current files. Queued follow-ups stay with the original task
([`fork_through_turn`](../crates/launcher-protocol/src/model.rs#L1546)).

---

## Codex CLI

**Launch** — `codex app-server --stdio`
([driver/codex.rs:164](../crates/launcher-core/src/driver/codex.rs#L164)), plus `-c` config
overrides when Computer Use is on.

**Protocol** — one app-server serves the session over bidirectional JSON-RPC.
The reader distinguishes server requests by method and routes replies to
Launcher's outgoing requests separately. A numeric ID and its string spelling
can be in flight at the same time.

**Handshake**

1. `initialize` (id `0`) with `clientInfo` and `capabilities.experimentalApi`.
2. `initialized`.
3. `skills/extraRoots/set` when Computer Use is on, so Launcher's bundled skill is
   discovered like Codex's own skills rather than injected as instructions.
4. `thread/start` or `thread/resume` (id `1`) with `cwd`, `approvalPolicy`,
   `sandbox`, `approvalsReviewer`, and optional `model` / `serviceTier`.

The reply to id `1` carries `result.thread.id` (→ `Connected` with a
`ProviderResumeCursor::Codex`) and `result.thread.turns[]`, whose ids are
retained because `thread/fork` needs a `lastTurnId`.

**Per turn** — `turn/start` with `threadId`, `input: [{type: "text", …}]`,
`approvalPolicy`, `approvalsReviewer`, `sandboxPolicy`, and optional `model`,
`effort`, `serviceTier`.

**Inbound stream** ([driver/codex.rs:851](../crates/launcher-core/src/driver/codex.rs#L882)):

| Method | Becomes |
| --- | --- |
| `turn/started` | `TurnStarted` (records the turn id) |
| `item/agentMessage/delta` | `TextDelta` |
| `item/reasoning/summaryTextDelta`, `item/reasoning/textDelta` | `ReasoningDelta` |
| `item/started`, `item/completed` | `RichActivity` (command, patch, web search, plan, MCP tool) |
| `turn/completed` | `TurnFinished { success: status == "completed" }` |
| `error`, `mcpServer/startupStatus/updated` (failed) | `Error` |
| `item/commandExecution/requestApproval`, `item/fileChange/requestApproval` | `Permission` using the supported decisions for that request |
| `item/permissions/requestApproval` | A scoped network, filesystem or combined grant |
| `item/tool/requestUserInput` | `UserInputRequested` |
| `mcpServer/elicitation/request` | A supported form or an HTTPS confirmation |
| `serverRequest/resolved` | Withdraw the matching pending request |

The [request handler](../crates/launcher-core/src/driver/codex/requests.rs)
keeps the original JSON-RPC ID and method for the answer. A command decision,
a permission grant and an MCP reply each have their own result shape.
A combined permission request can grant only the requested network or filesystem
subset. Denying a grant yields empty permissions. Unsupported MCP forms and
invalid URLs receive a cancellation. An HTTPS request needs an explicit
completion decision. The shared inputs are unmasked. A request containing
a question marked `isSecret` receives an empty answer map.

**Cancel** — `turn/interrupt {threadId, turnId}`.

**Steer** — `turn/steer` carries the expected turn ID and a client ID.
An observed `userMessage` with both matching IDs confirms delivery. A rejected
RPC can put the message back in the queue. An RPC success without the matching
item leaves delivery unconfirmed when the turn closes.

**Branch** — Launcher sends `thread/fork` with `threadId` and `lastTurnId` to a
[short-lived app-server](../crates/launcher-core/src/codex_session.rs#L144).
It waits for that process to exit before returning the new thread ID so a
new driver can immediately resume the fork.

**Citations** — Codex marks web citations with private-use characters
(`U+E200`/`U+E201`/`U+E202`). They are buffered across deltas and rewritten into
markdown links against the `webSearch` results captured earlier in the turn;
unknown markers are dropped. Private control markers never reach the transcript
([driver/codex.rs:660](../crates/launcher-core/src/driver/codex.rs#L690)).

**Models** — a throwaway app-server, `model/list` paged via `nextCursor`, up to
32 pages ([model_catalog.rs:367](../crates/launcher-core/src/model_catalog.rs#L367)).

**Computer Use** — `-c mcp_servers.launcher_js_repl.command=…` registers Launcher's
QuickJS MCP server, with several `-c` flags disabling Codex's own external
computer-use plugin/MCP/skill so only Launcher's `js` / `js_reset` surface is
visible.

---

## Pi and Oh My Pi

Oh My Pi is a fork of Pi that kept the RPC transport and renamed part of its
surface, so one driver serves both. `PiFlavor`
([pi.rs:39](../crates/launcher-core/src/driver/pi.rs#L39)) carries every divergence,
which is what keeps the two from drifting into near-copies:

| | Pi | Oh My Pi |
| --- | --- | --- |
| Binary | `pi` | `omp` |
| Full-access flag | `--approve` | `--yolo` |
| Update check | skipped by `PI_SKIP_VERSION_CHECK=1` | no env opt-out; gated by a setting, and off the startup path either way |
| Oversized frames | whole | chunked, once `negotiate_protocol {protocolVersion: 2}` is accepted |
| Run settles on | `agent_settled` | `agent_end` |
| Title event / field | `session_info_changed` / `name` | `session_info_update` / `title` |
| Branch commands | `get_fork_messages`, `fork` | `get_branch_messages`, `branch` |
| Whole-session copy | in place | only at launch, so Launcher shells out (see below) |
| Computer Use | Launcher's Pi extension | none — Oh My Pi ships its own `/computer` |
| Catalog probe's context-files flag | `--no-context-files` | `--no-rules` |

Everything below is shared unless noted.

**Launch** — `pi --mode rpc --approve` with `PI_SKIP_VERSION_CHECK=1`;
`omp --mode rpc --yolo`
([pi.rs:246](../crates/launcher-core/src/driver/pi.rs#L246)). Oh My Pi negotiates
protocol v2 first, before `get_state`, so a large first response arrives chunked
rather than shrunk to an error frame. Its opening `ready` frame is what makes
that worth doing — it reports `supportedProtocolVersions: [1, 2]` alongside a
`maxFrameBytes` of 1 MiB and a `maxReassembledFrameBytes` of 64 MiB, so v1 caps
a response at the frame size while v2 reassembles up to 64× that.

Neither `--yolo` nor `--fork` appears in `omp --help`, but both are accepted
(verified against 17.3.8). Do not "fix" them by reading the help text: omp
rejects a genuinely unknown flag outright with `Error: unknown flag`, so the
absence is the help being abridged, not the flag being gone. That same
strictness is why its catalog probe cannot borrow Pi's argument list.

**Protocol** — NDJSON over stdio, but request/response rather than JSON-RPC:
Launcher stamps each request with a string id (`launcher-<n>`) and Pi answers with
`{"type": "response", "id", "success", "data"}`. Everything else on the stream
is an unsolicited event. Requests are issued synchronously by the writer thread
with a 10 s timeout ([pi.rs:800](../crates/launcher-core/src/driver/pi.rs#L800));
events keep flowing on the reader thread meanwhile. The handshake gets 30 s
instead: the agent does not answer at all until it has finished loading its
extensions, resources and — when model networking is on — its model catalog,
which Pi itself budgets 15 s for, so the live-process timeout there would fail
a session that was merely slow to start.

**Lifetime** — long-lived, and unlike Codex it survives Stop: cancelling sends
`abort` over the existing connection. It ends when the runtime is dropped, by
stdin EOF; nothing reaps it afterwards.

**Handshake** — `get_state` → optional `switch_session {sessionPath}` when
resuming → `set_model {provider, modelId}` → `set_thinking_level {level}` →
`get_state`. The final state supplies `/data/sessionId` and `/data/sessionFile`;
both go into the cursor, and resume needs the **file path**, not just the id.

**Per turn** — `{"type": "prompt", "message": …}`.

**Inbound stream** ([pi.rs:1182](../crates/launcher-core/src/driver/pi.rs#L1182)):

| Event | Becomes |
| --- | --- |
| `agent_start`, `turn_start` | `TurnStarted` (once per run) |
| `message_update` → `text_delta` / `thinking_delta` | `TextDelta` / `ReasoningDelta` |
| `message_end` | fallback text/thinking when no delta was streamed |
| `tool_execution_start` / `_update` / `_end` | `RichActivity` |
| `auto_retry_end` | clears or sets the failure flag |
| `agent_settled` (Pi) / `agent_end` (Oh My Pi) | `TurnFinished`, then resets stream state |
| `extension_ui_request` | A confirmation, choice or text question, or a withdrawal of an open dialog |

**Access modes** — Launcher requires Full access for these two transports.
Pi starts with `--approve` and Oh My Pi with `--yolo`. The following dialogs
let an extension ask the user a question. They provide no execution sandbox.

**Extension dialogs** — `confirm` becomes a permission card. `select`, `input`
and `editor` use the question UI. Launcher preserves choice labels, optional
descriptions and text hints. It sends one `extension_ui_response` for the
request ID, carrying `confirmed`, `value` or `cancelled`. The writer sleeps
until the nearest dialog deadline. Expiry or a provider cancellation withdraws
the card, and late replies are discarded. Secret inputs and unsupported HTML
forms are cancelled without exposing them as ordinary text questions.

**Cancel** — pending dialogs are cancelled before `{"type":"abort"}`.

**Steer** — `{"type":"steer","message":…}` requires a positive RPC response.
A negative response rejects the message. A timeout or lost connection leaves
its delivery uncertain.

**Branch** — Pi uses `get_fork_messages` and `fork {entryId}`. Oh My Pi uses
`get_branch_messages` and `branch`. The [driver](../crates/launcher-core/src/driver/pi.rs#L1274)
reads the fork's cursor with `get_state`, calls `switch_session` to return to the
source file and verifies the restored session ID. On failure,
[Launcher](../src/app/runtime.rs) drops the runtime so the next prompt can
resume from the source cursor.

**Copying a whole session** — Pi uses `clone` in the resident process and
then switches back to the source. Oh My Pi copies at launch, so Launcher runs
[`omp --mode rpc --yolo --fork <session file>`](../crates/launcher-core/src/driver/pi.rs#L1383)
in a separate process and reads the new cursor there.

**Models** — a separate `pi --mode rpc --no-session --no-skills
--no-prompt-templates --no-context-files` process answering
`get_available_models` and `get_state`. Extensions stay enabled because they can
register model providers. Ids are `provider/model` slugs and are validated as
such before launch.

Oh My Pi rejects unknown flags outright, so its probe is its own list —
`--no-session --no-skills --no-rules --no-extensions` — and the two describe
thinking differently. Pi maps levels through a per-model `thinkingLevelMap`; Oh
My Pi advertises the levels a model actually honors under `thinking.efforts`.
`off` never appears in that list because it bypasses provider mapping entirely,
yet it is always accepted, so it is added back
([model_catalog.rs](../crates/launcher-core/src/model_catalog.rs)).

**Computer Use** — Pi only: `--extension <launcher pi extension>` and
`--skill <SKILL.md>`, with the REPL and helper paths passed through the
environment. Launcher's bridge is written against Pi's extension API, and Oh My Pi
ships its own `/computer` instead, so the flag is never passed to it.

---

## Claude Code

**Launch** — `claude -p --input-format stream-json --output-format stream-json
--verbose --include-partial-messages --replay-user-messages
--permission-prompt-tool stdio --permission-mode <mode>`
([driver/claude.rs](../crates/launcher-core/src/driver/claude.rs)), plus `--model`, `--effort`,
and `--session-id` or `--resume`.

This is the transport the Claude Agent SDK's `query()` drives; the SDK is a
wrapper around these flags, not a separate capability, and there is no Rust SDK
to use instead. Both `--input-format stream-json` and `--permission-prompt-tool`
were verified against the real binary — **the latter is undocumented and absent
from `claude --help`**, and without it the CLI decides permissions itself and
only reports denials after the fact on `result`.

**Lifetime** — long-lived. One process serves the conversation, with turns fed
as newline-delimited user messages on stdin.

**Per turn** — write `{"type":"user","message":{"role":"user","content":[…]},
"parent_tool_use_id":null}`; the turn ends with a `result` message carrying
`is_error`, `stop_reason`, usage, and `permission_denials`.

**Inbound stream**

| Message | Becomes |
| --- | --- |
| `system` / `init` | the session id |
| `stream_event` → `text_delta`, `thinking_delta` | `TextDelta`, `ReasoningDelta` |
| `assistant` content blocks | `tool_use` → `RichActivity`; text and thinking only as a fallback when no delta of that kind streamed |
| `user` with `tool_result` | completes the matching activity |
| `user` with `isReplay: true` | Confirm a matching steer and suppress duplicate user text |
| `result` | `TurnFinished` |
| `system` status/thinking-token notices, `rate_limit_event` | ignored |

**Approvals** — Claude applies its native `--permission-mode` first. Launcher
shows remaining `can_use_tool` requests even in `acceptEdits` and `auto`.
Only Full access automatically allows a callback. `AskUserQuestion` always
uses the question UI. `control_cancel_request` withdraws the matching request.

**Cancel** — a `control_request` with `subtype: "interrupt"`.

**Steer** — a second user message carries a UUID. The `isReplay` echo
confirms the message when the CLI absorbs it. Older echoes without UUIDs
are matched by text after accounting for the original prompt. The same
`result` settles the turn. A write without a replay remains unconfirmed.

**Model changes** — a `set_model` control request carries the model and
context-window suffix. Launcher waits for a successful `control_response`
with the matching ID. A change to `--effort` or `--permission-mode` requires
a fresh process, including when the model also changed.

**Branch** — When a turn settles, Launcher reads Claude's transcript in
`$CLAUDE_CONFIG_DIR/projects/**/<session>.jsonl` and records the latest message
UUID as the turn's `provider_resume_at`. To fork at a selected response,
[`claude_session::fork_session_at`](../crates/launcher-core/src/claude_session.rs#L41)
copies the active transcript through that message into a new session file.
It assigns fresh UUIDs and remaps the parent chain. Launcher applies the same
ID mapping to the retained turns in the new task.

**Models** — the sessionless SDK `initialize` control response publishes the
same account- and configuration-aware list used by `/model`, including custom
routes resolved through CC Switch. Launcher probes it in the background and caches
the last successful catalog; the curated list is only the startup/failure
fallback ([model_catalog.rs](../crates/launcher-core/src/model_catalog.rs)).

---

## Amp

**Launch** — `amp [threads continue <thread-id>] --execute --stream-json-thinking
--stream-json-input --dangerously-allow-all [--mode M] [--effort E] [--fast]`
([driver/amp.rs](../crates/launcher-core/src/driver/amp.rs)). `--stream-json-thinking` implies
`--stream-json`, which `--stream-json-input` requires.

**Protocol** — newline-delimited JSON in both directions. Amp keeps the process
alive until *both* the assistant is done and stdin closes, which is what makes
one process serve the conversation.

**Lifetime** — long-lived. Turns are written as
`{"type":"user","message":{"role":"user","content":[…]}}`.

**Turn completion is not a `result` message.** Amp emits none; the turn is over
when an `assistant` message carries `stop_reason: "end_turn"`. A `tool_use` stop
reason is mid-turn. This was found by probing — a driver waiting for `result`
hangs forever.

**Inbound stream** — Anthropic-shaped: `system`/`init` carries the thread id;
`assistant` blocks carry text, thinking and `tool_use`; `user` blocks carry
`tool_result`. Redacted thinking is ignored rather than displayed. Text arrives
as whole blocks — Amp has no partial-message deltas.

**Access modes** — Build with Full access only; the driver refuses to start
otherwise. Amp's "models" are agent modes, and the fast service tier is `--fast`.
All three are launch arguments, so changing any of them restarts.

**Approvals** — none. Amp is the one long-lived provider that exposes no
permission request on its stream; its rules live in `amp permissions`, so Launcher
still decides the posture at launch with `--dangerously-allow-all`.

**Cancel** — no stream interrupt exists, so Stop ends the process. The thread
survives on Amp's side and the next prompt resumes it with `threads continue`,
which is why Amp's runtime is not retained after a cancel.

**Steer** — a user message marked `"steer": true` joins the running turn at
its next interruption point. Plain messages wait for a new turn. Amp's
stream provides no distinct consumption acknowledgement, so success records
a completed write. A write or flush failure leaves delivery unconfirmed.

**Branch** — `amp threads export <id>` dumps the thread, Launcher keeps the retained
prefix, `amp threads new` creates an empty thread, and the retained history is
replayed as a length-delimited envelope prepended to the first prompt
(`LAUNCHER_AMP_BRANCH_CONTEXT_V1`). Forking a thread that was itself seeded this way
re-expands the nested envelope first, so branches of branches stay flat
([amp_session.rs](../crates/launcher-core/src/amp_session.rs)).

---

## OpenCode background service

OpenCode 2 is the `opencode` command. Its 2.0 release replaced the
per-workspace `opencode serve` of OpenCode 1 with one background service per
user that serves every workspace, and the CLI, TUI and desktop app all share
it.

**Launch** — usually none. Launcher adopts the service the user's own `opencode`
already started, found through its registration file
(`${XDG_STATE_HOME:-~/.local/state}/opencode/service.json`, opened read-only)
and confirmed with `GET /api/info`, whose `pid` and `version` must match the
registration
([opencode_service.rs](../crates/launcher-core/src/opencode_service.rs)). Only
when none is registered does a session start run `opencode serve --service`,
which yields to a healthy incumbent, and poll the registration for up to 20 s.
An OpenCode 1 binary is refused before that spawn: its `serve` has no service
mode, would never register, and would be left running as an orphan.

**Protocol** — OpenCode's HTTP API, authenticated with HTTP Basic (`opencode`
and the registration's password), plus one server-sent event stream,
`GET /api/event`, that carries every session the service runs — the user's own
terminal sessions included
([opencode_api.rs](../crates/launcher-core/src/opencode_api.rs)). Routes and
payloads were checked against the 2.0.22 OpenAPI document and schema sources.
Launcher demultiplexes the stream by `data.sessionID`: a frame reaches only the
task that owns its session, and `tui.*` remote-control events are dropped.

**Lifetime** — the service is never Launcher's; see
[How the long-lived processes actually die](#how-the-long-lived-processes-actually-die).
A stream that breaks reconnects and repairs each session against the server
rather than reporting the provider gone, and the reader keeps reconnecting —
never starting the service itself — for as long as a task is watching.

**Service restarts** — stopping the service mid-turn suspends the run rather
than ending it: the service keeps the run's claim and resumes it as it boots
again, with no `idle` marker in between, so OpenCode counts one turn. Launcher
does the same. The turn stays open with a "Waiting for the OpenCode service"
row, the stream usually closes before any `shutdown` interruption reaches it,
and after the reconnect a run that is neither active nor followed by a marker
counts as suspended rather than finished; the resumed run then streams into
the same turn. A turn the user stops while the service is down cannot be
interrupted, so its run is interrupted once it resumes instead of appearing as
a turn of its own.

**Handshake** — subscribe first, then `POST /api/session` with a client-minted
`ses_…` id, `location.directory` (the canonical workspace path), the agent
(`build` unless a preset is chosen) and the model, so the session's first event
cannot arrive before Launcher listens for it. A resume reads
`GET /api/session/{id}` instead.

**Per turn** — `POST /api/session/{id}/prompt` with `{text}`, answered with the
inbox entry it became. A registered `/command` goes to
`POST /api/session/{id}/command` with `{name, text}` instead, so the service
expands it itself.

**Steer** — the prompt uses `delivery: "steer"`. If the service queues it,
Launcher tries to promote it with `PATCH /api/session/{id}/inbox/{inboxID}`.
Each inbox ID waits independently for `session.inbox.delivered` or
`session.inbox.cancelled`. Only a definite cancellation or rejection permits
local requeue. A missing entry after reconnect leaves delivery uncertain.
Native slash commands have no inbox ID and acknowledge with HTTP 204.

**Inbound stream**:

| Event | Becomes |
| --- | --- |
| `session.execution.started` | `TurnStarted` |
| `session.text.delta`, `session.reasoning.delta` | `TextDelta`, `ReasoningDelta`; text and reasoning share one ordinal namespace per assistant message |
| `session.tool.input.started` through `session.tool.success` / `session.tool.failed` | `RichActivity`, opened while the arguments stream and kept through `session.tool.progress` |
| `session.step.ended` | `UsageUpdated` from that request's tokens, against `/api/model`'s context window |
| `session.execution.succeeded` / `failed` / `interrupted` | `TurnFinished` — the only settle point, since the service never publishes `session.idle`; a `shutdown` interruption suspends the turn instead |
| `permission.asked` | `Permission` |
| `form.created` | `UserInputRequested`, one question per form field |
| `session.shell.started` / `ended` | `BackgroundWork` |
| `session.compaction.*`, `session.retry.scheduled`, a retrying `session.status` | one upserted activity row each |
| `session.deleted` | `Error`, then `ProcessExited` |

**Approvals** — `POST /api/session/{id}/permission/{requestID}/reply` with
`{decision: "once" | "reject"}`. `always` never goes on the wire: it would
write a rule into `/api/permission/saved`, a global store shared with the
user's own OpenCode, so a durable choice stays in the driver and every reply is
one-shot. Auto-accept edits matches only `edit`, `write` and `patch`. Auto
leaves remaining requests for review. Full access replies with `once`. External permission
replies and form cancellations clear the matching request, including those
owned by a child session.

**Forms** — `POST /api/session/{id}/form/{formID}/reply` with an answer keyed
by each field's own `key`.

**Cancel** — `POST /api/session/{id}/interrupt`.

**Branch** — Launcher sends `POST /api/session/{id}/fork` with `before` set to
the user message that opens the first excluded turn. Omitting `before` copies
the whole history. A steer creates another `user` message in the same turn,
so forks and transcript imports use the service's `idle` markers to identify
turn boundaries. For OpenCode 1 history without markers, a message joins the
running turn when the preceding step handed control back to tools or had yet
to complete when the message was written
([opencode_session.rs](../crates/launcher-core/src/opencode_session.rs)).

**OpenCode 1 history** — OpenCode 2's first start imports OpenCode 1 sessions
into the same database under their original ids, in the background. A cursor
written for OpenCode 1 therefore resumes as it is: when its session is still
missing while `GET /api/experimental/migration/v1` reports `running`, the
resume waits up to 60 s for the import to reach it rather than starting an
empty session under its id.

**Cold paths** — the Resume picker, transcript import
(`GET /api/experimental/session/{id}/export`), cold forks and the model and
agent catalogs attach to a running service but never start one, so with no
service running the model picker keeps its cached catalog.

**Computer Use** — a runtime-only MCP registration per workspace and a session
instruction entry; see [computer-use.md](computer-use.md).

---

## DeepSeek Harness

The [driver](../crates/launcher-core/src/driver/deepseek.rs) uses a pooled
`dsh web` server, typed HTTP requests and an ordered downlink. It subscribes
before `session.create` and verifies that the returned session ID matches the
requested one. Configuration reads the current permission projection from a
single small history page. Restoring turn boundaries still reads the paged
history after configuration.

**Controls** — `session.selectModel` carries the model and optional effort.
The native boundary is `workspace-write` outside Full access and
`danger-full-access` in Full access. Separately, Launcher answers only
`edit` and `write` in Auto-accept edits. A patch can also move or delete files
and requires review. Native approvals use `allowed-once` or `rejected`.
Questions preserve the distinction between selected options and custom text.
The downlink can withdraw a question or approval for its owning session.

**Turns** — `session.prompt` uses `queue` or `steer`. An explicit negative
RPC result rejects a steer. A missing or malformed response leaves delivery
unconfirmed. `session.cancel` interrupts a turn. `session.fork` uses the
retained turn sequence as the branch boundary.

---

## Agent Client Protocol

**Launch** — `agy acp [--dangerously-skip-permissions]`, `cursor-agent acp`,
`fx acp`, `grok agent [--reasoning-effort E] stdio` or `kimi acp`.
The [ACP driver](../crates/launcher-core/src/driver/acp.rs) uses the Rust SDK
for JSON-RPC framing, request IDs and process lifetime.

**Handshake** — `initialize` advertises subagent support. Cursor also receives
the `_meta.parameterizedModelPicker` opt-in. The client leaves `fs` and
`terminal` disabled because the agents run their own file and shell tools.

For a saved ID Launcher tries `session/resume` when advertised, then
`session/load` with replay suppressed if available. If neither succeeds,
the driver reports an error and exits. The old cursor remains intact and the
pending prompt stays unsent. Only a new task or an explicitly seeded branch
uses `session/new`. A required `session/set_mode` must succeed before
`Connected` or any queued prompt.

Cursor's picker opt-in makes `session/new`, `session/load`, and
`session/resume` return provider-owned `configOptions`. Model discovery uses
the same opt-in: Launcher calls `cursor/list_available_models` after `initialize`
and maps each model's config options onto the ordinary reasoning-effort,
service-tier (`fast`), and context-window pickers. The CLI's flat aliases
(`cursor-grok-4.6-xhigh-fast`) still resolve to the advertised base value,
then Launcher applies `thought_level`/`effort`, `thinking`, `fast`, and `context`
from the session's traits (or from that alias suffix). If an older Cursor
agent advertises no model option, Launcher retains the legacy `session/set_model`
request, and if ACP discovery is empty it falls back to parsing
`cursor-agent models`.

Fx also returns provider-owned config options, but its first model-category
option selects an account provider while the option whose id is `model` selects
the model. AI Gateway IDs such as `openai/gpt-5.6-luna-fast` are absent until
Launcher first selects Fx's `gateway` provider option and reads the refreshed model
option from that response. Launcher then targets the exact `model` id with
`session/set_config_option`; falling back to the older `session/set_model`
extension would not change Fx's model.

**Per turn** — `session/prompt`, whose response stays open until the turn ends.
It is tracked apart from the blocking request table precisely so the writer stays
free to send a cancel while it is outstanding; its reply is what emits
`TurnFinished`, keyed off `stopReason`.

**When `stopReason` lies.** Kimi Code answers a turn its model provider
rejected — an inactive plan, a spent quota — with a clean `end_turn` carrying no
content at all: no error, no JSON-RPC failure, nothing on stderr. Trusting the
protocol there shows the user an empty answer reported as a success, with no
cause to act on. The cause is recoverable, just not from the wire: Kimi appends
a `turn.ended` record with the real message to its own per-session log at
`<KIMI_CODE_HOME>/sessions/<workspace>/<session>/agents/main/wire.jsonl`.

[kimi_session.rs](../crates/launcher-core/src/kimi_session.rs) reads it, and
`finish_prompt` lets a recovered failure override the protocol's verdict —
emitting `Error` with the provider's own wording and settling the turn
unsuccessfully. Three details make it safe:

- **It is scoped to a turn that produced nothing.** `AcpStreamState` tracks
  whether any message, thought, tool call, or plan arrived. A turn that streamed
  anything is settled by `stopReason` alone and does no I/O.
- **It waits.** The record lands *after* the ACP response — roughly 50ms in
  practice — so an immediate read finds nothing. The lookup polls, bounded at
  one second, and gives up quietly.
- **It ignores earlier turns.** The log's byte length is captured before the
  prompt is sent, and only what is appended past that offset is scanned, so a
  previous turn's failure can never be reported as this one's.

All of it runs on the driver thread, never a frame. The invariant it protects is
covered by `kimi_never_reports_an_empty_turn_as_a_success`, which passes whether
or not the account can currently serve a request.

**Inbound stream** — `session/update` notifications:

| `sessionUpdate` | Becomes |
| --- | --- |
| `agent_message_chunk` | `TextDelta` |
| `agent_thought_chunk` | `ReasoningDelta` |
| `tool_call`, `tool_call_update` | `RichActivity`, correlated by `toolCallId` |
| `plan` | a plan activity |
| `usage_update` | `UsageUpdated` — the context gauge, not transcript content |
| `available_commands_update` | `AvailableCommands` — the composer's slash-command list |
| `session_info_update` | `AutoTitleUpdated` when it carries a `title` |
| `user_message_chunk` | ignored — Launcher's own prompt echoed back |

Everything outside `session/update` on that channel is agent-private control
traffic (Grok emits a stream of `_x.ai/*` notifications) and never reaches the
transcript.

Fx emits its context-limit and skill-discovery diagnostics as ordinary
`agent_message_chunk` updates before the model starts. Their reserved
`[context]` and `skill discovery warning:` prefixes are provider notices rather
than assistant content, so Launcher filters that prelude from the transcript.

**Approvals** — `session/request_permission` supplies the allowed options.
Launcher shows the agent's explanation from `toolCall.content` when available.
Automatic grants require an explicit `allow_once` option. If only persistent
grants or denial options exist, the user decides. A request with no options
receives a cancellation. An automatic answer never installs a persistent rule.

**Why the client advertises no `fs` or `terminal` capability.** Those declare
services *Launcher offers the agent*, not permissions the agent needs. `fs` exists so
an editor can serve unsaved buffer contents in place of what is on disk, and
`terminal` lets the agent run commands through the client's own terminal. Launcher
provides neither, so the agent uses its own read and shell tools and reaches the
filesystem exactly as before — verified against `cursor-agent acp` with both
declined: it read a file, ran a shell command, and ended the turn normally.
Advertising a capability Launcher cannot service is the harmful choice, because the
agent would call `fs/read_text_file` and wait forever for a reply.

**Access modes** — Fx selects `ask` for Supervised and Auto-accept edits,
and `code` for Auto and Full access. Antigravity uses its native modes and
forwards any remaining questions to the user outside Full access. Hosts
without a terminal sandbox may omit `auto`. Launcher selects `accept-edits`
and reports the requested and effective modes via `AccessModeAdjusted`.
A rejected mode transition or an incompatible advertised mode stops startup.
Kimi retains its native execution mode. Legacy sessions in `plan` return to
an advertised `agent` or `default` mode.

**Model and reasoning effort** — legacy model selection uses `session/set_model`.
Kimi's effort option is `thinking`. Antigravity exposes `thought_level`.
A legacy agent can start without its optional effort extension, but a failed
live request cannot acknowledge a setting change. Grok carries effort as
`_meta.reasoningEffort` and as `--reasoning-effort` on launch.

Cursor's parameterized picker exposes effort, fast
mode, thinking, and context as per-model `configOptions` rather than a single
well-known id. Discovery reads those options from `cursor/list_available_models`;
the live session applies them with `session/set_config_option` after selecting
the base model. Fast is Launcher's service-tier control (`fast` vs Standard).
Thinking is not a separate picker: it turns on when a non-`none` effort is
applied, because that is what reveals the thought-level option.

Grok's catalog comes from the plain-text `grok models` listing, which reports
ids but no effort metadata. The hardcoded menu therefore covers only the exact
built-ins (`grok-4.5` stops at high, `grok-4.6` offers xhigh): the listing also
includes custom models from the user's config, whose effort support the id
alone cannot establish, so they are offered without an effort menu. Discovery
is authoritative — a stale fallback would name a model the CLI rejects.

Kimi's catalog comes from `kimi provider list --json`, which covers both the
managed plan and any registry the user imported with `kimi provider add`. Only
the K3 family reports `supportEfforts`; the rest expose a single always-on
thinking state, which is not a user choice and so is not offered as one. The
JSON omits the configured default, so the plain-text listing supplies that one
field — hence two probes
([model_catalog.rs](../crates/launcher-core/src/model_catalog.rs)).

**Cancel** — `session/cancel`, a notification; the open `session/prompt` reports
the cancellation.

**Steer** — Cursor, Grok and Antigravity send a second `session/prompt`.
Each request settles independently. Launcher retains the original prompt's
result until the outstanding requests finish. If A succeeds and B reports
`busy`, B returns to the queue and A succeeds in either response order.
An ambiguous failure leaves B unconfirmed. Grok's prompt-complete extension
and its standard SDK response share a single acknowledgement.

Fx and Kimi keep follow-ups in Launcher's queue. A busy Kimi agent can
explicitly refuse an overlapping request with `turn.agent_busy`.

**Branch** — Grok forks through its own ACP server and truncates the new
session on disk ([grok_session.rs](../crates/launcher-core/src/grok_session.rs)).
Cursor and Antigravity seed a fresh session from the retained visible history.
The shared history encoder used by those providers and Amp limits serialized
context to 48 KiB, marks omissions and asks the agent to check current files
([cursor_session.rs](../crates/launcher-core/src/cursor_session.rs),
[runtime.rs](../src/app/runtime.rs)).

**Kimi Code and Fx** — Kimi's `session/fork` takes only `{sessionId, cwd}`
and copies the whole conversation. Fx also lacks a way to fork at a specific
turn. `ProviderKind::supports_conversation_fork` returns false for both,
so the UI hides this action.

**Computer Use** — Grok's isolated `GROK_HOME` and `--rules` setup is transport
independent, so the ACP session reuses the same builder the headless driver used.

**What moving to ACP gained.** Grok's Supervised mode no longer means "deny"
(`--permission-mode dontAsk` existed because the one-shot stream had no response
channel), Cursor's no longer means `--force`, and **Cursor streams reasoning**,
which its `--print` transport did not emit at all.

---

## Access modes across providers

[ProviderKind::access_modes](../crates/launcher-protocol/src/model.rs) determines
which options the user can choose. The native execution boundary and the
client's decision to answer a permission request are separate controls.

| Provider | Supervised | Auto-accept edits | Auto | Full access |
| --- | --- | --- | --- | --- |
| Codex | `untrusted`, read-only, user | `on-request`, workspace-write, user | `on-request`, workspace-write, `auto_review` | `never`, danger-full-access |
| Claude | `default` | `acceptEdits` | `auto` | `bypassPermissions` |
| Antigravity | `default` | `accept-edits` | `auto` if available, else `accept-edits` with notice | Skip-permissions launch flag |
| Cursor, Grok, Kimi | Ask | Grant typed edits once | Review remaining requests | Grant once |
| Fx | `ask` | `ask` plus typed edits once | `code`, review remaining requests | `code`, grant once |
| OpenCode | Ask | Grant edit, write and patch once | Review remaining requests | Answer once |
| DeepSeek Harness | Ask | Grant edit and write once | Review remaining requests | Danger-full-access, grant once |
| Amp, Pi, Oh My Pi | Unavailable | Unavailable | Unavailable | Required |

Claude and Antigravity send remaining approvals to the user outside Full
access. ACP always requires a one-time grant option for automatic approval.
The extension dialog controls in Pi and Oh My Pi remain interactive in Full
access.

## Resume cursors

`ProviderResumeCursor` ([model.rs](../crates/launcher-protocol/src/model.rs)) is
persisted with the session and is what makes a Launcher task outlive its process:

| Provider | Cursor fields | Why |
| --- | --- | --- |
| Codex | `thread_id` | `thread/resume` |
| Pi | `session_id`, `session_file` | `switch_session` needs the path |
| Oh My Pi | `session_id`, `session_file` | same, plus `--fork <file>` for a whole-session copy |
| DeepSeek Harness | `session_id` | `session.create` validates the requested ID before attaching |
| Claude | `session_id`, `resume_at` | `resume_at` is the transcript message uuid used for forking |
| Amp | `thread_id`, `fork_context` | `fork_context` is the seeded history for a branch |
| Antigravity | `session_id`, `fork_context` | `session/resume` and a seeded history for a branch |
| Cursor | `session_id`, `fork_context` | id is empty until a seeded branch streams one |
| Fx | `session_id` | `session/resume` only |
| OpenCode | `session_id`, `directory` | `GET /api/session/{id}` / service fork; `directory` is the workspace string the service stored |
| Grok | `session_id` | ACP resume and native fork |
| Kimi Code | `session_id` | `session/resume`; no fork, see above |

A cursor from the wrong provider is rejected at driver start rather than
silently ignored.

## Compared with T3 Code and Orca

[T3 Code's built-in registry](https://github.com/pingdotgg/t3code/blob/e930a81828ef7b1d8236a63229a8b826b20bb3ed/apps/server/src/provider/builtInDrivers.ts#L31-L64)
lists ten entries at this revision, including Pi and an ACP registry driver.
The [Cursor client](https://github.com/pingdotgg/t3code/blob/e930a81828ef7b1d8236a63229a8b826b20bb3ed/packages/provider-cursor/src/client.ts#L6-L19)
uses the Grok Build label. [Orca's ACP registry](https://github.com/stablyai/orca/blob/805903bf2e86c610e368ce4be13e86ce10da6c33/src/main/acp/launch/acp-launch-registry.ts#L205-L228)
also distinguishes launch configurations. These registries count different
units. Compare behavior using the same operation and failure case.

| Workflow | Reference implementation | Launcher behavior |
| --- | --- | --- |
| Claude approval | [T3 Claude adapter](https://github.com/pingdotgg/t3code/blob/e930a81828ef7b1d8236a63229a8b826b20bb3ed/apps/server/src/orchestration-v2/Adapters/ClaudeAdapter.ts#L4108) | Keep the Rust stream-json transport. Let the user review callbacks after native policy checks. |
| Kimi busy response | [Orca Kimi dialect](https://github.com/stablyai/orca/blob/805903bf2e86c610e368ce4be13e86ce10da6c33/src/main/acp/acp-dialects/kimi-dialect.ts) | Queue Kimi follow-ups. For steerable ACP agents, associate rejection with the specific prompt. |
| Pi dialogs | [T3 Pi adapter](https://github.com/pingdotgg/t3code/blob/e930a81828ef7b1d8236a63229a8b826b20bb3ed/packages/provider-pi/src/server/adapter.ts#L2085-L2136) | Reuse approval and question controls. Track the dialog ID through cancellation, expiry and reply. |
| History size | [Orca context budget](https://github.com/stablyai/orca/blob/805903bf2e86c610e368ce4be13e86ce10da6c33/src/shared/agent-session/requests/agent-session-context-budget.ts) | Cap serialized branch history in bytes and mark omissions. |

## Adding a provider

1. Add the variant to `ProviderKind`
   ([model.rs](../crates/launcher-protocol/src/model.rs)) with `id`,
   `display_name`, `short_name`, `command`, and the capability predicates. The
   compiler's non-exhaustive-match errors are the reliable to-do list for
   everything that follows.
2. Add a `ProviderResumeCursor` variant carrying whatever resume actually needs
   (an id is often not enough — see Pi's session file and Claude's message uuid).
3. Pick a transport, and look hard before settling for the one-shot path. Ask
   whether the CLI speaks ACP (`acp` / `agent stdio` — [driver/acp.rs](../crates/launcher-core/src/driver/acp.rs)
   already covers it), serves an HTTP API or has a persistent RPC mode.
   Route the choice in `driver::start_local`.
4. Map its stream onto `DriverEvent` and its tools onto `ActivityKind`. **Read
   the payloads off a live provider** — every driver here was written from a
   probe transcript or an OpenAPI document, and the two bugs that reached code
   anyway (a dead event subscription, a discarded permission reason) were both
   caught by running a real turn rather than by unit tests. Preserve ordering,
   and never leak private control markers into the transcript. If the transport
   accepts user messages mid-turn, probe *which* behavior it has before wiring
   `supports_steer`: inject an instruction while a slow tool runs and count the
   turn completions. Claude folds a plain message into the running turn;
   OpenCode joins it to the running execution when the prompt says
   `delivery: "steer"`; Amp queues it unless it carries the CLI's `"steer": true`
   attribute. For ACP, test both response orders, including a busy rejection,
   before enabling a second `session/prompt`.
5. Map the access modes. If the transport can ask the user, route
   Supervised to a `Permission` event. Expose only modes the transport can
   enforce. Reject unsupported settings without silently granting more access.
6. Add an `#[ignore]`d integration test that drives the real provider through the
   driver, as `acp.rs` and `opencode.rs` do. It is the only check that catches a
   transport wired to nothing.
7. Check whether the provider can fork through a selected response. Use a
   native fork when available or seed a fresh session with the retained
   history. If neither is possible, return false from
   `ProviderKind::supports_conversation_fork` so the UI hides this action.
8. **Do not trust a clean stop reason.** Probe what the provider does when the
   turn cannot run at all: an expired plan, a spent quota, a rejected key. Kimi
   reports `end_turn` with no content and no error, and the real message is only
   in its own session log — a client that believes the protocol shows an empty
   answer and calls it a success. Where the cause is recoverable, recover it;
   where it is not, at least do not report success for a turn that produced
   nothing.
9. Wire model discovery in `model_catalog.rs`, plus a fallback list for when the
   binary is missing or the command fails. Some transports hand you a better
   catalog than the CLI's `models` output — Cursor and Grok both return one in
   their ACP handshake.
