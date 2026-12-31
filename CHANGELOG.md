# Changelog

All notable changes to Launcher. This file is the **source of truth for the release
notes shown in the in-app updater**: [`scripts/release.ts`](scripts/release.ts)
extracts the section whose heading matches the version being released
(`MARKETING_VERSION`) and publishes it next to the update, so Sparkle shows it in
the update prompt.

Format follows [Keep a Changelog](https://keepachangelog.com). Add a new
`## [<version>]` section at the top for each release, matching the version you
set in the Xcode project.

Write release notes for the final product users receive, not the development
history. When a feature is still unreleased, fold its fixes and refinements into
the original feature bullet instead of adding separate entries for them.

## [unreleased]

## [0.7.8]

- Keep inline tags for attachments, `@` file mentions, skills, and slash commands visible after sending a message and when reopening a conversation.
- Preview tags and open files from sent messages with the mouse or keyboard. Search and copy still use the original text, including full file paths.

## [0.7.7]

- Fix double-click and triple-click word/paragraph selection across the composer and chat transcript with native macOS CJK word segmentation and unit-granularity drag extension.
- Render pasted files, images, folders, slash commands, skills, and `@` file mentions as flat, color-coded inline tag pills with hover previews and one-click removal.
- Distinguish prompt-start slash commands from mid-prompt inline skills in autocomplete, semantic tags, and provider skill submission.
- Upgrade `@` file mentions with workspace-relative paths by default, live `@/` and `@~/` absolute directory browsing, and an arbitrary-location file/folder picker.

## [0.7.6]

- Hide inline remote tracking branches on Git repository cards and reveal the upstream branch on hover.
- Add a detailed branch selector when clicking a branch on Git repository cards, showing branch name, 6-character commit ID, latest author, and last updated time with search and branch switching across single and nested repositories.
- Replace the composer footer branch button popover with the interactive Git repository card overlay, supporting nested branch switching and repository actions.

## [0.7.5]

- Distinguish database replacement from managed instance mismatches on reconnect, add keep-alive heartbeats for remote standalone daemons, and switch reconnect monitoring to event-driven wakeups.
- Isolate desktop transfers, previews, autocomplete, usage, and quota updates per connection, and keep device preferences synchronized across windows.
- Extend store identity verification and per-server isolation across the shared client SDK, Web, and mobile apps, including unified reconnect handling, image caches, preferences, and runtime state.

## [0.7.4]

- Launcher checks the identity of a reconnecting server before sending pending edits, drafts, or deletions.
- Task notifications now open the matching task on the server that sent them. Delayed Git, terminal, and file responses from an old connection can no longer replace newer results.
- Quitting or installing an update now checks for unsaved work across open tasks, including background editors and pending file transfers.

## [0.7.3]

- Browse files on the connected host in icon, list, column, or gallery view. Filter by name, sort by file details, and press Space to preview images and text.
- Select multiple attachments, create folders, and save copies within the workspace with confirmation before replacing an existing file.
- Improved keyboard navigation, screen reader labels, and font scaling across desktop controls, including the file picker, settings, and provider forms.
- Reduced redraws while scrolling long conversations and streaming responses.

## [0.7.2]

- Adopted `gpui-component` (`longbridge/gpui-kit`) across the desktop interface, unifying buttons, toggles, switches, checkboxes, segmented tab bars, tooltips, skeletons, spinners, linear and circular progress indicators, alerts, tags, empty states, separators, and keyboard shortcut chips under Launcher's monochrome macOS palette.
- Hosted the main window in `gpui_component::Root` with synchronized theme, UI font size, locale, macOS sidebar vibrancy, Linux client-side window borders, and Windows WebView2 overlay occlusion.

## [0.7.1]

- Unified all desktop UI icons on Lucide 1.75px with automatic asset embedding at build time.
- Polished browser toolbar buttons (macOS sizing, focus ring, and keyboard activation), host file picker list framing, and Git action icon sizing.
- Replaced the Sparkle `SUPublicEDKey` with Launcher's own Ed25519 public key.

## [0.7.0]

- Launcher now builds on the official GPUI 0.3 release. On macOS, menus, popovers and the command palette draw over the built-in browser and terminal instead of hiding the page, and keyboard focus moves cleanly between them and the rest of the window.
- App, browser and terminal shortcuts keep working while a page or terminal has focus, including terminal pane navigation, resizing, zoom and font size, while pages and shells keep their own editing keys.
- On Windows, the built-in browser runs as a native WebView2 window and shows a snapshot of the page while a menu is open over it.
- Long lists in the sidebar, usage page and side panel keep their full scroll range when the window or panels are resized.

## [0.6.0]

- Browse projects, folders and files on the connected daemon from desktop, web and mobile. Open file links from messages and terminals in Launcher's built-in editor.
- Paste files and images as inline path tags. Agents receive paths they can read on the host. Launcher reuses verified local files and folders, and transfers temporary or device-only items to the daemon.
- Recover drafts on another device, save a copy when edits conflict, and upload or download files through the device picker.
- Reconnect to running tasks and shared terminals on supported hosts. Pending approvals and queued messages stay with the daemon.
- Review Git changes on mobile and manage provider settings, skills and MCP servers. Launcher checks for conflicting edits before applying changes.
- Open development previews on demand through a configured preview domain. In development builds, authorized clients can use Computer Use on the daemon's desktop.

## [0.5.5]

- Fix Windows Git discard tests and add cross-platform test hygiene checks, LF checkout rules, and release test gating across macOS, Linux, and Windows.

## [0.5.4]

- Discard changes for a single file or an entire repository directly from the Git cards and Review panel on desktop and web, with confirmation prompts and unsaved-edit protection.
- Show added and deleted line counts (`+N -M`) in green and red on Git cards, the repository picker, and the web repository bar instead of file counts.

## [0.5.3]

- Find active subagents and background processes in the right panel. Choose **More** beside Subagents to browse current and past runs, check their status and read their output.
- On desktop, Git cards show the main repository or all your pinned repositories. Expand the card to see every repository. Opening a tool leaves its tab free of the Git card.
- Copy task and provider thread IDs from Session info. Review remembers its own width without resizing the rest of the right panel.
- Release the diagnostics log on shutdown so Windows can read the completed log immediately.

## [0.5.2]

- Trace slow or missing replies from the desktop to the provider and back using local diagnostics. Logs distinguish queue delays, provider response times and storage failures without recording conversation text by default.
- Diagnose connection drops, failed quota checks and interrupted updates with clearer error categories and retry information.
- Fix a problem on web and mobile where a malformed response from the daemon could leave a request waiting indefinitely.

## [0.5.1]

- Clear already delivered follow-ups from the queue when reopening older conversations or reconnecting, so Launcher won't send them again.
- Keep earlier replies visible when you send a follow-up while the agent is working. Each reply now has its own collapsible activity and timing on desktop, web and mobile.
- Keep Codex replies in one message when a blank reasoning update arrives mid-sentence.

## [0.5.0]

- Keep follow-up messages in sync across desktop, web and mobile. If the agent cannot confirm delivery, Launcher keeps the message for review so it won't run twice automatically.
- Restore pending approvals and questions when you reconnect, and dismiss them when the agent withdraws the request.
- Keep model lists and quota readings separate when you use multiple configurations of the same provider.
- Show the start of a reply sooner and keep long conversations responsive by loading large tool results on demand.
- Keep Codex replies together when parallel subagents run tools or send updates mid-sentence.
- Inspect subagent progress on desktop, web and mobile, stop individual tasks when supported, and reopen their details and full recorded output after restarting Launcher.
- Brighten the glass tint in light mode and deepen it in dark mode on macOS.

## [0.4.9]

- Redesign the Quota page with smooth curves, multi-series gradient fills, clock-aligned axis ticks, an interactive crosshair with X/Y axis pointer badges, segmented time-range controls, and interactive series cards showing both exact reset times and remaining countdowns.
- Widen the new-task Git repository card to match the composer, expand repository lists directly without inner scrollboxes, and support persistent repository pinning in both the greeting and right sidebar.
- Move the right sidebar's quick-open tools into a compact horizontal row above the Git repository card and remove the redundant daemon terminal finder footer.

## [0.4.8]

- Fix a terminal memory issue when clearing scrollback on macOS, iOS, Android and the web. On macOS and iOS, terminal programs can no longer read or overwrite the clipboard, and Launcher asks before pasting text that could run commands immediately.
- Keep the scrollbar stable when resizing a long conversation and limit the work needed to display complex math.
- Update local database storage, secure daemon connections and agent integrations. Existing conversations and settings are preserved.

## [0.4.7]

- Hide Git controls in ordinary folders and clear saved worktree choices when a folder has no Git checkout. Folders containing repositories still offer change review for those repositories.

## [0.4.6]

- Remove automatic Git snapshots, per-turn file summaries, and the option to edit a previous message and roll back its changes. Tasks can run in ordinary folders without a Git warning. Git review and conversation forks remain available.
- Protect pending saves when quitting Launcher. When the desktop app manages the daemon, it keeps local recovery copies of unsaved input and file edits if it cannot confirm a save.

## [0.4.5]

- Keep queued follow-ups when a task finishes during a save or fails to start. Cancelled messages stay cancelled after disconnecting.
- Restore pending approvals and questions after reconnecting to an updated daemon. When several requests arrive together, answering one reveals the next.
- Keep draft saves responsive while Git finishes a checkpoint and protect saved conversations when task details cannot be read.
- Apply an early Stop request to the intended Codex turn, even when Codex has yet to report that the turn started.
- On macOS and Linux, finish reading the agent's final output without waiting for background tools to exit.

## [0.4.4]

- Reconnect to a task and read its latest reply while Launcher finishes saving the Git checkpoint. The list of changed files refreshes when the checkpoint is ready.
- Keep queued messages moving when the sending device disconnects, even if another device retries a message that Launcher already accepted.
- Skip unnecessary Git checks outside repositories and stop waiting indefinitely for stalled Git filters or helpers.
- Protect rollback points from late requests and report unreadable checkpoints before reverting files.

## [0.4.3]

- Protect drafts edited on multiple devices. With an updated daemon, Launcher keeps the newer draft and saves conflicting unsent text in `draft-recovery/` beside the daemon database.
- Keep the message and attachments available when starting a task fails, and keep mobile drafts separate when switching hosts.
- Check for changes on disk before saving an edited file. Keep unsaved edits when switching tasks or when a save cannot be confirmed.
- Keep Git lookups responsive in large or slow repositories and prevent expired queued operations from running later.
- Reconnect to the running desktop daemon after a connection drops and restore terminal tabs without starting duplicate shells.
- Send large terminal pastes in smaller chunks and report interrupted input so you can check the command before continuing.

## [0.4.2]

- Fix a macOS freeze that could interrupt draft saves and delay quitting after leaving built-in terminals open through many Git operations ([#8](https://github.com/Lakphy/launcher/issues/8)).
- Keep repeated Git branch queries, autocomplete requests, and draft saves from piling up when the daemon is slow.
- If the bundled daemon does not confirm a draft save before quit, Launcher tries to save a private recovery copy in `draft-recovery/` beside the local database. You can copy unsent text from the JSON file after restarting.

## [0.4.1]

- Add split panes (`Cmd+D` / `Cmd+Shift+D`, spatial navigation, zoom, drag dividers), trackpad pinch-to-zoom, and full macOS Ghostty word, scroll, and prompt shortcuts to the standalone Terminal page.
- Support drag-to-reorder tabs, collapsible colored tab groups with inline renaming, and middle-click close on top tabs.
- Move the terminal status and control bar to a compact bottom strip with icon actions.
- Show the Git repository card in the right sidebar on empty task views as well, and remove the redundant workspace terminal list from the right-panel overview.

## [0.4.0]

- Embed Ghostty on macOS with daemon-managed terminal sessions that can be discovered, resumed, pinned, and handed off across desktop, web, and mobile clients.
- Add a standalone tabbed Terminal page to the home sidebar with a top tab bar, directory picker, tab and screen shortcuts, font zoom, and in-place shell restart.
- Ship the managed Launcher daemon CLI with remote updates and recoverable sessions.
- Align desktop and web Git workflows with daemon-guarded repository writes and improved Windows checkout handling.
- Improve provider client updates, checkpoint warnings, idle rendering, and macOS Computer Use reliability.

## [0.3.8]

- Switch projects from the redesigned new task picker or clear the selected project with one click.
- See branches, ahead and behind counts, and local changes for each repository in the new task view and chat sidebar. Fetch or pull directly from the repository list.
- Open a repository’s diff from its change counts, switch repositories in the review panel, and stage or unstage individual files. Commit staged changes and push the selected branch from the same panel.

## [0.3.7]

- Improve the reliability of Linux and Windows release checks for Claude model discovery and quota retries. This patch has no user-facing changes.

## [0.3.6]

- Restart running coding-agent providers from the model picker (`Cmd/Ctrl+Shift+R`) or Provider Settings across desktop and web without losing session state.
- Mark completed background tasks as unread with sidebar, collapsed-project, and task-switcher indicators that persist across restarts.
- Render authentic color brand icons for providers and model families across the composer, model picker, sidebar, usage, and quota views.
- Restore distinct semantic colors for status badges, alerts, destructive actions, and toast notifications in both light and dark themes.

## [0.3.5]

- Speed up repeated Git checkpoints in large repositories without changing staged files.
- Reduce memory use when reviewing large diffs and keep the desktop responsive while expanding changes or streaming command output.
- Show when provider usage data is stale and reduce repeated requests when a provider is rate-limited.
- Improve contrast between the macOS sidebar and the main content in both light and dark themes.

## [0.3.4]

- Keep the History header and its controls visible while scrolling sessions grouped by project.
- Fix the sidebar tint and prevent the pointer from reverting to the wrong shape on macOS.

## [0.3.3]

- Open Mermaid diagrams in a fullscreen viewer and pan or zoom to read dense diagrams.
- Load long transcripts with estimated heights for offscreen rows to reduce layout work when scrolling through history.
- Bundle Google Sans, Google Sans Code, Noto Sans SC, and Nerd Font symbols for consistent typography across the web interface and terminal.

## [0.3.2]

- Complete native GitHub Flavored Markdown (GFM) support: all five GitHub Alerts (`NOTE`, `TIP`, `IMPORTANT`, `WARNING`, `CAUTION`), reference-ordered footnotes, loose task lists, extended autolinks (`www.`, email), GitHub `:shortcode:` emoji expansion, YAML frontmatter tables, heading slugs, fenced `math` and backtick inline math, safe GitHub HTML (`<details>`/`<summary>`, `<kbd>`, `<mark>`, `<sup>`/`<sub>`, `<u>`, `<br>`, `<picture>`, `<div align=...>`, `<dl>`, linked images, badge rows, and theme-targeted image fragments), and expanded code syntax highlighting.
- Add pure-native offline Mermaid diagram rendering for ```` ```mermaid ```` blocks (supporting 23 diagram types) via off-thread Rust SVG layout and GPUI rasterization, with Launcher dark/light themes, keyboard-accessible Diagram/Source switching, copy feedback, and graceful syntax fallback.

## [0.3.1]

- Overhaul native Markdown typography with bundled Google Sans, Google Sans Code, and Noto Sans SC fonts, refined spacing and line heights, native task-list checkboxes, and syntax-highlighted code blocks.
- Significantly improve transcript scrolling and extreme-length conversation performance through segment-level text shaping, cached wrapped text, live-streaming block and large-table virtualization, O(1) per-row scroll indexing, LRU Markdown view eviction, and preserved sibling pane caching.
- Reduce scroll damping on the chat transcript page with a smooth velocity-weighted trackpad glide curve and larger discrete mouse-wheel steps while keeping nested scrollables isolated.

## [0.3.0]

- Rebuild the Web UI with a new StyleX design system, adding dedicated provider settings, a task switcher, an embedded terminal, favorite models, and syntax-highlighted Markdown with KaTeX math rendering.
- Synchronize locale and provider configuration changes live across desktop, web, and `launcher-daemon`, with improved usage and quota history tracking.
- Fix macOS pointer cursor resets over tooltips and layered WebView overlays, and fix IME candidate window positioning during composition.

## [0.2.0]

- Redesign provider settings into a dedicated two-column management view per coding agent, covering General, Models, Built-in Commands, Usage, Quota, Skills, and MCP servers.
- Add full create, edit, toggle, and delete management for local provider Skills and MCP servers across supported agents with lossless config preservation and secret redaction.
- Expand native slash command support across coding agents (`/compact`, `/review`, `/stats`, `/rename`, `/mode`, `/effort`, `/fork`, `/rewind`, `/diff`, `/files`, `/terminal`, `/commit`, `/branch`, `/skills`, `/mcp`, `/usage`, `/quota`, `/settings`) with provider-scoped composer autocomplete.
- Improve embedded right-panel browser memory and responsiveness with lazy WebView initialization and background LRU suspension.

## [0.1.4]

- Open the bundled Web UI from Settings → launcher-daemon and connect from a browser with a password. Web access is off by default.
- Remove the built-in skills manager from the desktop and web apps.

## [0.1.3]

- Update a provider’s CLI and refresh its available models from the desktop model picker.
- Add rotating local diagnostic logs for the desktop app and daemon to help troubleshoot provider failures, slow requests, and performance issues.

## [0.1.2]

- Include Antigravity (`agy`) transcripts, token/cost pricing, and project attribution in Usage history across Desktop and Web.

## [0.1.1]

- Remove all product analytics telemetry and the anonymous usage-sharing setting across Desktop and Web.
- Unify the monochrome macOS shell, floating canvas, titlebar, and UI design tokens.
- Fix coding-agent CLI discovery on machines with slow shell profiles.

## [0.1.0]

- Add daemon-managed account quota tracking and history across supported providers, including balances, rate-limit windows, and banked resets.
- Add Quota views in Desktop, Web, and Mobile clients with live daemon push sync and client-side localized window labels.

## [0.0.4]

- Add Google Antigravity CLI (`agy`) as a coding agent provider over ACP.
- Keep polling the daemon through brief connection resets on Windows.

## [0.0.3]

- Redesign the Launcher app icon, and export the Linux icon at 256×256

## [0.0.2]

- Give the composer native line ends: Down on the last line moves to the end of the text, Up on the first line moves to the start, and Page Up and Page Down scroll an overflowing field
- Recall earlier sent messages with Up at the start of the composer, and walk back toward the current draft with Down
- Move project history actions onto their own label row, and inset the macOS traffic lights evenly from the window edges

## [0.0.1]

- First Launcher release. This is a modified version of Waku. Projects and settings live in Launcher's own directories, separate from a Waku install.

## [0.1.20]

- Support the OpenCode 2.0 release, which now installs as `opencode`: OpenCode runs on its shared background service, OpenCode 2 beta and OpenCode 1 tasks continue as OpenCode tasks, and OpenCode's free models work in Launcher tasks
- Fix rewinding or branching an OpenCode task after steering it mid-turn, which forked OpenCode's conversation at the wrong turn
- Fix OpenCode tasks going silent when the OpenCode service restarts; a turn it interrupted now continues in place once the service is back
- Fix Cursor model discovery and options so the pickers list every model the Cursor CLI advertises, with its reasoning effort, fast mode, and context window
- Show the release version in Claude model names, such as Opus 4.6 (1M context), in the model picker and composer
- Make the project picker searchable and scrollable, keeping long project lists reachable with the new-project and no-project actions pinned below
- Fix Pi sessions failing to start with "Could not initialize Pi" when Pi is slow to load extensions
- Keep long user messages compact: they scroll inside their bubble with edge fades instead of taking over the transcript

## [0.1.19]

- Render inline and block LaTeX math in Markdown, with a Copy Expression action and a setting to show the source
- Fix OpenCode 2 context usage to reflect the latest request instead of cumulative session totals, and cap the meter at 100%
- Clear model search when selecting a provider or Favorites tab
- Make loading spinners smoother with animations at up to 60 FPS

## [0.1.18]

- Fix Codex session forking
- Add OpenCode 2 support, add reasoning effort option for both OpenCode and OpenCode 2
- Fix memory usage for long-running sessions

## [0.1.17]

- Fix the OpenCode Resume list showing only sessions started outside a git checkout; it now lists sessions from every project
- Hold Claude's turn open while it waits on background work

## [0.1.16]

- Import and continue conversations started in agent CLIs with `/resume` or the command palette across every provider, in both Launcher and Launcher Web
- Linux: add signed in-app updates with clean relaunch and automatic rollback
- Copy Launcher task IDs and agent CLI thread IDs from task info or the command palette
- Keep each response's actions and changed-file summary after its final tool activity
- Keep the selected task visible when navigating the sidebar
- Let nested transcript and command-output scrollers hand wheel gestures to the page only at their boundaries
- Keep multiline background-work titles on one line in summaries and panel headers

## [0.1.15]

- Codex thread goals: type /goal to set a persistent objective the task keeps pursuing — before or after the first message — with its autonomous pursuit streaming into the transcript, a status chip showing live budget or elapsed time, and a dialog to edit, pause, resume, or clear the goal (also in Launcher Web)
- Discover provider-native slash commands and skills from installed agent CLIs, including multiline YAML descriptions
- Add reasoning effort selection for Grok
- Reconnect remote daemon sessions automatically after connection interruptions
- Fix Command/Ctrl+Enter steering after a provider response starts streaming
- Fix transcript file links on Windows
- Fix OpenCode dropping the first streamed event and hanging during cancellation on Windows

## [0.1.14]

- Group sidebar tasks by project or update date, order them newest or oldest first, and collapse sections
- Find in page: Search the full transcript by keywords using cmd-f or ctrl-f
- Switch between recent tasks with Ctrl+Tab and Ctrl+Shift+Tab
- Carry the current access mode into new tasks and remember it between launches
- Fix OpenCode access-mode permissions and restore pending permission prompts when resuming sessions
- Show Codex file reads, listings, and searches as file activity instead of raw commands
- Keep long panel and background-work titles on one truncated line
- Increase the minimum UI text size for better legibility

## [0.1.13]

- Add Vercel Fx support
- Support DeepSeek Harness 0.1.1 without opening its web UI
- Collapse earlier activity groups when a running turn moves on to newer transcript output

## [0.1.12]

- Invoke Codex, Pi, and Oh My Pi skills with their native syntax
- Stream live output from Claude background tasks
- Steer the oldest queued follow-up with Command/Ctrl+Enter in an empty composer
- Fix model and reasoning option selection for Cursor
- Fix npm-installed provider detection on Windows
- Fix daemon terminal sessions hanging during shutdown
- Exclude copied history from forked Codex sessions from usage totals
- Keep separate Codex reasoning sections on separate lines

## [0.1.11]

- Highlight Markdown in the file editor, and toggle between source and a rendered preview
- Add UI and code font size settings
- macOS: Add "Open in.." button to open project folder in selected application

## [0.1.10]

- Add Kimi Code support
- Add Oh My Pi support
- Fix markdown table rendering

## [0.1.8]

- Fix `PATH` resolution on Windows

## [0.1.4]

- Fix text selection in diff view

## [0.1.3]

- Pin Codex and Claude commit message generation to cheap models: gpt-5.6-luna and claude-4.5-haiku
- Animate sidebars
- Render provider file edits as inline diffs in the transcript
- Fix claude task title generation

## [0.1.2]

- Fix regression: user bubble should fit its content width

## [0.1.1]

- Give nested Markdown the full message width
- Cap composer height and scroll overflow with an overlay scrollbar
- Keep drag-selecting text past the input bounds
- Fix char boundary panic when sliding the live reasoning window

## [0.1.0]

- Add standalone `launcher-daemon` and browser client
- Add Linux support (X11 and Wayland, you need to build from source for now)
- Answer agent questions directly in the composer
- Redesign queued follow-ups as composer cards with per-message steering
- Add DeepSeek agent preset selection (Standard, Code, Minimal, and Creator)
- Add Claude context window and ultracode effort options
- Add /fast command to toggle fast mode for Codex
- Show the latest activity in live transcript headers
- Add soft wrapping and keyboard copy feedback
- Add terminal overlay scrollbar and measure cell width from the font
- Restore window position, size, and display across launches
- Contain wheel scrolling in activity and command output viewports
- Smooth streaming markdown and reduce CPU usage while streaming

## [0.0.13]

- Add DeepSeek Harness provider
- Render user message as Markdown and linkify bare URLs
- Share one resident OpenCode serve per workspace across sessions

## [0.0.12]

- Inherit the login-shell environment for provider commands
- Fix model traits across provider switches
- Keep branch change counts current and include untracked files
- Normalize SIGCHLD for provider children
- Fix Grok model discovery

## [0.0.11]

- Fix provider detection for CLIs installed through shell PATH managers such as
  nvm and fnm
- Show models registered by Pi extensions
- Fix the model picker closing when entering a space in search
- Fix duplicate transcript history when resuming ACP sessions

## [0.0.10]

- Fix crash in due to IME composition
- Fix typo

## [0.0.9]

- Add OpenCode Go support in usage popover
- Fix app icon
- Fix Cursor model detection

## [0.0.8]

- Initial release
