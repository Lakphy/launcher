#!/usr/bin/env bun

import { $ } from "bun";
import { bundleComputerUse } from "./cua-driver";
import { DevBuildQueue, DevCacheCheck, targetForChange, type BinaryTarget } from "./dev-build";
import {
  existsSync,
  rmSync,
  statSync,
  watch,
  writeFileSync,
  type FSWatcher,
} from "node:fs";
import { join, resolve } from "node:path";

const root = resolve(import.meta.dir, "..");
const isMacOS = process.platform === "darwin";
const appName = "Launcher Debug";
const targetDir = resolve(root, process.env.CARGO_TARGET_DIR || "target");
const executableSuffix = process.platform === "win32" ? ".exe" : "";
const appPath = isMacOS
  ? join(targetDir, "debug/Launcher Debug.app")
  : join(targetDir, `debug/launcher${executableSuffix}`);
const daemonPath = join(
  targetDir,
  `debug/launcher-debug-daemon${executableSuffix}`,
);
const watchedDirectories = [
  "src",
  "crates",
  "patches",
  "assets",
  "resources",
  "locales",
  "apps/web/src",
  "apps/web/public",
  "apps/web/vite-plugins",
  "db/migrations",
  "packages/launcher-client/src",
  "scripts",
];
const watchedFiles = [
  "Cargo.toml",
  "Cargo.lock",
  "rust-toolchain",
  "rust-toolchain.toml",
  "build.rs",
  "package.json",
  "bun.lock",
  "bunfig.toml",
];
const rebuildDebounceMs = 1_000;
type HyprlandWorkspace = {
  id: number;
  name: string;
  selector: string;
};
type HyprlandContext = {
  workspace: HyprlandWorkspace;
  anchorSelector?: string;
};

$.cwd(root);

let app: ReturnType<typeof Bun.spawn> | undefined;
let rebuildTimer: ReturnType<typeof setTimeout> | undefined;
const watchers: FSWatcher[] = [];
const hyprlandRuleKeys = [
  "launcher_dev_workspace_rule",
  "launcher_dev_background_rule",
] as const;
const hyprlandSubscriptionKey = "launcher_dev_window_open_subscription";
const hyprlandLaunchArmedKey = "launcher_dev_launch_armed";
const hyprlandOwnerKey = "launcher_dev_owner";
let hyprlandRulesInstalled = false;
let hyprlandWarningShown = false;

function luaString(value: string): string {
  const bytes = new TextEncoder().encode(value);
  const escaped = Array.from(
    bytes,
    (byte) => `\\${byte.toString().padStart(3, "0")}`,
  ).join("");
  return `"${escaped}"`;
}

async function activeHyprlandContext(): Promise<HyprlandContext | undefined> {
  if (
    process.platform !== "linux" ||
    process.env.HYPRLAND_INSTANCE_SIGNATURE === undefined
  ) {
    return undefined;
  }

  const [workspaceResult, windowResult] = await Promise.all([
    $`hyprctl -j activeworkspace`.quiet().nothrow(),
    $`hyprctl -j activewindow`.quiet().nothrow(),
  ]);
  if (workspaceResult.exitCode !== 0) return undefined;

  try {
    const workspace = JSON.parse(workspaceResult.stdout.toString()) as {
      id?: unknown;
      name?: unknown;
    };
    if (
      typeof workspace.id !== "number" ||
      !Number.isInteger(workspace.id) ||
      typeof workspace.name !== "string" ||
      workspace.name.length === 0
    ) {
      return undefined;
    }
    const context: HyprlandContext = {
      workspace: {
        id: workspace.id,
        name: workspace.name,
        selector:
          workspace.id > 0 ? workspace.id.toString() : `name:${workspace.name}`,
      },
    };

    if (windowResult.exitCode === 0) {
      try {
        const window = JSON.parse(windowResult.stdout.toString()) as {
          stableId?: unknown;
          workspace?: { id?: unknown; name?: unknown };
        };
        if (
          typeof window.stableId === "string" &&
          /^[0-9a-f]+$/i.test(window.stableId) &&
          window.workspace?.id === workspace.id &&
          window.workspace.name === workspace.name
        ) {
          context.anchorSelector = `stableid:${window.stableId.toLowerCase()}`;
        }
      } catch {
        // The workspace rule still works when there is no usable anchor.
      }
    }

    return context;
  } catch {
    return undefined;
  }
}

// Hyprland normally maps a new window onto whichever workspace is active and,
// in the scrolling layout, inserts it after the focused window. Remember the
// watcher terminal as well as its workspace so background rebuilds can retain
// both the destination and the neighboring column.
const hyprlandContext = await activeHyprlandContext();

