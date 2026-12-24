# Contributing to Launcher

Thanks for helping improve Launcher. Bug reports, focused fixes, tests, and
well-scoped features are welcome.

## Development setup

The debug app requires:

- macOS, Linux (Wayland or X11), or Windows 10 1809 and newer
- Rust 1.100.1 or newer
- Bun matching `packageManager` in [package.json](package.json)
- A supported agent CLI when testing a provider integration

On Ubuntu and Debian, install the Linux compiler and GPUI runtime
prerequisites with:

```sh
sudo apt install build-essential clang cmake pkg-config libfontconfig-dev \
  libwayland-dev libx11-xcb-dev libxkbcommon-x11-dev libvulkan1 \
  xdg-desktop-portal
```

Equivalent packages are available on Fedora, Arch, and other desktop Linux
distributions. A working Vulkan driver is required at runtime.

Install dependencies and start the development watcher from the repository
root:

```sh
bun install --frozen-lockfile
bun scripts/check-workspace-deps.mjs
bun run dev
```

Web and mobile use different React versions. Use the pinned Bun for both
full and filtered installs to preserve each workspace's React resolution.
If an existing watcher uses an older Bun, the Web bundler also accepts the
pinned executable at `.launcher-cache/bun/<version>/bun` (`bun.exe` on Windows).
If a previous install left stale nested packages, the dependency check lists
the consumers still resolving them. Move the three generated `node_modules`
directories aside, then repeat the install and check.
The mobile workspace keeps Expo's recommended TypeScript 6.0.3. Root
scripts use TypeScript 7.1.2. Run each workspace's own typecheck command.

The overrides in `package.json` apply only to specific parent versions.
Recheck Expo fingerprint matching, SVG CSS selectors, and Drizzle's
TypeScript loader when updating those parents. Remove each override once
the parent resolves a fixed dependency on its own. For the pinned terminal
engines and their patches, see [Terminal](docs/terminal.md).

On macOS the watcher builds and signs `target/debug/Launcher Debug.app`; on Linux
and Windows it builds `target/debug/launcher`. In both cases the provider daemon remains an
external `target/debug/launcher-debug-daemon`: provider-only edits rebuild and
hot-swap that process without relaunching the app, while desktop edits rebuild
and relaunch the app normally. Keep that watcher running while you work. Do
not start a second watcher or manually relaunch the debug app. Press `Ctrl-C`,
or quit the app, to stop it.

### Development cache retention

Web packaging keeps the current snapshot and the most recently used alternative.
macOS does the same for each helper profile and the native Cua SDK. Recently used
snapshots get two minutes of grace for concurrent builds. The next successful
packaging pass can reclaim them. Signing identities, SDK sources, the Cua build
directory, installation backups and app data are outside these limits.

The macOS watcher has a **20 GiB soft limit** for local development builds.
It counts `target/debug`, Web snapshots, debug helpers, Cua SDK snapshots and
the Cua build directory. Shared hard links count once. The watcher skips custom
Cargo directories. Release bundles, backups, toolchains and app data are outside
the budget.

After a successful build, including a daemon-only update, the watcher waits
for 20 seconds of idle time. Checks run in the background at most once every
10 minutes after a successful check. A busy Cargo lock delays the check by a
minute. Above the limit, cleanup aims for 80% of the limit (16 GiB by default).
It takes the oldest completed Launcher incremental caches first, keeping the
four newest per crate name and everything from the last 24 hours. If needed it
also removes old, superseded library objects with no references in this debug
directory. The watcher reports any excess it cannot safely reclaim.

Preview with `python3 -B scripts/prune_debug_objects.py --budget`. Add
`--apply` to run the same policy immediately. Set
`LAUNCHER_BUILD_CACHE_LIMIT_GIB` to a positive whole number before starting
the watcher to change the limit. Set it to `0` to disable budget cleanup,
for example if you keep old binaries outside the debug directory for debugging.
Snapshot retention during packaging remains independent of this setting.

The embedded browser and experimental computer-use integration are currently
macOS-only. On Linux and Windows the browser reports that it is unavailable,
while the computer-use UI and runtime stay disabled.

