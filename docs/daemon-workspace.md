# Working with a daemon

A Launcher client connects to one daemon at a time. Several devices can
share that host. A project path, task, terminal, provider configuration or
approval belongs to the connected host. A path received over the protocol
must never be probed against the file system of the viewing device.
See the [task and regression matrix](daemon-workspace-audit.md) for all
18 work items, test locations and open hardware checks.

## Where work happens

| Action | Daemon | Client |
| --- | --- | --- |
| Choose a project or file | Resolves host roots, aliases, hidden entries, pages and workspace boundaries. Creates or reuses the catalog entry. | Shows the host picker and the result of the latest request. |
| Edit | Reads the complete text and checks the target and content version on write. Stores one separately versioned draft per canonical file. | Opens the built-in editor. Offers to restore or discard a host draft and keeps unconfirmed changes in memory. |
| Run a task | Resolves the configured executable, applies the effective options and owns the runtime, queue and pending approvals. | Submits intent, observes the runtime and replies to a specific request. |
| Change Git state | Verifies the checkout, branch, index, push destination and any files selected for automatic staging or discard. Preserves a receipt when a local commit completes and its push fails. | Shows the affected paths, requests fresh confirmation on conflict and offers push-only retry. |
| Use a terminal | Owns the PTY and the replay buffer on supported hosts. | Renders the stream, acquires input control and distinguishes detach from close. |
| Use Computer Use | Checks the development build, host tools, desktop and grants. Executes on the daemon machine. | An authorized development client can start, view or stop that same host task. |
| Manage a service | Checks other clients, active tasks, terminals and writes before maintenance. | A supervisor has a private credential for its own child. Managed instances use their separate management channel. |

Use [shared terminals](terminal.md) and [Computer Use](computer-use.md)
for prerequisites. A machine without the necessary backend should advertise
no such capability. A connection, shared directory or matching OS alone does
not confer process ownership or permission to control a desktop.

## Browsing the host on desktop

Click once to select an item. Double-click a folder to enter it. When
choosing a project, files stay visible but only folders can be selected.
Choose with no selection uses the current folder. In the composer,
Command-click toggles individual attachments and Shift-click selects a
range. Save As starts in the original file's folder and stays within the
workspace. Selecting an existing file fills in its name.

| macOS shortcut | Action |
| --- | --- |
| ⌘1, ⌘2, ⌘3, ⌘4 | Switch between icons, list, columns and gallery |
| ⌘[ and ⌘] | Go back or forward in this dialog |
| ⌘↑ and ⌘↓ | Go to the enclosing folder or open the selection |
| ⇧⌘G or ⌘L | Enter a host folder path or choose an ancestor |
| ⌘F | Filter names in the current folder |
| ⇧⌘. | Toggle hidden entries |
| ⇧⌘N | Create a folder |
| Space | Toggle the selected item's preview |
| Escape | Dismiss the current prompt or preview, then the picker |

Click a list heading to sort the full directory. File information depends
on the host. A Mac can supply Finder tags, localized kind, allocated size
and Spotlight's last-used date for the selection. The desktop can preview
small text files (up to 64 KiB) and static frames from PNG, JPEG, GIF and
WebP images (up to 8 MiB and 16 megapixels). Icons and gallery views
request image thumbnails for the visible rows in batches of up to eight.
The host scales each image to fit a 112-pixel square. Unsupported files
and links keep their icon. The selection preview is discarded when the
selection changes. The thumbnail cache is cleared on leaving the folder.

## Sending a path

Choose a daemon file or folder in the composer, or paste or drop a file
from the device. A path tag occupies the insertion point. Plain text that
happens to look like a path stays text. The message sent to the agent
contains the daemon path in that position. The agent can read the file
with its own tools and permissions.

* A regular host file or directory is referenced directly. Desktop uses
  a host challenge for an external daemon and checks file identity before
  reusing a device path. An ordinary direct directory requires no tree scan.
* A temporary host object is copied into daemon storage. A screenshot, a
  device-only file or an object without verifiable identity is transferred.
  Browsers and mobile pickers generally do not expose a verifiable host path.
* Upload and download use device dialogs where supported. The transfer
  preserves empty directories when the device API exposes them. Transfers
  currently allow up to 32 MiB and 4,096 children in 256 KiB chunks.
  While the device reads a chunk, the client keeps the transfer connection
  open. Cancelling a blocked read releases the staging area before the device
  returns. A disconnected transfer must be selected again. Drafts omit
  unfinished upload placeholders and preserve completed tags. A partial
  upload is never returned as a completed reference.
