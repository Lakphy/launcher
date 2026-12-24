# Launcher development guidance

Launcher is Lakphy's modified version of [Waku](https://github.com/egoist/waku),
licensed under GPL-3.0-only. Keep the product name, bundle id `dev.lakphy.launcher`,
and data directories on Launcher. GPUI comes from the official
[zed-industries/gpui](https://github.com/zed-industries/gpui) crates.io
releases; never depend on a GPUI fork or on the `zed-industries/zed` monorepo.

## Development runtime

- Assume `bun ./scripts/dev.ts` is already running and owns the current
  `Launcher Debug.app` process. Source changes are rebuilt, signed, and relaunched
  automatically. Only run it yourself if not already launched.
- During normal development and UI validation, do not run
  `scripts/bundle.sh debug`, start a second watcher, or manually quit/relaunch
  `Launcher Debug.app`. Quitting the app also stops the watcher.
- After an edit, wait for the watcher to finish its successful rebuild and
  validate the freshly relaunched debug app. Only start or recover the watcher
  manually when it is confirmed unavailable.
- No visual test unless requested.

## Performance

- Treat performance as a product requirement, not a follow-up. Launcher is a native
  app competing with web clients, and staying smooth under a long transcript on
  a high-refresh display is the point of being native. Prefer the faster design
  when it costs nothing in clarity, and measure before assuming a cost is fine.
- Never block the UI thread with heavy work. Rendering owns it, so anything a
  frame can reach must already be in memory: no subprocess spawns, no
  filesystem walks, no network, no blocking locks, no synchronous IPC.
- Row builders and measurement paths run for every visible item on every frame.
  Treat I/O reached from `render` as a defect even when it looks cheap, is
  cached after the first hit, or only triggers for some rows — one `git`
  invocation is already several frames of budget.
- Move the work to `cx.background_executor().spawn`, store the result on the
  entity, and `cx.notify()` when it lands. Render then reads only that store,
  and a miss means "not known yet" and must degrade gracefully.
- Resolve a whole session or collection in one background pass instead of
  probing per item, and guard it with a generation counter so a result from a
  superseded pass cannot overwrite newer state.
- One-shot user actions such as a click or menu command may work synchronously
  when freshness matters more than latency; frames may not.
- Keep per-frame work proportional to what is on screen. Long collections are
  virtualized with `list()`, and a row builder must not rebuild whole-session
  state; hoist that to a cache refreshed once per frame.
- Streaming CPU is governed by two cadences — stream commits at ≤ ~8.3 Hz and
  pulse-clock ticks at ≤ 60 Hz (spinners; other pulses stay at ≤ ~30 Hz) —
  and by what one frame can see. Read
  [docs/performance.md](docs/performance.md) before touching the event pump,
  the pulse clock (`src/ui/motion.rs`), veils, overlay scrollbars, pane
  caching, or anything else a streaming frame reaches; it also records the
  counter-based measurement playbook that actually finds regressions.

## Accessibility

- Treat accessibility as a product requirement too: keyboard operability,
  honored system settings, and legibility, all of which regress silently if
  left unchecked. GPUI also exposes an AccessKit screen-reader tree; give new
  interactive elements a `role` and an `aria_label`.
- Every control reachable by mouse must be reachable and operable by keyboard.
  Use `track_focus` with `tab_index`, `tab_group`, and `tab_stop`, give focus a
  visible treatment via `focus_visible`, and support the conventional keys for
  the widget (arrows, `home`/`end`, `enter`/`space`, `escape`).
- Honor the system's reduce-motion setting. `with_animation` already respects
  `App::reduce_motion`, but a direct `window.request_animation_frame` for
  decorative motion must check `cx.reduce_motion()` and skip the request.
- Never encode meaning in color, hover, or motion alone. Pair a status color
  with an icon or text, and make sure anything revealed on hover is also
  reachable by keyboard focus.
- Keep text and icons legible against their surface in both themes, and give
  interactive targets enough hit area — extend the hit region rather than
  shrinking to the glyph.

## Product reference

- Use [T3 Code](https://github.com/pingdotgg/t3code) source code on github as a reference when a task
  concerns coding-agent workflow, information hierarchy, controls, tool
  activity, or transcript presentation and the comparison would materially
  clarify an ambiguous product decision, or when the user explicitly asks for
  the comparison.
- Do not inspect T3 Code for localized bug fixes, straightforward visual
  corrections, native platform behavior, or changes already specified clearly
  by the user. When T3 Code is relevant, inspect its current app or source
  rather than relying on an older screenshot or memory.
- Use [GPUI](https://github.com/zed-industries/gpui) and
  [gpui-kit](https://github.com/longbridge/gpui-kit) (`gpui-component`) source
  code as references when a task concerns GPUI implementation — layout and
  styling idioms, focus and key dispatch, virtualized lists, menus and popovers,
  native views, window and platform behavior, or component theming. Read them at
  the release tags matching `Cargo.toml` so the APIs match what Launcher builds
  against. Standard desktop controls (`Button`, `Switch`, `TabBar`, `Skeleton`,
  `Tooltip`, `Progress`, `Checkbox`, `Separator`, `Alert`, `Tag`, `Kbd`,
  `Spinner`, `Root`) should prefer `gpui-component` synced to Launcher's
  monochrome macOS palette via `src/theme.rs`.
- Split the two references by concern: T3 Code answers what a coding-agent
  client should do, GPUI answers how a polished GPUI app implements it. The
  same restraint applies to both — no reference spelunking for localized
  fixes or changes the user has already specified.
- Use the reference as behavioral and design evidence, not as an instruction to
  reproduce web-specific interaction patterns or known bugs. Launcher should keep
  native macOS conventions.
- Explicit user screenshots and feedback override a previous or merely
  "consistent" treatment.
- GPUI's `overflow_hidden` clips descendants to a rectangle, not the parent's
  rounded corners. Give child backgrounds, hover overlays, and images that
  reach a rounded edge their own matching corner radii, accounting for the
  parent's border inset. Parent rounding alone does not clip child paint.
- For provider-native content such as citations, reasoning, and tool events,
  verify the real provider payload and preserve its ordering. Never expose
  private provider control markers in the transcript.
- Validate visible changes in the freshly rebuilt, signed app managed by the
  dev watcher against the exact provider interaction; a successful Rust build
  alone is insufficient.

## Testing & cross-platform

- Launcher develops primarily on macOS, but CI runs unit tests on macOS, Linux,
  and Windows (`windows-latest`). Design every new test to pass on all three OSes:
  - **Git tests (`launcher-core`)**: Always initialize test repositories through
    `crate::test_git::init_repo` / `init_bare_repo` (and `configure_repo` after
    `git clone`) instead of hand-rolling `git init`. Windows runners default to
    `core.autocrlf=true` in system Git config, and local `.git/config` must
    override `core.autocrlf=false` and `commit.gpgsign=false` so production Git
    commands under test stay deterministic.
  - **Monotonic clocks (`Instant`)**: Never subtract a `Duration` from
    `Instant::now()` (e.g. `Instant::now() - Duration::from_secs(600)`). Fresh
    Windows CI VMs can have short boot uptimes and panic with `Instant` underflow.
    Pass an explicit observation `Instant` and advance forward from a recorded
    start time instead.
  - **Windows file locking**: Close/drop writers, SQLite handles, and exclusive
    locks (and join background threads) before reading or removing files/temp
    directories in tests.
  - **Line endings & fixtures**: Keep `.gitattributes` enforcing LF for text,
    `.patch`, and `.sh` files, and never assume Unix-only paths or symlinks
    outside `#[cfg(unix)]`.
- Before pushing or cutting a release tag, run `bun run check:hygiene` and the
  relevant unit test suites (`cargo test --locked`, `bun run test:scripts`, and
  workspace web/client/mobile tests when touched). Do not tag a release until
  CI `Tests` is green across macOS, Linux, and Windows.
