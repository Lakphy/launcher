# Shared terminals

On macOS, open **Terminal** in the right panel or use `/terminal`. The shell
starts in the selected workspace on the Unix machine running Launcher’s daemon.
This also applies when the daemon runs on the same Mac. Ghostty is embedded in
Launcher. Linux and Windows desktops use the Alacritty renderer. Both
renderers consume the same daemon connection, replay and input lease. A
Windows client can use a Unix daemon's terminal. No separate terminal app,
SSH command or tmux installation is needed.

## Working across devices

- In the desktop right panel overview, choose **Find terminals in this workspace**.
  Web and mobile expose the same workspace directory. Match the short terminal
  ID to pick the right shell.
- A new viewer takes input if nobody owns it. Otherwise it starts read-only.
  **Take control** transfers input and resize together. The former controller
  continues to see output. A read-only viewer cannot stop or pin the shell.
- Switching tabs preserves the emulator. Closing the tab detaches the view.
  After the last viewer disconnects, the default retention period is 10 minutes.
  **Keep alive** disables this timeout for that shell. An active job, including
  a detached job, can delay a daemon update.
- **End process** stops the shell for everyone after confirmation. A normal
  `exit` also releases its active-process count. Exited shells keep a bounded
  output tail for up to 10 minutes and can be evicted earlier under pressure.
- A daemon restart ends its PTYs. This includes quitting Launcher when it owns
  the child daemon. Keep a separately managed daemon running for handoff
  while the desktop app is closed. Reconnecting never silently starts a new
  shell in place of a lost one.

## Opening terminal links

Desktop and Web route recognized terminal links through the same workspace
handler as conversation links. On iOS the native view forwards Ghostty's
user-activated links. On Android select the text and choose **Open link**.
The mobile terminal also accepts a pasted path or URL in its **Open link**
field. A relative location is resolved by the daemon against the terminal
directory. Loopback URLs follow the [preview rules](daemon-workspace.md#isolated-development-previews).

## Transport

The version 9 handshake advertises `terminalV2` on Unix daemons. The terminal
ID occupies the request's session ID slot. A distinct runtime ID identifies
the process. Clients subscribe before creating or attaching. The directory
is scoped to the original workspace path, even after a shell changes directory.

```text
macOS Ghostty / Web / mobile
    │  createTerminal, attachTerminal, writeTerminal, resizeTerminal
    ▼
authenticated Launcher WebSocket → daemon terminal registry → PTY → shell
    ▲
    │  terminalAttached → replay → terminalReady → live output / exit
    └──────────────────────────────────────────────────────────────────
```

Each terminal retains the latest 512 KiB or 4,096 PTY reads in memory,
whichever limit comes first. The registry holds up to 64 entries. Terminal
bytes go only to attached connections and stay out of task history.
Anyone with full access to the daemon can list and take control of a shell.
The single writer prevents simultaneous input by cooperating clients.

The resume cursor counts complete PTY reads accepted by this emulator.
A batch includes the first and last sequence numbers. Replay suppresses common
VT queries, notifications and clipboard operations. Live bytes are unchanged.
Clients ignore input during recovery. If a subscriber falls behind, it can
reattach using the same connection. When output has expired the view resets,
shows a warning and renders the remaining bytes. This is a rolling history,
so a full-screen application may need a redraw after a gap.

Legacy daemons support only open, write, resize and close. Closing their tab
ends the shell. A current daemon advertising host workspace operations
without `terminalV2` has no shared terminal backend. This includes Windows
hosts. Clients leave the terminal unavailable and never launch a shell on
the viewing device. Do not infer terminal support from the client OS.

## Apple builds and checks

The [macOS build](../scripts/build-ghostty.sh) and the [Expo iOS module](../patches/expo-libghostty@0.8.1.patch)
use the same [verified inputs](../scripts/ghostty-apple.sh). The script caches
libghostty-spm 2.2.2026121401, its matching GhosttyKit archive (Ghostty
`e92100b9874c`), and DisplayLink 3.0.1 in `.launcher-cache/ghostty`. It
checks each archive against its SHA-256 before extracting it. The iOS module
uses the upstream software Return key handling. Both platforms deny
terminal-initiated clipboard access and ask for confirmation when Ghostty
flags a user paste as unsafe. See [third-party notices](../resources/terminal/THIRD-PARTY-NOTICES.txt).

On macOS, `bun install` prepares the iOS sources for CocoaPods. After changing
the pinned versions or shared Swift files in an existing install, rerun
`node node_modules/expo-libghostty/scripts/download-xcframework.mjs`.
The desktop build works independently of the mobile install.

Release builds and CI require Ghostty. Debug builds can use
`LAUNCHER_GHOSTTY=off` for the alternate renderer or `LAUNCHER_GHOSTTY=required`
to insist on Ghostty. The default debug build can fall back when a download
is unavailable. Hash or compile failures fail the build.

```sh
cargo test --locked -p launcher-core --lib terminal
cargo test --locked -p launcher-client --lib terminal
cargo test --locked -p launcher --lib terminal::
zsh scripts/build-ghostty.sh --test
bun run protocol:check
```

The Swift check uses a hidden AppKit window and needs a macOS user session.

## Web and Android engines

The Web renderer loads [Launcher's WASM](../apps/web/src/lib/ghostty-vt.wasm)
explicitly. The WTerm patch disables its stock fallback. Android uses the
headers and font from `expo-libghostty`, with the two static libraries from
[`android-vt.tar.gz`](../resources/terminal/android-vt.tar.gz). CMake checks
the archive hash before extracting the arm64-v8a and x86_64 libraries.

The two engines have different interfaces. Web uses WTerm 0.6.1's Ghostty
1.3.1 with its WASM compatibility patches. Android uses Ghostty
`b0947378349e`. Both apply the same [cursor page ownership fix](https://github.com/ghostty-org/ghostty/commit/e257bb45e6d4d61c14eacdc717be89c6110f99ff)
through [the backport script](../scripts/patch-ghostty-vt.py). Remove the
backport for each engine once its upstream source contains that change.

Ordinary app builds use the checked-in artifacts. To rebuild them on Linux
or macOS, use Zig 0.15.2, Python 3 and Android NDK r27b. The script checks
source hashes and uses a temporary Zig cache.

```sh
export ANDROID_NDK_HOME=/path/to/android-ndk-r27b
bash scripts/build-ghostty-vt.sh
bun run --filter @launcher/web test
```

When changing the Android archive, update the SHA-256 in the
[Expo patch](../patches/expo-libghostty@0.8.1.patch), run
`bun install --frozen-lockfile`, then rebuild both Android ABIs. On macOS,
use a host SDK supported by Zig 0.15.2 for its build-time tools.