async function prepareHyprlandLaunch(): Promise<void> {
  if (hyprlandContext === undefined) return;

  const { workspace: hyprlandWorkspace, anchorSelector } = hyprlandContext;
  const [workspaceRuleKey, backgroundRuleKey] = hyprlandRuleKeys;
  const isAnotherWorkspaceActive =
    hyprlandWorkspace.id > 0
      ? `active == nil or active.id ~= ${hyprlandWorkspace.id}`
      : `active == nil or active.name ~= ${luaString(hyprlandWorkspace.name)}`;
  const code = `
    local workspace_key = ${luaString(workspaceRuleKey)}
    local background_key = ${luaString(backgroundRuleKey)}
    local subscription_key = ${luaString(hyprlandSubscriptionKey)}
    local armed_key = ${luaString(hyprlandLaunchArmedKey)}
    local owner_key = ${luaString(hyprlandOwnerKey)}
    local owner = ${process.pid}

    if _G[owner_key] ~= owner then
      if _G[workspace_key] ~= nil then
        _G[workspace_key]:set_enabled(false)
      end
      if _G[background_key] ~= nil then
        _G[background_key]:set_enabled(false)
      end
      if _G[subscription_key] ~= nil then
        _G[subscription_key]:remove()
      end
      _G[workspace_key] = nil
      _G[background_key] = nil
      _G[subscription_key] = nil
      _G[owner_key] = owner
    end

    if _G[workspace_key] == nil then
      _G[workspace_key] = hl.window_rule({
        name = "launcher-dev-workspace",
        match = { initial_class = "sh[.]launcher[.]dev" },
        workspace = ${luaString(`${hyprlandWorkspace.selector} silent`)},
      })
    end
    if _G[background_key] == nil then
      _G[background_key] = hl.window_rule({
        name = "launcher-dev-background",
        match = { initial_class = "sh[.]launcher[.]dev" },
        no_initial_focus = true,
        suppress_event = "activate activatefocus",
      })
    end
    ${
      anchorSelector === undefined
        ? ""
        : `
    if _G[subscription_key] == nil then
      local anchor_selector = ${luaString(anchorSelector)}
      _G[subscription_key] = hl.on("window.open", function(window)
        if not _G[armed_key] or window.initial_class ~= "dev.lakphy.launcher.dev" then
          return
        end
        _G[armed_key] = false

        local anchor = hl.get_window(anchor_selector)
        if anchor == nil or anchor.workspace == nil or window.workspace ~= anchor.workspace then
          return
        end

        local anchor_layout = anchor.layout
        local window_layout = window.layout
        if anchor_layout == nil or window_layout == nil or
            anchor_layout.name ~= "scrolling" or window_layout.name ~= "scrolling" or
            anchor_layout.column == nil or window_layout.column == nil then
          return
        end

        local desired_index = anchor_layout.column.index + 1
        local current_index = window_layout.column.index
        if current_index <= desired_index or #window_layout.column.windows ~= 1 then
          return
        end

        -- Swapping with each preceding singleton column rotates Launcher into the
        -- desired slot while preserving the order of all intervening columns.
        -- A stacked or custom-width column cannot be rotated through this API
        -- without changing its membership or sizing, so leave it untouched.
        local columns = {}
        for _, candidate in ipairs(hl.get_workspace_windows(anchor.workspace)) do
          local layout = candidate.layout
          local column = layout ~= nil and layout.name == "scrolling" and layout.column or nil
          if column ~= nil and column.index >= desired_index and column.index < current_index then
            if #column.windows ~= 1 or math.abs(column.width - window_layout.column.width) > 0.0001 then
              return
            end
            columns[column.index] = column.windows[1]
          end
        end
        for index = desired_index, current_index - 1 do
          if columns[index] == nil then
            return
          end
        end

        -- Hyprland's swap action warps the pointer to its source window. Hold
        -- mouse focus steady and restore the exact pointer position afterward.
        local cursor = hl.get_cursor_pos()
        local follow_mouse = hl.get_config("input.follow_mouse")
        if cursor == nil or type(follow_mouse) ~= "number" then
          return
        end

        hl.config({ input = { follow_mouse = 0 } })
        pcall(function()
          for index = current_index - 1, desired_index, -1 do
            hl.dispatch(hl.dsp.window.swap({ window = window, target = columns[index] }))
          end
        end)
        hl.dispatch(hl.dsp.cursor.move({ x = cursor.x, y = cursor.y }))
        hl.config({ input = { follow_mouse = follow_mouse } })
      end)
    end
    `
    }
    local active = hl.get_active_workspace()
    _G[background_key]:set_enabled(${isAnotherWorkspaceActive})
    _G[armed_key] = true
  `;
  const result = await $`hyprctl eval ${code}`.quiet().nothrow();
  if (result.exitCode !== 0) {
    if (!hyprlandWarningShown) {
      const detail =
        result.stderr.toString().trim() || result.stdout.toString().trim();
      console.warn(
        `[launcher-dev] Could not pin Launcher to its Hyprland workspace${detail ? `: ${detail}` : "."}`,
      );
      hyprlandWarningShown = true;
    }
    return;
  }

  if (!hyprlandRulesInstalled) {
    console.log(
      `[launcher-dev] Keeping Launcher beside the watcher on Hyprland workspace ${hyprlandWorkspace.name}.`,
    );
  }
  hyprlandRulesInstalled = true;
}

