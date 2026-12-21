# Provider integrations

How Launcher talks to each coding agent: the process it launches, the wire protocol
it speaks, how long that process lives, and what has to be emulated because the
CLI does not offer it.

How each of them names a session — which are read from the provider, which are
polled off disk, and the one Launcher generates itself — is in
[titles.md](titles.md).

Every provider is reached through the same driver abstraction in
[driver/mod.rs](../crates/launcher-core/src/driver/mod.rs). There are seven
transport implementations behind twelve providers, and **every one of them holds a
session that spans the whole conversation**:

| Transport | File | Providers |
| --- | --- | --- |
| Codex app-server (JSON-RPC over stdio) | [driver/codex.rs](../crates/launcher-core/src/driver/codex.rs) | Codex CLI |
| Agent Client Protocol (JSON-RPC over stdio) | [driver/acp.rs](../crates/launcher-core/src/driver/acp.rs) | Antigravity (`agy`), Cursor CLI, Fx, Grok Build, Kimi Code |
| OpenCode background service (HTTP + server-sent events) | [driver/opencode.rs](../crates/launcher-core/src/driver/opencode.rs) | OpenCode |
| Pi RPC mode (NDJSON request/response over stdio) | [driver/pi.rs](../crates/launcher-core/src/driver/pi.rs) | Pi, Oh My Pi |
| Claude streaming-input session (NDJSON over stdio) | [driver/claude.rs](../crates/launcher-core/src/driver/claude.rs) | Claude Code |
| Amp streaming-JSON session (NDJSON over stdio) | [driver/amp.rs](../crates/launcher-core/src/driver/amp.rs) | Amp |
| Harness client API (typed HTTP + downlink streams) | [driver/deepseek.rs](../crates/launcher-core/src/driver/deepseek.rs) | DeepSeek Harness |

DeepSeek Harness has no dedicated section below yet; its driver's module
comment is the current reference.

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

Open **Subagent history** in the desktop session information menu or the
web right panel. On mobile, open **Subagents** and choose **History**.
The history view works without a running provider. It offers no controls
for old tasks. A child whose last status was live when its runtime ended
appears as lost until the provider reports a new run.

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

`driver::start(provider, DriverStartOptions, Sender<DriverEvent>)` returns a
`DriverHandle`. The UI never touches a process: it sends commands through
`DriverControl` and receives `DriverEvent`s on a `crossbeam` channel that the
frame loop drains.