* Managed objects live under the daemon data directory in
  `attachments/<id>/`. The daemon tracks references in persistent drafts,
  queued input and messages. The orphan ledger allows a one-hour grace
  period before collection. User originals never enter that collection.

## Editing and reconnecting

Reopen a file to compare a recovered draft with the host copy. Saving a
draft does not write the checkout. Saving the file checks the version
returned on read and detects an external edit or a changed symlink target.
Save As first attempts creation. Replacing an existing file requires
confirmation of that specific version. A filesystem without hard-link
support can reject creation rather than replace another writer's file.

Keep the client open while it reports an unconfirmed write. A missing
response can mean the host has already applied the change. Reconnect,
retrieve the receipt or read back the object before retrying. Only the
daemon keeps persistent working copies, including `editor-drafts/` beside
the task database. An unsent edit can be lost on forced process exit.
Connection credentials, presentation preferences and explicit device
downloads are local. A native picker may temporarily stage a selection.
Older manual recovery files are left untouched.

## Confirming Git operations

Use the original inspection revision when submitting a commit or push.
The daemon rejects network requests without it. Ordinary commits that
include unstaged work also check the selected directory, file names and
contents and stage only the verified paths. Staged-only commits consume
the index. After a successful commit with a failed push, inspect the
destination again and retry only the push. External Git clients are outside
the daemon's write lock. Refresh the affected checkout after a conflict.

## Isolated development previews

Public links open normally. A user click on a loopback development link
can request a temporary preview. Embedded, standalone and managed daemons
all require an isolated preview site. The desktop never opens a loopback
URL directly, including when it launched the daemon itself.

1. Provide a dedicated DNS zone and wildcard TLS certificate on a separate
   site from the control UI. For example, use `*.preview.example.net` when
   the control UI is on a different registrable domain. Do not serve
   control APIs or share authentication cookies on the preview site.
2. Set `LAUNCHER_PREVIEW_DOMAIN=preview.example.net` and
   `LAUNCHER_PREVIEW_PORT=41780` in the daemon or manager environment.
   The optional ingress binds only to `127.0.0.1` on that port. Leave
   both unset to disable remote previews.
3. Forward HTTPS for the wildcard site to that loopback listener using
   HTTP/1.1. Preserve Host, Origin, path and WebSocket upgrades. Disable
   caching and request URL logging on this route. The first URL contains
   a single-use ticket.
4. Click a host URL such as `http://localhost:5173/app`. The unique origin
   exchanges the ticket for a host-only cookie. The grant lasts up to ten
   minutes and ends when the owning connection closes. Closing a Web popup
   also requests revocation. Opening a link again issues a new ticket.

The proxy accepts GET, HEAD and same-origin WebSocket upgrades for hot
reload. It supports loopback HTTP and trusted HTTPS services on explicit
ports above 1023. Launcher listener ports are excluded. Applications that
require cookie authentication, non-local redirects, POST requests, an
untrusted server certificate or service workers may not work. Configure
development servers to use relative asset and WebSocket URLs. The proxy
does not rewrite scripts. Closing a preview never stops the application.

## Compatibility and verification

The wire version remains 9. Check the capabilities on the current Hello.
The host picker requires `hostWorkspace`. Daemons advertising `hostFilePicker`
also provide sorted directory pages with host timestamps, sizes, file kinds,
links, common locations and breadcrumbs. The separate `inspectPickerItem`
request returns optional storage and platform metadata for one selection.
On macOS this includes Finder tags, the localized kind and Spotlight's last
use date when available. The read-only `pickerThumbnails` operation returns
one base64-encoded BGRA frame or null per name, in request order.
Cursors are single-use and expire after 60 seconds.
The scoped picker stays inside the workspace, including
when following links or creating a folder. Saving a copy checks the original
file's identity before offering or accepting an overwrite. Older clients
can keep using `browseDirectoryPage` and `saveAs`.

Editor writes require `versionedFiles`, drafts require `editorDrafts`, and
transfers require `pathTransfers`.
Server-owned execution, guarded Git operations and conditional settings
advertise `daemonRuntime`, `guardedDiscard`, `guardedCommit` and
`conditionalSettings`. A current
daemon can omit `terminalV2`, `servicePreview` or `computerUseDev`.