async function releaseHyprlandRules(): Promise<void> {
  if (!hyprlandRulesInstalled) return;
  hyprlandRulesInstalled = false;
  const code = `
    local owner_key = ${luaString(hyprlandOwnerKey)}
    if _G[owner_key] == ${process.pid} then
      for _, key in ipairs({ ${hyprlandRuleKeys.map(luaString).join(", ")} }) do
        if _G[key] ~= nil then
          _G[key]:set_enabled(false)
          _G[key] = nil
        end
      end
      local subscription_key = ${luaString(hyprlandSubscriptionKey)}
      if _G[subscription_key] ~= nil then
        _G[subscription_key]:remove()
        _G[subscription_key] = nil
      end
      _G[${luaString(hyprlandLaunchArmedKey)}] = false
      _G[owner_key] = nil
    end
  `;
  await $`hyprctl eval ${code}`.quiet().nothrow();
}

const binaries = {
  daemon: [daemonPath],
  desktop: [
    join(targetDir, `debug/launcher${executableSuffix}`),
    join(targetDir, `debug/launcher_js_repl${executableSuffix}`),
    ...(isMacOS
      ? []
      : [join(targetDir, `debug/launcher_computer_use${executableSuffix}`)]),
  ],
};
const built = new Map<BinaryTarget, string>();
let bundleGuard: string | undefined;

// Reuse only binaries produced by this watcher. Cleaning target/ or building
// another variant into the same directory must fall back to Cargo.
function fingerprint(target: BinaryTarget): string | undefined {
  const stamps = [];
  for (const binary of binaries[target]) {
    const stat = statSync(binary, { throwIfNoEntry: false });
    if (!stat?.isFile() || !stat.size) return;
    stamps.push(`${stat.ino}:${stat.size}:${stat.mtimeMs}`);
  }
  return stamps.join("/");
}

// In these macOS builds LLDB can read library line tables from the rlibs.
// Keep standalone objects for the packages that produce the actual binaries.
function libraryProfile(...libraries: string[]) {
  return libraries.flatMap((name) => [
    "--config", `profile.dev.package.launcher-${name}.split-debuginfo="off"`,
  ]);
}
const sharedLibraries = ["client", "protocol", "transport", "diagnostics"];
const desktopProfile = libraryProfile(...sharedLibraries);
const daemonProfile = isMacOS
  ? libraryProfile(...sharedLibraries, "core", "manager")
  : [];

async function compile(target: BinaryTarget): Promise<boolean> {
  console.log(`[launcher-dev] Building ${target}...`);
  const result = target === "daemon"
    ? await $`cargo build --package launcher-daemon --features dev-binary --bin launcher-debug-daemon ${daemonProfile}`.nothrow()
    : isMacOS
      ? await $`cargo build --package launcher --bin launcher --bin launcher_js_repl ${desktopProfile}`.nothrow()
      : await $`cargo build --package launcher --bin launcher --bin launcher_js_repl --package launcher-computer-use --bin launcher_computer_use`.nothrow();
  const stamp = result.exitCode === 0 && fingerprint(target);
  if (!stamp) {
    console.error(
      `[launcher-dev] ${target} build failed. Keeping the current app open.`,
    );
    return false;
  }
  built.set(target, stamp);
  return true;
}

function invalidateBundle(): void {
  if (!bundleGuard) return;
  rmSync(bundleGuard, { force: true });
  bundleGuard = undefined;
}

// Only the checkout's own macOS Debug directory is eligible for automatic cleanup.
const cache =
  isMacOS &&
  targetDir === join(root, "target") &&
  !process.env.CARGO_BUILD_TARGET_DIR &&
  !process.env.CARGO_BUILD_BUILD_DIR &&
  process.env.LAUNCHER_BUILD_CACHE_LIMIT_GIB !== "0"
    ? new DevCacheCheck(async () => {
        const result = await $`/usr/bin/python3 -I scripts/prune_debug_objects.py --budget --apply`.nothrow();
        return result.exitCode;
      })
    : undefined;

