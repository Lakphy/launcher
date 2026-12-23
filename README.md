# Launcher

Launcher is a modified version of [Waku](https://github.com/egoist/waku) by egoist
and contributors. Lakphy modified it on 2026-11-23. The original work and these
modifications are licensed under the GNU GPL v3.0 only. See [NOTICE](NOTICE)
and [LICENSE](LICENSE). There is no warranty.

Launcher is a fast, native desktop app for working with local coding agents. It is
built in Rust with [GPUI](https://github.com/zed-industries/zed/tree/main/crates/gpui)
and keeps projects, sessions, transcripts on your machine.

## Install

Source and release archives are published from
[github.com/Lakphy/launcher](https://github.com/Lakphy/launcher/releases).

On macOS, download the `.dmg` from that page when a release is published.
In-app updates stay off until this fork publishes its own appcast and signing key.

On Linux, from a clone of this repository:

```sh
sh scripts/install-linux.sh
```

The script downloads the latest GitHub release into `~/.local` without root.
See [docs/linux.md](docs/linux.md).

On Windows, run `Launcher-<version>-<arch>-Setup.exe` from the
[latest release](https://github.com/Lakphy/launcher/releases/latest). It installs
per-user and updates itself. A portable `.zip` is published alongside it. See
[docs/windows.md](docs/windows.md) for requirements and what is not available
there yet.

## Supported agents

Launcher works with:

- [Amp](https://ampcode.com/)
- [Antigravity](https://antigravity.google/) (`agy`)
- Claude Code
- Codex CLI
- Cursor CLI
- [Fx](https://fx.sh/)
- Grok Build
- Kimi Code
- OpenCode
- Pi

Install and authenticate at least one supported agent CLI before starting Launcher.
Launcher detects available CLIs automatically and uses each provider's native
structured protocol and session continuity.

## Highlights

- Keep projects and independent agent sessions in one native app.
- Switch models, reasoning effort, and access modes from a shared interface.
- Queue or steer follow-up messages while an agent is working.
- Fork a conversation from an earlier response on supported providers.
  Both tasks share the current workspace.
- Store app state locally, with no Launcher account or remote service required.

## Architecture

The native desktop is an RPC client of the standalone `launcher-daemon` process.
Provider sessions run in [`launcher-core`](crates/launcher-core), behind the
authenticated, versioned WebSocket contract in
[`launcher-protocol`](crates/launcher-protocol). Launcher Desktop depends on
[`launcher-client`](crates/launcher-client), not on the daemon implementation. The
daemon owns the task database, workspace files, editor and message drafts,
uploaded resources, provider processes and Git operations. All three clients
interpret workspace paths on that host. Device preferences and connection
credentials remain local. See [working with a daemon](docs/daemon-workspace.md)
for the host picker, inline paths, explicit transfers and service previews.

The browser client lives at [`apps/web`](apps/web) and uses the generated
browser transport in [`packages/launcher-client`](packages/launcher-client). Its
checked-in types are generated directly from the Rust protocol, while its
WebSocket client implements the same handshake, request IDs, subscriptions,
sequence deduplication, and replay cursors as the Rust client. Run
`bun run protocol:generate` after changing a wire type and
`bun run protocol:check` to verify that generated files are current.

Projectless task workspaces live on the daemon host under
`~/.launcher/projects/<date>/<slug>`. The daemon moves workspaces created by the
older `~/.launcher/<date>/<slug>` layout on first load.

Configuration ownership is separate too: the Release desktop writes
`~/.launcher/app.json`, while Debug stays isolated at `temp/app.json`. Daemon
provider and Computer Use settings live in `~/.launcher/settings.json`. The
desktop's Settings → launcher-daemon page can explicitly
expose the child daemon on a fixed port, configure exact browser origins, and
copy its stable authentication token. It remains loopback-only by default.

The macOS desktop embeds Ghostty. Its shell runs on the Unix daemon host,
including when the daemon runs locally. Web, mobile, and macOS can reconnect
to the same shell, watch it, and transfer input control. See
[shared terminals](docs/terminal.md) for retention, compatibility and build
details. Desktop builds never start a local shell as a fallback. Project and
file selection use the connected daemon even when it runs on another machine.

To use the bundled Web UI, enable daemon exposure in Settings → launcher-daemon, set a
connection password, enable Web UI, and open the link. The daemon serves the
page and its WebSocket on the configured port. Web UI is off by default.

Release apps bundle and sign `launcher-daemon`. Development keeps the daemon at
`target/debug/launcher-debug-daemon`, allowing provider-only edits to rebuild and
replace the daemon without relaunching Launcher Debug.

## Local diagnostics

Launcher writes newline-delimited JSON in separate `desktop/` and `daemon/`
directories. Debug builds use `temp/logs/` in the checkout. Installed builds
use `logs/` beside the local Launcher database, for example
`~/Library/Application Support/Launcher/logs/` on macOS. When a desktop connects
to a remote daemon, each process writes on its own host. A managed instance
keeps manager logs under `logs/manager/` and worker logs under `data/logs/daemon/`
in the instance directory.

From the checkout, use Python 3 to summarize warnings and errors or inspect
the latest events. The [diagnostics guide](docs/diagnostics.md) covers other
log locations, tracing a single turn, and interpreting delays.

```sh
python3 scripts/diagnostics.py --level warn --summary
python3 scripts/diagnostics.py --level warn --limit 20
```

Only drafts acknowledged by the daemon survive a client restart. Keep the
window open when a save is unconfirmed, reconnect and compare the host copy.
An operation may have completed after the connection dropped. Launcher does
not create local recovery files for new work. Existing `draft-recovery/` and
`input-recovery/` files from older versions are left alone. Treat them as
private data and compare them with the current task before manual recovery.

The desktop restores complete interrupted preference saves from `app.json.quit`
and `state.json.quit` beside the corresponding local files at startup. A slow
disk or an unavailable daemon can still prevent the last changes from reaching
storage before process exit. Wait for important saves to finish before quitting.

For a failed task, start with `provider.error`, `provider.turn_failed` and
`rpc.failed`. Match the session and runtime UUIDs across events. A timed-out
client request and a slow or failed daemon operation also share a request UUID
when both ends observed the request. Records carry Unix time in milliseconds,
a severity, component version, PID, per-process run UUID and writer sequence
number. Warnings and errors normally include the source filename and line.
Error records can carry a cause category, OS error kind and number, or an
available SQLite extended code. Free-form provider messages contribute only
a bounded classification by default.
Default logs exclude conversation text, reasoning, terminal output, RPC bodies
and tokens. For a local reproduction that needs the original error wording,
start the relevant process with `LAUNCHER_LOG_ERROR_DETAILS=1`. The writer can
then include up to 768 bytes from an error. It suppresses excerpts with common
credential markers. Other private text embedded by a provider in an error can
still appear in this mode. Review these files before sharing them.

Every 30 seconds, `performance.window` reports root renders, event-pump drains,
the longest drain, the largest pending event count observed for one runtime,
and executed RPC count. Calculate average CPU use in cores from the change in
`cpu_total_ms` divided by elapsed milliseconds for the same Unix process.
Unix samples also include peak RSS, and macOS samples include current resident
bytes. Provider first-output latency starts at the observed provider turn start
and ends at the first text or reasoning delta. The desktop also reports the
number of one-second maintenance ticks and the longest gap between ticks.
Selected user actions and RPCs taking at least 250 ms produce individual
timings. The desktop measures the client round trip. The daemon separates
queue wait (`wait_ms`) from handler time (`elapsed_ms`).

Each process has a 512-entry queue. Producers use nonblocking submission and
rendering increments an in-memory counter. A dedicated thread writes private
files, retries storage failures after 30 seconds, and rotates on 4 MiB or one
day. On opening a segment it prunes the role's files to eight, expires segments
last modified over seven days ago, and skips other processes' locked files.
The `diagnostics.loss` event reports changes to cumulative `dropped_queue` and
`dropped_writer` counts once logging is available. An abrupt exit can lose the
queue tail, including a panic location. macOS crash reports remain useful for
native crashes.

## Development

Development is supported on macOS, Linux, and Windows and requires
[Rust 1.96.1 or newer](https://www.rust-lang.org/tools/install) and the
[Bun](https://bun.sh/) version pinned in [package.json](package.json).
Linux supports both Wayland and X11, and Windows needs the MSVC toolchain.
Install the native build prerequisites listed in
[CONTRIBUTING.md](CONTRIBUTING.md) first.

```sh
bun install --frozen-lockfile
bun run dev
```

The desktop uses platform webviews. [Computer Use](docs/computer-use.md)
runs on a supported development daemon. Authorized desktop, web and mobile
clients can operate the same session. A Windows daemon currently has no
shared terminal backend.

See [CONTRIBUTING.md](CONTRIBUTING.md) for the development workflow and checks.
Release maintainers should also read [RELEASING.md](RELEASING.md).

## Upstream

Launcher is a modified version of [Waku](https://github.com/egoist/waku).
The name Waku remains with egoist and the Waku contributors.

## License

Launcher is licensed under the [GNU General Public License v3.0 only](LICENSE).
Copyright (C) 2026 Lakphy for the modifications. Copyright (C) 2026 egoist and
the Waku contributors for the original work. There is no warranty.