Build all companion executables from the same checkout. The CLI delegates
to the adjacent worker and manager. These nonvisual checks use temporary
directories and local sockets.

```sh
cargo build --locked -p launcher-daemon -p launcher-manager --bins
bun scripts/test-daemon-workspace.ts target/debug/launcher-daemon-cli
bun scripts/test-daemon-runtime-e2e.ts target/debug/launcher-daemon-cli
bun scripts/test-daemon-transfers-e2e.ts target/debug/launcher-daemon-cli
bun scripts/test-mobile-daemon-e2e.ts target/debug/launcher-daemon-cli
bun scripts/test-web-git.ts target/debug/launcher-daemon-cli
bash scripts/test-daemon-wss.sh target/debug/launcher-daemon-cli
# Optional local stress and simulated latency checks require the ws package.
LAUNCHER_WSS_STRESS=1 LAUNCHER_WSS_STRESS_ROUNDS=3 bash scripts/test-daemon-wss.sh target/debug/launcher-daemon-cli
LAUNCHER_WSS_NETWORK=1 bash scripts/test-daemon-wss.sh target/debug/launcher-daemon-cli
```

The workspace script uses two connections for shared drafts, version checks,
Save As, directory transfer and preview revocation. It then races eight
writers against the same file and draft revisions. Pass an older CLI as a
second argument to include the optional catalog and attachment migration.

The runtime script requires POSIX. It runs the Launcher Pi driver against a
local RPC fixture that records the exact prompt and reads the named file.
It also starts a real PTY. The transfer script checks byte counts, names,
ownership, cancellation, disconnects and the exact size and entry limits.
The mobile script runs the app's TypeScript modules under Bun and restarts
the worker at the same address. It does not launch a native mobile UI.

## Local verification record

Verified on 2026-12-23 against the working tree based on `f742f69`, on
macOS 27.3 arm64 with Rust 1.97.0 and Bun 1.4.5. The desktop and daemon test
builds included development features. The Web production build excluded
the Computer Use control. These are local results for this checkout.

| Check | Result |
| --- | --- |
| Rust workspace | `cargo test --locked --workspace --no-fail-fast` passed 1,593 tests, with 36 ignored and no failures |
| Managed update | The isolated test predecessor and 0.5.5 completed 13 checks with 1,000 sessions. The checks covered a failed switch, rollback, a successful update, restart and offline repair. |
| Packaging | Debug desktop and worker launched under the dev watcher. The signed app passed deep, strict verification. |
| Type checks and nonvisual client tests | Shared SDK 151 passed, Web 287 passed, mobile 200 passed |
| Standalone worker | Three runs, each with 50 pages of 200 entries. The largest serialized page was 44,749 bytes. First pages took 10–12 ms. Each run accepted 50 writes and rejected 350 stale attempts from eight writers. |
| Runtime, transfers and mobile modules | 9 runtime groups, 13 transfer groups and 9 mobile groups passed against isolated daemons. |
| Interactive checks | macOS host picker and Web project, upload, path tags, editor conflict recovery, download, terminal and Git. See the [test record](daemon-workspace-audit.md#本机端到端复测). |
| Version handoff | The current worker opened an isolated 0.3.8 catalog and attachment draft and rejected a stale overwrite of its upgraded path tag. Online update from 0.3.8 refused a database migration count change from 5 to 6. |
| Managed worker | WSS identity, token rotation, restart and preview checks passed. After 3,000 abrupt disconnects the worker still answered requests. The latency test completed 6,000 calls over eight connections with simulated 40 and 100 ms round trips. |
| Nested Git worktrees | Nine checks passed including concurrent writes, same-size changes, late files and retrying only a push |
| Non-Ghostty desktop | 11 terminal tests passed with `LAUNCHER_GHOSTTY=off` on macOS |
| Computer Use | Bundled helper and REPL smoke check passed with 54 native methods. No user desktop was controlled. |
| Native dependencies | Locked installation, clean package patch application and Swift parsing passed. Rebuild the mobile native app to use changed native modules. |

The clients and workers ran on a single Mac over loopback. The time
measurements do not represent WAN latency. Native mobile UI, Linux and Windows
hosts, wildcard TLS deployment, a live model and remote desktop control still
need separate verification. Mobile unread reminders are
in-app only. Task completion and unread metadata are saved separately, so a
host crash between writes can leave a stale indicator. OS picker temporary
files may survive force termination. The Web folder picker depends on the
browser's directory capabilities.
