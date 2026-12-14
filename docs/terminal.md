# Shared terminals

On macOS, open **Terminal** in the right panel or use `/terminal`. The shell
starts in the selected workspace on the Unix machine running Launcher’s daemon.
This also applies when the daemon runs on the same Mac. Ghostty is embedded in
Launcher. No separate terminal app, SSH command or tmux installation is needed.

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
ends the shell. Linux and Windows desktop builds retain the local Alacritty
terminal. The Windows daemon has no Unix PTY capability.

## macOS build and checks

The [build script](../scripts/build-ghostty.sh) checks the hashes of the
Apple sources and the macOS archive from expo-libghostty 0.8.1
(libghostty-spm 1.2.11 and MSDisplayLink 2.1.0). It uses an existing verified
install when available and otherwise downloads the pinned inputs. The Swift
adapter uses an in-memory Ghostty session with bytes supplied by the daemon.
See [third-party notices](../resources/terminal/THIRD-PARTY-NOTICES.txt).

Release builds and CI require Ghostty. Debug builds can use
`LAUNCHER_GHOSTTY=off` for the local fallback or `LAUNCHER_GHOSTTY=required`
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
