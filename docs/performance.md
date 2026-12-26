# Streaming render performance

How Launcher keeps CPU flat while a provider streams, what each piece of the
pipeline is allowed to cost, and how to measure before changing any of it.
This encodes the results of the 2026-08-16 streaming investigation, which took
sustained streaming CPU from 40–60% to under ~10% average (debug build) across
text and fast-reasoning streams.

The one-line model: **CPU ≈ redraw rate × visible element count.** GPUI
rebuilds and lays out every visible element on every frame a view renders —
[`list()`](https://github.com/zed-industries/gpui/blob/v0.3.0/crates/gpui/src/elements/list.rs) re-renders and `layout_as_root`s
every visible row per frame, cached heights only spare the overdraw — so every
rule below either bounds how often frames happen or how much is visible inside
one.

## Who is allowed to cause a frame

A frame happens when an entity is notified, when `window.refresh()` is called,
or when something re-arms `request_animation_frame`. Each has a different
price:

| Trigger | Cost | Allowed users |
| --- | --- | --- |
| `cx.notify(view)` | Re-renders that view and its ancestors; **cached sibling panes replay** | The stream pump (per commit), the pulse clock, user-event handlers |
| `window.refresh()` | Re-renders everything and **bypasses every cached pane** | Genuine whole-window invalidation only: hover transitions, drags, theme |
| `request_animation_frame` | Display-rate (120 Hz) re-render of the current view for as long as it re-arms | Nothing during streaming. One mounted repeating `with_animation` pinned the window at 120 Hz for a whole turn (~36% CPU by itself). The one sanctioned transient: the 200 ms panel show/hide slide ([src/app/render.rs](../src/app/render.rs)), which re-arms only while an edge is moving and gates the pane fan-out (below) |

The root `Launcher` view re-renders on every frame. It embeds the sidebar,
chat titlebar, transcript list, right panel, composer toolbar and workspace footer as
[`LauncherPane`](../src/app.rs) views with GPUI's `Entity::cached`.
Each observes the root. A root notification normally redraws the mounted panes.
When the pulse clock notifies only `window.current_view()`, GPUI reuses
the cached siblings.

Keep the navigation rail and the transcript list as siblings. On a cache miss
GPUI 0.3.0 forces all descendants to refresh, including nested cached views.
The root resolves the active turn before either sibling draws. A changed
snapshot renders immediately so the last scroll frame shows the right turn.
The chat titlebar also draws live during slides, FPS display and AccessKit
updates. Windows keeps its native hit-test regions on the live path.

The [toolbar and footer](../src/app/composer.rs) have fixed heights. The
variable-height field and autocomplete stay in the live layout. Edits notify
the root through `ComposerEvent::Edited`, updating send availability. Session
changes invalidate the cached actions and usage meter. Test both changes
after a transcript-only repaint and check keyboard menus on both rows.

The one exception to that fan-out is the 200 ms panel slide. Its display-rate
root notifications would rebuild all panes on every tick, so while
`panels_sliding()` the observer skips the fan-out and the cached-view keys
decide instead — the sliding panel (its clip moves) and the transcript (its
bounds move) miss their caches and rebuild with fresh state anyway, while the
island nothing is moving replays. Updates born inside an island still land
mid-slide because a child notify dirties its ancestor pane without the
observer, and the slide's retirement schedules one ungated notify so any
root-state drift in a reused pane converges the frame after the slide ends. Two traps to know: gpui's
`mark_view_dirty` walks **ancestors only**, which is why panes must observe
the root rather than expect root notifies to reach them; and a cached pane
lays its content out **as a root**, so a `flex_1`-sized subtree collapses to
its zero flex basis without a `size_full` flex wrapper.

## The two cadences

Everything during a stream happens at one of two rates, and every change to
the pipeline must keep it that way:

**Commits, ≤ ~8.3 Hz.** Provider chunks queue for a full
`STREAM_FRAME_INTERVAL` (120 ms) and fold into one drain → one notify → one
tail remeasure ([src/app.rs](../src/app.rs),
[src/app/runtime.rs](../src/app/runtime.rs)).
Two hard-won rules:

- The pump timer must **not** race the wake channel. It used to, which made
  the notify rate equal the provider's chunk rate.
- Every *streaming* delta kind must set the flags that route the pump onto the
  `StreamFrame` schedule. `ReasoningDelta` originally did not set
  `markdown_changed`, so a reasoning-only drain reported `Idle`, the pump went
  back to sleeping on the wake channel, and every fast thinking chunk woke it
  for an immediate drain-and-notify — **40+ commits and full re-renders per
  second**, sailing straight past the floor. Fast thinking hitting 40% CPU
  while text streamed at 10% was this one flag.

**Pulse ticks, ≤ 60 Hz.** All repeating animation rides the shared
self-parking clock in [src/ui/motion.rs](../src/ui/motion.rs): loaders read
a phase from a shared epoch, leases expire 300 ms after the loader last
painted, and the clock parks when no leases remain. Never use
`with_animation(...).repeat()` — it re-arms `request_animation_frame` every
display frame. A view's whole subtree rebuilds per tick. `spin` uses up to
60 Hz. `spin_task`, ordinary pulses and `pulse_lease` use every second tick
(≈ 30 Hz). `pulse_lease_slow` and `Pulse::every(2)` use ≈ 15 Hz for loaders
mounted on expensive surfaces. The fastest lease in a view sets the cadence
until it fires, then the remaining loaders can choose a slower cadence.

Kit 1.1's standalone Spinner and Skeleton each request a callback every
display frame. Use [ui::spinner](../src/ui/mod.rs) for the Kit loader glyph
and wrap a group of static placeholders in one
[skeleton::pulse](../src/ui/skeleton.rs). When upgrading Kit, run
`ten_placeholders_and_a_spinner_do_not_enqueue_per_frame_callbacks` to
check the scheduling cost with normal and reduced motion.

Kit 1.1 also interpolates progress values at the display rate. A context
gauge updated every 120 ms can keep that transition alive for an entire
reply. Wrap live meters in [meter_reading](../src/ui/motion.rs) with the
same value passed to the component. It scopes the transition state to the
reading while keeping the accessibility node stable. Include usage updates
in streaming benchmarks, since text deltas alone leave the gauge unchanged.

Task indicators (working spinners, activity dots, unread marks) only renew
leases for 2.4 s after a submission or driver change. This covers one cycle
of the slowest indicator. Acknowledgements, elapsed-label ticks and background
polls do not extend the interval. During a quiet tool wait the indicators
hold their reduce-motion pose while the elapsed label advances independently.
Inactive windows also pause repeating loaders. GPUI refreshes on activation,
and its macOS display link stops when the window is occluded. Transient fades
and content updates do not depend on task animation leases.

In each 30 s `performance.window` sample, `pulse_wakes` counts clock ticks
that requested redraws across one or more panes. GPUI can coalesce requests.
`inactive_renders` counts the subset of `renders` with the window unfocused.
Focus alone cannot distinguish a covered window from a visible one. Test
foreground, fully covered and minimized waits separately, with FPS disabled.

The veil dissolve is a pulse-clock client like everything else: the message
veil at ≈ 30 Hz, the reasoning veil at ≈ 15 Hz, both leasing
`window.current_view()` so a dissolve only rebuilds the island that hosts it.

**Overlay scrollbars are the classic violator of both cadences.** A streaming
surface moves its content every commit, so the bar sits in its reveal hold for
the whole turn — and the hold is constant-opacity, needing zero repaints.
[src/ui/scrollbar.rs](../src/ui/scrollbar.rs) therefore schedules a single
one-shot wake for hold expiry and rides the pulse clock only through the
350 ms fade. Driving frames through the hold pinned the pane at pulse rate the
moment any scrollbar became visible.

## Bounding what is visible

- The transcript is virtualized with `list()`; per-commit invalidation is the
  last `STREAM_REMEASURE_TAIL_ROWS` rows only, and row folds, navigation
  turns, response footers, and sidebar rows are all fingerprint-cached
  ([src/app/transcript.rs](../src/app/transcript.rs),
  [src/app/sidebar.rs](../src/app/sidebar.rs)). A fingerprint must hash at
  display granularity: the sidebar row cache keys session recency, and hashing
  raw seconds would bust it on every commit.
- A Launcher notification marks the transcript fold for validation on the next
  render. Actions that need the new rows before then call `sync_transcript_rows`
  explicitly. Scrolling and veil ticks notify the pane alone and reconcile the
  active list against the cached row count. When adding model mutations, notify
  the root even if the new message count is identical.
- The composer snapshots sent prompts when an Up-arrow history walk starts.
  Reuse that snapshot for the walk. Checking every prompt for changes from
  render would scan the entire conversation even with an empty input.
- The [navigation rail](../src/app/transcript_view.rs) keeps focus listeners
  with the painted ticks and the keyboard cursor. Drop both subscriptions
  when a tick leaves the cache so focus changes stay cheap after scrolling
  through many sessions.
- The [model catalog](../src/app/provider_page.rs) caches grouped row
  descriptors across repaints. Invalidate the affected provider on discovery,
  even if the row count stayed the same. The list builds controls only for
  the viewport and overscan. The regression test jumps from the first row to
  row 9,900 in a 10,000-model catalog and counts row builds at both positions.
- The [file editor gutter](../src/app/right_panel.rs) binary-searches cached
  logical line starts. GPUI clones the layout for every line when asked for
  `line_layouts()`, so [TextInput](../src/input.rs) computes offsets lazily
  and preserves them across selection and scroll changes. Edits and changes
  to wrapping metrics invalidate those offsets.
- The live reasoning peek renders a **byte window** of the tail
  (`live_reasoning_window_start`,
  [src/app/transcript_view.rs](../src/app/transcript_view.rs)): markdown cost
  is O(rendered source) per tick regardless of block shape — a wall-of-text
  think is one giant paragraph and a bulleted think one giant list, so a
  block-count cap bounds neither. The slide hysteresis is wide
  (`LIVE_REASONING_WINDOW_MAX`) because fast reasoning appends several KB per
  commit and each slide rebuilds the window from a fresh view. The full trace
  renders once the turn settles.
- `markdown_tail` and block-index element ordinals
  (`block_ix << 16 | position`, [src/md/render.rs](../src/md/render.rs)) let
  a capped walk hand settled blocks the same flatten-cache and veil keys as a
  full walk.
- `MarkdownView::set_text` derives the mended display tail only when content
  or the streaming flag changed — the derivation re-parses the final block and
  runs for every visible row every frame.

## Markdown math

Inline `$…$` and display `$$…$$` formulas use the native RaTeX engine
([src/md/math.rs](../src/md/math.rs)). Parsing TeX, loading embedded font
outlines, producing SVGs and rasterizing them all run on the background
executor. A frame only queues cache misses and reads completed results.
The General setting **Render math expressions** is enabled by default.
When disabled, every Markdown surface uses selectable LaTeX text without
queuing math jobs. Right-clicking a rendered formula adds **Copy Expression**
to its context menu; the copied source is captured at the click so later
streaming or layout changes cannot change the expression being copied.

Two workers process batches of up to eight formulas. Pending work is
deduplicated across Markdown views and capped at 128 requests. The image
cache retains at most 256 entries / 32 MiB, including failed results so
invalid formulas never retry on every frame. Eviction explicitly releases
GPUI sprite-atlas entries as well as CPU images. A separate bounded cache
keeps color-independent typesetting for theme and display-scale changes.
Individual formulas are limited to 8 KiB of source and two million raster
pixels; pending, invalid or oversized formulas keep selectable source text.

Ordinary prose retains the existing `StyledText` path. A paragraph containing
math uses one measured element with cached glyph runs and line positions,
including baseline alignment and Unicode wrapping. It does not create an
element per word or start an animation clock. Selection and search use the
original LaTeX byte ranges. The manual measurement is
`cargo test --locked -p launcher --lib md::math::tests::benchmark_native_math_cache -- --ignored --nocapture`.

## Measuring

Sampling alone misled this investigation for hours; counters cracked it in one
run. In order of usefulness:

1. **Per-second counters, logged from render.** Static `AtomicU32`s counting
   window frames, per-pane renders, and pump commits, flushed once per second
   to a file from the root render (write on the background executor). One
   streaming run gives the full decomposition — it is how the 40-commits/sec
   reasoning bug and the stuck-stride bug were found after profiles showed
   nothing but generic layout work. Wire it temporarily; do not ship it.
2. **`sample <pid> 5` during a captured stream**, `awk '/Sort by top of
   stack/,0'` for leaves, ancestor-walk for the hot chain. Good for *what*
   is expensive (taffy vs shaping vs app code), useless for *how often*.
   The production binary is stripped — profile the debug build.
3. **CPU traces across a whole turn**: poll `ps -o %cpu= -p <pid>` every
   500 ms from trigger until settle. Averages over a turn hide phase
   plateaus; report both.
4. The built-in FPS counter pins the window at display rate by design and
   cannot measure streaming cadence.
5. For continuous scrolling, verify the list's logical top changes during
   the timed interval. A tail-pinned list can repaint at the full refresh
   rate without moving. Record p95 intervals between root renders during
   motion separately from on-demand redraw rates while streaming or idle.

Debug-build numbers overweight taffy/style/scene generics by several fold;
treat them as structure, not as what users feel, and confirm user-facing
claims on a release build.

## Known floor and next levers

With both cadences enforced, a streaming frame still rebuilds every visible
row (gpui `list()` semantics). If that ever needs to shrink: fork-level cached
list rows need a measure-once extension to `ViewElement` caching (cached views
lay out from style, not content, which breaks the list's measurement as-is);
alternatively fold activities into the virtualized list as block-granularity
rows. Smaller levers, in memory and unproven: stable
`StyledText` element ids for gpui's per-element layout memo, and the per-row
`Message` clones in the row builder.

## Provider delivery and storage checks

The first nonempty text delta bypasses the daemon's 100 ms batching window,
including after reasoning. Later text keeps the normal batching rules and the
desktop's 120 ms stream frame schedule. An authoritative daemon writes each
batch before fan-out. Clients can skip periodic projection saves during a pure
stream while still persisting edits and checkpoints. A pure text or reasoning
continuation and its cursor do not advance the desktop's dirty generation on
an authoritative connection. An unrelated preference save then avoids copying
a transcript that has no pending local edits.

| Diagnostic | Measurement |
| --- | --- |
| `provider.driver_started` | Runtime setup through creation of the local driver handle |
| `provider.prompt_dispatched` | Daemon acceptance, durable prompt write and handoff to the driver, tagged cold or warm |
| `provider.first_output` and `provider.first_text` | First reasoning or text, and first nonempty text, measured from the provider turn start |
| `provider.first_text_committed` | Acceptance through durable first text and fan-out, including gate wait and remaining channel depth |
| `provider.persist_batch` | Wait for the shared state lock, time inside it, and serialized event bytes for slow batches or every 64th cursor |
| `provider.title_completed` and `provider.title_failed` | Codex title call duration and provider-reported token count when present |

The [incremental persistence path](../crates/launcher-core/src/persistence/streaming.rs)
handles a single continuation of an existing assistant message. It checks the
cursor, stored JSON header, message fingerprint, active turn and streaming state.
A mismatch uses the regular writer. Both paths update the session cursor,
message and journal in one transaction. Older JSON rows remain readable.

Run the local benchmarks with no model service or UI.

```sh
cargo test --locked -p launcher-core --lib -- --ignored --nocapture --test-threads=1 benchmark_first_text_commit provider_review_history_cost
```

The first benchmark uses 24 pairs of fresh and reused mock runtimes. It measures
daemon submission through observable persisted text. CLI startup, inference,
socket transit and paint are outside this sample. The second measures 100
steady-state 32-byte appends after ten warmups for each history size. Compare
runs with the same build profile on the same machine. The
`large_completed_commands_fit_the_live_budget_and_load_in_the_owning_session`
test also checks the encoded activity size against both 1 KiB and 10% of the
original 8 KiB command event. This budget covers the activity frame alone.