async function bundle(): Promise<boolean> {
  const start = performance.now();
  console.log("[launcher-dev] Building app bundle...");
  try {
    if (isMacOS) {
      // Keep signing and publication cancellable without interrupting Cargo.
      const guard = join(
        targetDir,
        `debug/.launcher-guard-${crypto.randomUUID()}`,
      );
      writeFileSync(guard, "", { flag: "wx" });
      bundleGuard = guard;
      await $`LAUNCHER_SKIP_CARGO_BUILD=1 LAUNCHER_DEV_BUNDLE_GUARD=${bundleGuard} ${join(root, "scripts/bundle.sh")} debug`;
      // A concurrent cargo clean can remove the guard without a source edit.
      if (!queue.stale && (!existsSync(guard) || !existsSync(appPath))) {
        throw new Error("The build directory changed during packaging.");
      }
    } else {
      await $`bun scripts/bundle-web.ts ${join(targetDir, "debug/resources/web-ui")}`;
      if (queue.stale) return true;
      await bundleComputerUse(
        join(targetDir, "debug"),
        join(targetDir, "debug", "resources"),
        "debug",
      );
    }
    return true;
  } catch (error) {
    console.error(
      "[launcher-dev] Packaging failed. Keeping the current app open.",
      error,
    );
    return false;
  } finally {
    invalidateBundle();
    console.log(
      `[launcher-dev] Packaging took ${Math.round(performance.now() - start)}ms`,
    );
  }
}

const queue = new DevBuildQueue({
  cache,
  valid: (target) => built.has(target) && built.get(target) === fingerprint(target),
  compile,
  bundle,
  invalidateBundle,
  async relaunch() {
    await stopApp();
    if (!queue.stopped) await prepareHyprlandLaunch();
    if (!queue.stopped) app = launchApp();
  },
});

async function stopApp(): Promise<void> {
  const waiter = app;
  app = undefined;
  if (isMacOS) {
    await $`pkill -TERM -x ${appName}`.quiet().nothrow();
  } else if (waiter?.exitCode === null) {
    waiter.kill("SIGTERM");
  }
  if (waiter?.exitCode === null) {
    await waiter.exited;
  }
}

function launchApp(): ReturnType<typeof Bun.spawn> {
  console.log(`[launcher-dev] Launching ${appPath}`);
  const command = isMacOS ? ["open", "-n", "-W", appPath] : [appPath];
  const launchedApp = Bun.spawn(command, {
    cwd: root,
    env: { ...process.env, LAUNCHER_DAEMON_PATH: daemonPath },
    stdout: "inherit",
    stderr: "inherit",
  });
  void launchedApp.exited.then(async (exitCode) => {
    if (queue.stopped || app !== launchedApp) return;
    app = undefined;
    queue.stop();
    closeWatchers();
    clearRebuildTimer();
    await releaseHyprlandRules();
    console.log("[launcher-dev] App exited; stopping the watcher.");
    process.exitCode = exitCode;
  });
  return launchedApp;
}

function clearRebuildTimer(): void {
  if (rebuildTimer === undefined) return;
  clearTimeout(rebuildTimer);
  rebuildTimer = undefined;
}

function closeWatchers(): void {
  for (const watcher of watchers.splice(0)) watcher.close();
}

function reportWatcherError(error: Error): void {
  console.error("[launcher-dev] File watcher failed:", error);
  process.exitCode = 1;
  void cleanup();
}

function scheduleBuild(path: string): void {
  if (queue.stopped) return;
  queue.change(targetForChange(path));
  clearRebuildTimer();
  rebuildTimer = setTimeout(() => {
    rebuildTimer = undefined;
    void queue.drain();
  }, rebuildDebounceMs);
}

function startWatchers(): void {
  function observe(directory: string, match?: (name: string) => boolean): void {
    const watcher = watch(
      join(root, directory),
      { recursive: !match },
      (_eventType, filename) => {
        if (!filename) scheduleBuild("");
        else if (!match || match(filename)) {
          scheduleBuild(join(directory, filename));
        }
      },
    );
    watcher.on("error", reportWatcherError);
    watchers.push(watcher);
  }

  for (const directory of watchedDirectories) observe(directory);
  observe("", (name) => watchedFiles.includes(name));
  observe(".cargo", (name) => name === "config.toml" || name === "config");
  observe("apps/web", (name) => /\.(html|json|ts)$/.test(name));
  for (const directory of [
    "apps/mobile",
    "packages/launcher-client",
    "packages/launcher-daemon",
  ]) {
    observe(directory, (name) => name === "package.json");
  }
}

async function cleanup(): Promise<void> {
  if (queue.stopped) return;
  queue.stop();
  console.log("[launcher-dev] Stopping watcher and app...");
  closeWatchers();
  clearRebuildTimer();
  await stopApp();
  await releaseHyprlandRules();
}

process.on("SIGINT", () => void cleanup());
process.on("SIGTERM", () => void cleanup());

startWatchers();
if (!(await queue.drain()) && !app && !rebuildTimer) {
  closeWatchers();
  process.exit(1);
}

console.log(
  "[launcher-dev] Watching for source changes. Daemon-only edits hot-reload without relaunching Launcher.",
);