Windows needs the MSVC toolchain (Visual Studio Build Tools with the C++
workload and the Windows SDK) so Cargo can link and so the resource compiler
is available for the executable's icon and version block.

## Linux bundle

To produce a distro-compatible release archive with the desktop and daemon
binaries, desktop entry, icon, and license:

```sh
./scripts/bundle-linux.sh
```

The archive is written under `target/release` with an install-prefix layout
(`bin/` and `share/`) beneath one versioned directory. It intentionally does
not bundle system graphics libraries; distribution packages should declare
those runtime dependencies normally.

`scripts/install-linux.sh` installs that archive into `~/.local`. Point it at
a local build:

```sh
LAUNCHER_BUNDLE_PATH=target/release/launcher-<version>-<target>.tar.gz \
  sh scripts/install-linux.sh
```

[docs/linux.md](docs/linux.md) documents both paths for users.

## Windows bundle

To produce the portable archive and the installer, on Windows:

```sh
bun scripts/bundle-windows.ts
```

Both land under `target/release`. The zip holds the two executables side by
side beneath one versioned directory — the layout Launcher needs to find its
daemon — and the installer is built from
[`resources/windows/launcher.iss`](resources/windows/launcher.iss), so Inno Setup 6.3
or newer must be installed (`choco install innosetup`) — the architecture
gate uses identifiers added in 6.3. Set `WINDOWS_CERTIFICATE`
(base64 `.pfx`) and `WINDOWS_CERTIFICATE_PASSWORD` to Authenticode-sign them;
without those the script packages unsigned binaries and says so.
[docs/windows.md](docs/windows.md) documents installing for users, and
[RELEASING.md](RELEASING.md) the signed update feed.

## Making changes

- Before starting work on anything larger than a bug fix, open an issue and
  discuss the proposal first.
- Keep changes focused and follow the existing Rust and GPUI conventions.
- Keep filesystem, process, network, and other blocking work off the UI thread.
  Rendering and row-building paths must read data already held in memory.
- Keep long collections virtualized and per-frame work proportional to visible
  content.
- Make every mouse control keyboard-operable, preserve visible focus, honor
  reduce-motion settings, and do not communicate state with color alone.
- Prefer provider-neutral behavior when a change applies to every agent, while
  preserving provider-native event order and session semantics.
- Add or update tests for behavior that can be verified without the UI.

## Checks

Run the focused checks relevant to your change, then run the full baseline
before opening a pull request:

```sh
cargo fmt --package launcher --package launcher-protocol --package launcher-client --package launcher-core --package launcher-daemon -- --check
cargo check
cargo test
bun run protocol:check
bun run --filter @launcher/client check
bun run --filter @launcher/client test
```

When a Rust wire type changes, run `bun run protocol:generate` and commit the
updated files under `packages/launcher-client/src/generated`.

For user-visible changes, wait for the watcher to report a successful rebuild
and validate the freshly relaunched app. Include screenshots or a short
recording in the pull request when they make the result easier to review.

## Pull requests

Use the [pull request template](.github/pull_request_template.md) and write
your responses in your own words.

- Explain the problem and the chosen solution.
- List the checks you ran.
- Call out known limitations or follow-up work.
- Link the related issue, if one exists.

### AI policy

- **Disclose all AI usage.** In your pull request description or issue, name
  each tool you used and explain the extent of its involvement.
- **Understand the entire change.** You are responsible for the code you
  submit and all actions taken, including those performed by AI tools. Take
  time to review and verify the work before submitting it.
- **PR descriptions and comments must not be LLM generated.** Write them
  yourself, in your own words. PRs with obviously LLM-generated descriptions
  or comments will be closed immediately without review. This is especially
  important when submitting multiple PRs in a short period. A PR may be
  reopened once the text is corrected.
- These requirements also apply to issues, though enforcement is less strict.
- There is no vouching system at this time, though one may be added in the
  future.

AI-assisted contributions are welcome. This policy aims to prevent low-effort
submissions and preserve Launcher's standards for code quality, performance, and
maintainability.

## License

By contributing, you agree that your contribution will be licensed under the
[GNU General Public License v3.0 only](LICENSE).