Inputs ([driver/mod.rs:67](../crates/launcher-core/src/driver/mod.rs#L79)):

```rust
pub struct DriverStartOptions {
    binary, cwd, mode,
    model, reasoning_effort, service_tier,
    computer_use_enabled, provider_cursor,
}
```

Outputs ([model.rs:973](../crates/launcher-core/src/model.rs)): `Connected`,
`AvailableCommands`, `TurnStarted`, `TextDelta`, `ReasoningDelta`, `Activity`,
`RichActivity`, `Permission`, `ComputerUseUpdated`, `SteerAccepted`,
`SteerRejected`, `TurnFinished`, `Error`, `ProcessExited`.

A transport that can inject a user message into the *running* turn advertises
it through `DriverControl::supports_steer` and delivers it with `steer`; the
outcome comes back asynchronously as `SteerAccepted` or `SteerRejected`. When
steering is unsupported, refused, or the session is still connecting, the app
falls back to its own follow-up queue — the message stays visible above the
composer and starts a fresh turn once the current one settles.

Every driver normalizes its tool events into one `ActivityItem`
(`Reasoning | Command | FileChange | Search | Plan | Tool`) via
[driver/activity.rs](../crates/launcher-core/src/driver/activity.rs), so the transcript renders
provider-agnostic rows. Tool titles prefer a `title` argument when the tool
supplies one, then fall back to the command, the query, or a de-camel-cased
tool name.

### Runtime lifetime in the app

A driver is created lazily per session by `ensure_driver`
([src/app/runtime.rs:927](../src/app/runtime.rs#L1016)) and stored in
`Launcher::runtimes` keyed by session id. Runtimes are per session, not per view:
switching sessions in the sidebar does not touch them, so a background session
keeps streaming into its transcript.

A runtime — and with it that session's provider process — is dropped when:

| Trigger | Where |
| --- | --- |
| The user stops a turn, **Codex and Amp only** | [src/app/sessions.rs:3](../src/app/sessions.rs#L3) |
| The provider changes, or an option changes that the transport cannot apply in session | `apply_session_options`, [src/app/runtime.rs](../src/app/runtime.rs) |
| The session is deleted | [src/app/sessions.rs:178](../src/app/sessions.rs#L178) |
| A Pi or Oh My Pi fork fails to restore the original session | [src/app/runtime.rs](../src/app/runtime.rs) |
| The driver reports `ProcessExited` (the handler returns `false`, so the runtime is not reinserted) | [src/app/streaming.rs:352](../src/app/streaming.rs#L352) |
| Nobody has touched the session for 30 minutes | `reap_idle_sessions`, [src/app/runtime.rs](../src/app/runtime.rs) |
| Launcher quits | `cx.quit()` |

Stop drops the runtime for Codex, whose app-server owns the Computer Use process
tree, and for Amp, which offers no interrupt on its stream — for both, stopping
means ending the process, and the next prompt resumes the native thread
(`thread/resume`, `threads continue`). Every other provider has a protocol
interrupt and keeps its runtime (`retain_runtime_after_cancel`).

Option changes go through `DriverControl::apply_options`, which returns whether
the transport absorbed the change or wants to be restarted:

| Change | Codex | Pi | ACP | OpenCode | Claude | Amp |
| --- | --- | --- | --- | --- | --- | --- |
| Model, reasoning effort, service tier | in session — they ride on every `turn/start` | in session — `set_model`, `set_thinking_level` | in session — `session/set_model`, Cursor's parameterized `configOptions`, or Fx's advertised `model` option | in session — `POST /api/session/{id}/model`, with effort as the model's variant | in session — a `set_model` control request | restart — all three are launch arguments |
| Access mode | restart | restart | restart | in session — the mode only decides who answers a permission request, which is the driver's own state | restart | restart |
| Provider | restart | restart | restart | restart | restart | restart |

The permission policy is deliberately excluded even for Codex, which does carry
`approvalPolicy` and `sandboxPolicy` on every `turn/start`: loosening or
tightening what an already-running agent may touch deserves a fresh thread.
OpenCode is the exception because nothing about the mode reaches the provider:
its agent's own rules still decide what to ask, and Launcher only decides whether
to ask the user or answer `once` itself. T3
Code draws the line in the same place — it restarts on `runtimeModeChanged` and
keeps the session only for a model change the adapter declares it can switch.

The idle sweep runs at most every 5 minutes off the existing frame tick and skips
any session with an active turn, so a slow tool call or an unanswered approval is
never reaped out from under the user.

Note what is *not* on the teardown list: finishing a turn. `TurnFinished` leaves
the long-lived processes resident and idle, which is the point of them — until
the idle sweep decides otherwise.

### How the long-lived processes actually die

Two shapes, depending on the transport.

**The stdio drivers — Codex, Pi, Claude, Amp, and the ACP agents — are never
signalled** (except when Stop ends Amp outright).
Termination is by **closing stdin**:

1. The driver is dropped, which sends `CommandMessage::Shutdown` (and drops the
   command `Sender`, so a missed send has the same effect).
2. The writer thread breaks out of its loop and returns, dropping the
   `ChildStdin` it owns.
3. The provider sees EOF on stdin and exits.
4. Its stdout closes, ending the reader thread, and `ProcessExited` is emitted.

So the process is asked to leave by having its input closed, and a provider that
ignored stdin EOF would linger. On quit the same thing happens for free:
`cx.quit()` may not run `Drop`, but the OS closes the descriptors, which is the
identical signal.

Each of these drivers moves its `Child` into a dedicated thread that blocks on
`wait()`, so the process is reaped and a non-zero exit status becomes an `Error`
when stderr has not already explained itself. Rust's `Child::drop` neither kills
nor reaps, so a driver that skipped that thread would leave a zombie for the life
of the app — which Pi did until it was given one.

**OpenCode is different again**: Launcher does not own the process at all. Its
background service belongs to the user and outlives every Launcher task, so
dropping a runtime only unsubscribes that session from the shared event stream
([opencode_service.rs](../crates/launcher-core/src/opencode_service.rs)). Launcher never
signals the service, never calls its stop route, and never writes its
registration file.

The other explicit kills are narrow and deliberate: Amp's process when the user
stops a turn, and the short-lived server that backs a Grok fork.

## At a glance

| | Codex CLI | Pi | Oh My Pi | Claude Code | Amp | Antigravity | Cursor CLI | Fx | OpenCode | Grok Build | Kimi Code |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| Binary | `codex` | `pi` | `omp` | `claude` | `amp` | `agy` | `cursor-agent` | `fx` | `opencode` | `grok` | `kimi` |
| Wire protocol | JSON-RPC over stdio | NDJSON RPC over stdio | NDJSON RPC over stdio | stream-json over stdio | stream-json over stdio | ACP over stdio | ACP over stdio | ACP over stdio | HTTP + SSE | ACP over stdio | ACP over stdio |
| Process spans the whole session | yes | yes | yes | yes | yes | yes | yes | yes | yes | yes | yes |
| Process spawned per turn | no | no | no | no | no | no | no | no | no | no | no |
| Bidirectional | yes | yes | yes | yes | yes | yes | yes | yes | yes | yes | yes |
| Reasoning stream | yes | yes | yes | yes | yes | yes | yes | yes | yes | yes | yes |
| Interactive approvals | yes | no | no (has them; Launcher runs `--yolo`) | yes | no | yes | yes | yes | yes | yes | yes |
| Mid-turn steering | yes | yes | yes | yes | yes | yes | yes | **no** | yes | yes | yes (transport) |
| Model discovery | yes | yes | yes | no (fixed) | no (modes) | yes | yes | yes | yes | yes | yes |
| Computer Use | yes | yes | no (ships its own) | no | no | no | no | no | yes | yes | no |
| Restricted to Full access | no | yes | yes | no | yes | no | no | no | no | no | no |
| Fork from a response | yes | yes | yes | yes | yes | yes | yes | **no** | yes | yes | **no** |

Kimi Code's steering is the transport's, not a probed policy: the ACP driver
sends the second `session/prompt` for every agent it drives, but Kimi's
superseded-prompt behaviour has not been observed against a live turn the way
Cursor's and Grok's were.

Every provider holds a session across turns. A conversation fork copies history
through the selected response into a new task. Both tasks use the same workspace
with its current files. Queued follow-ups stay with the original task
([`fork_through_turn`](../crates/launcher-protocol/src/model.rs#L1546)).

---

## Codex CLI

**Launch** — `codex app-server --stdio`
([driver/codex.rs:164](../crates/launcher-core/src/driver/codex.rs#L164)), plus `-c` config
overrides when Computer Use is on.

**Protocol** — newline-delimited JSON-RPC over stdio, genuinely bidirectional:
Codex can send Launcher requests (approvals) and Launcher answers them by id. Three
threads: writer (owns stdin and the command queue), reader (parses stdout),
stderr collector; a fourth waits on the process and emits `ProcessExited`.

**Lifetime** — long-lived: one app-server serves the whole session, staying
resident and idle between turns. It ends when the runtime is dropped — pressing
Stop, changing a launch option, deleting the session, or quitting — by closing
its stdin, never by a signal. See
[Runtime lifetime in the app](#runtime-lifetime-in-the-app).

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
| `*requestApproval*` (a request, has an `id`) | `Permission` |

**Approvals** — Codex is the only provider with a real approval channel. The
request becomes a `Permission` event with `accept` / `acceptForSession` /
`decline`, and the answer is written back as a JSON-RPC *response*:
`{"id": <original>, "result": {"decision": …}}`. Because JSON-RPC ids are
per-peer, the reader only treats method-less messages as replies to Launcher's own
requests ([driver/codex.rs:779](../crates/launcher-core/src/driver/codex.rs#L809)).

**Cancel** — `turn/interrupt {threadId, turnId}`.

**Steer** — `turn/steer {threadId, expectedTurnId, input}`. The RPC response
resolves the pending steer to `SteerAccepted`, or to `SteerRejected` with the
CLI's reason when the expected turn no longer matches — the server-side check
that makes Codex the one provider whose steer cannot race a settling turn.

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
| `extension_ui_request` | auto-cancelled — Launcher has no UI for extension prompts |

**Access modes** — Full access only, enforced at driver start rather than
degraded silently: any other selection fails with "currently supports Full
access only" ([pi.rs:209](../crates/launcher-core/src/driver/pi.rs#L209)).
Pi has no permission system at all, so `--approve` is the whole story. Oh My Pi
*does* have one, which Launcher's `--yolo` then bypasses — the restriction is Launcher's
here, not the CLI's, and lifting it is a matter of wiring Oh My Pi's permission
requests to a `Permission` event.

**Cancel** — `{"type": "abort"}`.

**Steer** — `{"type": "steer", "message": …}`; the request acknowledgment
resolves to `SteerAccepted` or `SteerRejected`.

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
| `user` with `isReplay: true` | ignored — Launcher's own prompt echoed by `--replay-user-messages` |
| `result` | `TurnFinished` |
| `system` status/thinking-token notices, `rate_limit_event` | ignored |

**Approvals** — `control_request` / `subtype: "can_use_tool"` carries the tool
name, input, `tool_use_id`, the `blocked_path` that tripped the check, and
`permission_suggestions`. Launcher answers with a `control_response` whose result is
`{"behavior":"allow"}` or `{"behavior":"deny","message":…}`. Outside Supervised it
answers allow itself.

**Cancel** — a `control_request` with `subtype: "interrupt"`.

**Steer** — the same user-message write as a prompt, sent while a turn is
running and without arming a new turn. The CLI holds the message and folds it
into the running turn at its next model call — one `result` still settles the
whole exchange, and the `isReplay` echo arrives at the moment of absorption
rather than at write time. Verified against the real CLI by injecting an
instruction while a Bash `sleep` ran: the same turn's reply honored it. Amp
was probed the same way and behaves differently — see its section.

**Model changes** — a `control_request` with `subtype: "set_model"`, so switching
models keeps the session. The permission posture is a launch flag and still
restarts.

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

**Steer** — the user message with a documented top-level `"steer": true`
attribute. A plain mid-turn message is held until the current turn's
`end_turn` and then runs as a turn of its own; the attribute marks it for
handling at the next interruption point instead, so the running turn absorbs
it and one `end_turn` settles everything. Both behaviors probed against the
real CLI — the plain-message probe is why an unmarked write must never be
used as a steer.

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

**Steer** — the same prompt with `delivery: "steer"`; an entry the service
queued anyway is promoted with `PATCH /api/session/{id}/inbox/{inboxID}`. The
steered message joins the running execution, so its one outcome still settles
the turn, and a `session.inbox.cancelled` for it falls back to the app's own
follow-up queue.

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
one-shot. The auto modes answer `once`.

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

## Agent Client Protocol

**Launch** — `agy acp [--dangerously-skip-permissions]`, `cursor-agent acp`, `fx acp`, `grok agent [--reasoning-effort E] stdio`, `kimi acp`
([driver/acp.rs](../crates/launcher-core/src/driver/acp.rs)).

**Protocol** — newline-delimited JSON-RPC over stdio, bidirectional. One agent
process serves the whole conversation, streams `session/update` notifications,
and asks the client for tool permission with a real request it expects an answer
to. Alongside Codex's app-server, this is the only transport where Launcher's
Supervised mode means what it says.

**Lifetime** — long-lived, like Codex and Pi. Cursor and Grok previously spawned
a process per turn; Fx and Kimi Code arrived on this transport directly.

**Handshake** — `initialize` (advertising **no** `fs` or `terminal` client
capability, since Launcher does not proxy the agent's file or terminal access — an
advertised capability the client cannot honor strands the agent mid-tool-call;
Cursor alone receives its `_meta.parameterizedModelPicker` opt-in) →
`session/resume` when resuming and the agent advertises it (so history is not
replayed), otherwise a replay-suppressed `session/load` when it reports
`loadSession`, else `session/new` → optional `session/set_mode` for Fx's access
policy. A restore the agent no longer recognizes falls back to a fresh session
rather than stranding the task. Kimi Code advertises both, so it takes the first
rung — `session/resume`, verified against a session left by an earlier process.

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

**Approvals** — `session/request_permission` becomes a `Permission` event whose
options come straight from the agent, with `kind` (`allow_once`, `allow_always`,
`reject_once`, `reject_always`) deciding which read as allow. The detail line is
the agent's own explanation from `toolCall.content` ("Not in allowlist: cat,
pwd") rather than a sentence synthesized from the tool kind — that reason is the
whole basis for the user's decision. Outside Supervised, Launcher answers for the
user and prefers the durable allow so the agent stops asking about the same tool.

**Why the client advertises no `fs` or `terminal` capability.** Those declare
services *Launcher offers the agent*, not permissions the agent needs. `fs` exists so
an editor can serve unsaved buffer contents in place of what is on disk, and
`terminal` lets the agent run commands through the client's own terminal. Launcher
provides neither, so the agent uses its own read and shell tools and reaches the
filesystem exactly as before — verified against `cursor-agent acp` with both
declined: it read a file, ran a shell command, and ended the turn normally.
Advertising a capability Launcher cannot service is the harmful choice, because the
agent would call `fs/read_text_file` and wait forever for a reply.

T3 Code lands in the same place: its `AcpSessionRuntime` defaults to
`fs.readTextFile: false`, `fs.writeTextFile: false`, `terminal: false`, Grok
passes no override, and Cursor's is only `_meta.parameterizedModelPicker`. The
handler registration points in its `packages/effect-acp` belong to a
general-purpose ACP library, not to the app that drives these two providers.

The one case that would justify serving `fs/read_text_file` is Launcher's own file
editor, which tracks unsaved buffers
([src/app/right_panel.rs:1004](../src/app/right_panel.rs#L1004)): an agent
reading a file the user has unsaved edits in currently gets the disk copy. That
is a deliberate future call, not an oversight.

**Access modes** — Fx exposes native `ask` and `code` modes, so Launcher maps
Supervised to `ask` and the auto modes to `code`. Every other ACP agent stays in
its ordinary execution mode, and `auto_approve` decides whether Launcher answers
`session/request_permission` on the user's behalf. That is why Kimi is left in
`default` rather than switched to `auto` or `yolo`: the permission traffic is
the feature, not an obstacle. A legacy session still reporting the removed
read-only setting is returned to the agent's advertised `agent` or `default`
mode when it attaches.

**Model and reasoning effort** — `session/set_model` after the session opens,
then the effort as a session config option. **The config id is the agent's to
name**, and the two disagree: Launcher sends `mode` by default, but Kimi's `mode` is
its permission mode and its effort lives on
`thinking`. `reasoning_effort_config_id` resolves that per provider — sending
the default id to Kimi would silently set nothing, or worse, move the permission
mode. The call is non-fatal either way, since an agent may expose no effort at
all. Grok is the exception: effort rides on `session/set_model` as
`_meta.reasoningEffort` (and as `--reasoning-effort` at launch), not as a
session config option.

Cursor is the other exception. Its parameterized picker exposes effort, fast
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

**Steer** — a second `session/prompt` while one is open. The agent continues
the same conversation under the newer request; the superseded request
resolves early — Cursor answers it `cancelled` the moment the steer lands and
re-plans with the message in context, Grok finishes the current work first
and answers the message before settling — and only the last open prompt's
response settles the merged turn. Both policies probed against the real
agents; T3 Code runs the same last-prompt-settles bookkeeping for both. Kimi
Code takes the same path by virtue of the transport, but its superseded-prompt
policy has not been probed against a live turn.

Fx allows only one active prompt per connection, so its driver does not
advertise steering. Follow-ups remain in Launcher's queue and start after the
current prompt settles.

**Branch** — Grok forks through its own ACP server and truncates the new
session on disk ([grok_session.rs](../crates/launcher-core/src/grok_session.rs)).
Cursor and Antigravity seed a fresh session with the retained history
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

Launcher's `RuntimeMode` (Supervised / Auto-accept edits / Auto / Full access)
maps into each CLI's own vocabulary.

| Launcher | Codex (`approvalPolicy` / `sandbox` / reviewer) | Claude `--permission-mode` | Antigravity (`session/set_mode`) | Cursor | Fx | OpenCode | Grok | Kimi Code |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| Supervised | `untrusted` / `read-only` / `user` | `default` + `can_use_tool` reaches the user | `default` + `session/request_permission` reaches the user | `session/request_permission` reaches the user | `session/set_mode` → `ask` | permission requests reach the user | `session/request_permission` reaches the user | `session/request_permission` reaches the user |
| Auto-accept edits | `on-request` / `workspace-write` / `user` | `acceptEdits` | `accept-edits` + remaining `session/request_permission` reaches the user | auto-answered | `session/set_mode` → `code` | edits auto-answered (`once`), the rest reach the user | auto-answered | auto-answered |
| Auto | `on-request` / `workspace-write` / `auto_review` | `auto` | `auto` + irreversible `session/request_permission` reaches the user | auto-answered | `session/set_mode` → `code` | auto-answered (`once`) | auto-answered | auto-answered |
| Full access | `never` / `danger-full-access` / `user` | `bypassPermissions` + `--dangerously-skip-permissions` | `auto` + `--dangerously-skip-permissions` | auto-answered | `session/set_mode` → `code` | auto-answered (`once`) | auto-answered | auto-answered |

Amp, Pi, and Oh My Pi accept Full access only and always run wide open
(`--dangerously-allow-all`, `--approve`, `--yolo`).

Every provider except those three distinguishes Supervised from the auto modes
in a way the user can actually answer. They decide by launch flag, so
"Supervised" degrades there to whatever the CLI does without a human at the
terminal — for Amp because its stream carries no permission request, for Pi
because it has no permission system to ask with, and for Oh My Pi because
`--yolo` bypasses the one it has. Only the last of those is Launcher's own
limitation rather than the CLI's.

## Resume cursors

`ProviderResumeCursor` ([model.rs](../crates/launcher-protocol/src/model.rs)) is
persisted with the session and is what makes a Launcher task outlive its process:

| Provider | Cursor fields | Why |
| --- | --- | --- |
| Codex | `thread_id` | `thread/resume` |
| Pi | `session_id`, `session_file` | `switch_session` needs the path |
| Oh My Pi | `session_id`, `session_file` | same, plus `--fork <file>` for a whole-session copy |
| Claude | `session_id`, `resume_at` | `resume_at` is the transcript message uuid used for forking |
| Amp | `thread_id`, `fork_context` | `fork_context` is the seeded history for a branch |
| Antigravity | `session_id`, `fork_context` | `session/resume` and a seeded history for a branch |
| Cursor | `session_id`, `fork_context` | id is empty until a seeded branch streams one |
| Fx | `session_id` | `session/resume` only |
| OpenCode | `session_id`, `directory` | `GET /api/session/{id}` / service fork; `directory` is the workspace string the service stored |
| Grok | `session_id` | `--resume` / ACP fork |
| Kimi Code | `session_id` | `session/resume`; no fork, see above |

A cursor from the wrong provider is rejected at driver start rather than
silently ignored.

## Compared with T3 Code

[T3 Code](https://github.com/pingdotgg/t3code) solves the same problem with five
drivers — `codex`, `claudeAgent`, `cursor`, `grok`, `opencode` (no Amp, no Pi) —
registered in `apps/server/src/provider/builtInDrivers.ts` and documented in its
own `docs/internals/providers.md`.

**Its one structural difference: no provider is a per-turn process.** All five
hold a long-lived session; the transport differs, the lifetime does not.

| Provider | T3 Code transport | Launcher transport |
| --- | --- | --- |
| Codex | `codex app-server` JSON-RPC (`packages/effect-codex-app-server`) | same |
| Claude | `@anthropic-ai/claude-agent-sdk` `query()` with an `AsyncIterable` prompt queue | same protocol, spoken directly — the SDK is a wrapper around these flags |
| Cursor | **`cursor-agent acp`** — ACP over stdio (`packages/effect-acp`) | same |
| Grok | **`grok agent stdio`** — ACP over stdio | same |
| OpenCode | long-lived `opencode serve` + HTTP SDK | the user's shared OpenCode 2 background service, adopted rather than started per workspace |

**All five now hold a long-lived session**, and Claude reaches the same place
without the SDK: there is no Rust Agent SDK, but the SDK is a wrapper around the
`claude` CLI's own streaming-input protocol, which Launcher speaks directly. No Node
sidecar and no npm dependency.

Launcher goes one further than the comparison: Amp and Pi, which T3 Code does not
support, are long-lived here too. Every provider holds a session.

What the long-lived session buys, and what Launcher pays for not having it:

| Capability | T3 Code | Launcher |
| --- | --- | --- |
| Interactive approvals | Every provider: Claude via the SDK's `canUseTool` (including `AskUserQuestion` and `ExitPlanMode`), Cursor/Grok via ACP `session/request_permission`, Codex via `*requestApproval*` | Every provider except Amp and Pi, neither of which exposes a request to answer |
| Interrupt | `session/cancel`, `query.interrupt()` (plus `stopTask()` for runaway subagents) | Protocol interrupt everywhere except Amp, which has none and is stopped outright |
| Change model mid-session | `capabilities.sessionModelSwitch: "in-session"` → `session/set_model`, `query.setModel()` | Every transport keeps the session except Amp, whose mode is a launch argument |
| Mid-turn prompt | Queued into the live agent loop as a **steer**, same turn | Steered into the live turn on every provider (`⌘↩`); plain `Enter` queues a visible, editable follow-up instead |
| Idle cleanup | `ProviderSessionReaper` stops sessions idle 30 min, swept every 5 min, skipping threads with an active turn | same, on the same thresholds |

The adapter contract includes `startSession`, `sendTurn`, `interruptTurn`,
`respondToRequest`, `respondToUserInput`, `stopSession`, `listSessions`,
`hasSession`, `readThread`, `stopAll` and `streamEvents`, plus a declared
`capabilities` record. Launcher's equivalent surface is split between
`DriverControl` and the out-of-band `*_session.rs` helpers, which is why
capabilities like "can this provider fork?" live on `ProviderKind` rather than on
the driver that would have to implement them.

Launcher and T3 Code both use the Codex app-server protocol, normalize provider
events for the UI and keep a resume cursor for each session.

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
   already covers it), serves an HTTP API, or has a persistent RPC mode; three
   providers were on `headless.rs` until someone checked. Only when none of those
   exist should you add a `parse_*` arm and an args builder to `headless.rs`.
   Route the choice in `driver::start`.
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
   attribute;
   ACP agents take a second `session/prompt` whose superseded predecessor must
   not settle the turn — and only a live probe tells these apart.
5. Map the access modes. If the transport can ask the user, route
   Supervised to a real `Permission` event; if it cannot, pick the safe
   degradation and say so in a comment at the call site.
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
