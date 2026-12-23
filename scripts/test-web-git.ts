#!/usr/bin/env bun
// bun scripts/test-web-git.ts [path-to-launcher-daemon-cli]
// Exercise the same Web helpers and WebSocket client as the browser. Git CLI
// calls below only prepare fixtures and independently verify the results.
import assert from "node:assert/strict";
import { execFileSync, spawn } from "node:child_process";
import { randomUUID } from "node:crypto";
import {
  existsSync,
  mkdtempSync,
  readFileSync,
  realpathSync,
  renameSync,
  rmSync,
  writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { createInterface } from "node:readline";
import { LauncherClient } from "../packages/launcher-client/src/client";
import {
  checkoutWorkspaceBranch,
  collectWorkspaceDiff,
  commitWorkspace,
  fetchRepository,
  generateWorkspaceCommitMessage,
  inspectWorkspaceBranches,
  inspectWorkspaceCommit,
  inspectWorkspaceRepositories,
  listComposerFiles,
  pullRepository,
  pushWorkspace,
  setReviewFileStaged,
} from "../apps/web/src/lib/daemon-api";

const cli = resolve(process.argv[2] ?? join(
  process.env.CARGO_TARGET_DIR ?? join(import.meta.dir, "..", "target"),
  "release",
  "launcher-daemon-cli",
));
const home = realpathSync(mkdtempSync(join(tmpdir(), "Launcher Web Git ")));
const env = {
  PATH: process.env.PATH,
  HOME: home,
  TMPDIR: home,
  XDG_CONFIG_HOME: join(home, "config"),
  XDG_CACHE_HOME: join(home, "cache"),
  XDG_DATA_HOME: join(home, "data"),
  GIT_ALLOW_PROTOCOL: "file",
  GIT_CONFIG_NOSYSTEM: "1",
  GIT_TERMINAL_PROMPT: "0",
  GIT_AUTHOR_NAME: "Web Git Test",
  GIT_COMMITTER_NAME: "Web Git Test",
  GIT_AUTHOR_EMAIL: "web-git@example.invalid",
  GIT_COMMITTER_EMAIL: "web-git@example.invalid",
};

function git(cwd: string, ...args: string[]) {
  return execFileSync("git", args, {
    cwd, env, encoding: "utf8", timeout: 10_000,
  }).trimEnd();
}

async function exercise(client: LauncherClient, other: LauncherClient) {
  const workspace = join(home, "workspace");
  const nested = join(workspace, "service");
  const origin = join(home, "upstream.git");
  const peer = join(home, "peer");
  const file = "报告 [1].txt";
  const renamed = "新 名字.txt";
  const folder = mkdtempSync(join(home, "ordinary-"));
  writeFileSync(join(folder, file), "plain file\n");
  assert.equal(await inspectWorkspaceBranches(client, folder), null);
  assert.deepEqual((await inspectWorkspaceRepositories(client, folder))?.entries, []);
  assert.deepEqual(await listComposerFiles(client, folder), [{ path: file, is_dir: false }]);
  assert(!existsSync(join(folder, ".git")));
  const child = join(folder, "child");
  git(folder, "init", "-q", "-b", "main", child);
  assert.equal(await inspectWorkspaceBranches(client, folder), null);
  assert.deepEqual((await inspectWorkspaceRepositories(client, folder))?.entries.map(r => r.root), [child]);
  assert.equal((await inspectWorkspaceBranches(client, child))?.repository, child);
  console.log("PASS ordinary folders, file mentions and nested repository discovery");

  const head = (cwd: string) => git(cwd, "rev-parse", "HEAD");
  const stage = (path: string, staged = true) =>
    setReviewFileStaged(client, workspace, nested, path, staged);
  const status = async () => {
    const repos = await inspectWorkspaceRepositories(client, workspace);
    assert(repos && !repos.incomplete);
    assert.deepEqual(repos.entries.map((repo) => repo.root).sort(), [workspace, nested]);
    const entry = repos.entries.find((repo) => repo.root === nested);
    assert(entry?.status);
    return entry.status;
  };

  // The parent deliberately has a staged change under the very same name.
  git(home, "init", "-q", "-b", "parent", workspace);
  writeFileSync(join(workspace, ".gitignore"), "service/\n");
  writeFileSync(join(workspace, file), "parent base\n");
  git(workspace, "add", ".");
  git(workspace, "commit", "-qm", "Parent");
  writeFileSync(join(workspace, file), "parent staged\n");
  git(workspace, "add", ".");
  const parentHead = head(workspace);
  const parentIndex = git(workspace, "write-tree");
  git(home, "init", "-q", "--bare", "-b", "main", origin);
  git(home, "init", "-q", "-b", "main", peer);
  writeFileSync(join(peer, file), "base\n");
  writeFileSync(join(peer, "before.txt"), "rename me\n");
  git(peer, "add", ".");
  git(peer, "commit", "-qm", "Initial");
  git(peer, "push", "-q", origin, "main");
  git(workspace, "clone", "-q", origin, nested);
  assert.equal((await status()).branch, "main");
  await assert.rejects(
    setReviewFileStaged(client, workspace, peer, file, true),
    /outside this workspace/,
  );

  const beforeFetch = head(nested);
  writeFileSync(join(peer, "incoming.txt"), "incoming\n");
  git(peer, "add", ".");
  git(peer, "commit", "-qm", "Incoming");
  git(peer, "push", "-q", origin, "main");
  await fetchRepository(client, nested);
  assert.deepEqual((await status()).divergence, [0, 1]);
  assert.equal(head(nested), beforeFetch);
  writeFileSync(join(nested, file), "dirty\n");
  await assert.rejects(pullRepository(client, nested), /clean working tree/);
  assert.equal(head(nested), beforeFetch);
  assert.equal(readFileSync(join(nested, file), "utf8"), "dirty\n");
  writeFileSync(join(nested, file), "base\n");
  await pullRepository(client, nested);
  assert.equal(head(nested), head(peer));
  assert.deepEqual((await status()).divergence, [0, 0]);
  console.log("PASS recursive repositories, fetch, dirty pull refusal and clean pull");

  writeFileSync(join(nested, file), "index only\n");
  await stage(file);
  writeFileSync(join(nested, file), "worktree only\n");
  const partial = await collectWorkspaceDiff(client, workspace, "uncommitted", nested);
  assert.deepEqual(partial.stagedPaths, [file]);
  assert.deepEqual(partial.unstagedPaths, [file]);
  const { staged, unstaged, uncommitted } = await status();
  assert.deepEqual([staged, unstaged, uncommitted], [1, 1, 1]);
  const index = await collectWorkspaceDiff(client, workspace, "staged", nested);
  const worktree = await collectWorkspaceDiff(client, workspace, "unstaged", nested);
  assert.match(index.patch, /^\+index only$/m);
  assert.doesNotMatch(index.patch, /worktree only|parent staged/);
  assert.match(worktree.patch, /^\+worktree only$/m);
  await stage(file, false);
  assert.equal(git(nested, "show", `:${file}`), "base");
  assert.equal(readFileSync(join(nested, file), "utf8"), "worktree only\n");

  writeFileSync(join(nested, file), "index only\n");
  await stage(file);
  writeFileSync(join(nested, file), "worktree only\n");
  renameSync(join(nested, "before.txt"), join(nested, renamed));
  await stage("before.txt");
  await stage(renamed);
  const diff = await collectWorkspaceDiff(client, workspace, "uncommitted", nested);
  assert.deepEqual(diff.stagedPaths.sort(), [file, "before.txt", renamed].sort());
  assert.deepEqual(diff.unstagedPaths, [file]);
  console.log("PASS stage, unstage, partial changes, literal Unicode paths and rename");

  const snapshot = await inspectWorkspaceCommit(client, workspace, nested);
  assert.equal(snapshot.branch, "main");
  assert.equal(snapshot.push_destination, "origin/main");
  assert(snapshot.has_staged && !snapshot.has_unstaged);
  // The second connection replaces the staged content without changing
  // the file names or line counts. The first confirmation is now stale.
  assert(snapshot.revision);
  const currentHead = head(nested);
  writeFileSync(join(nested, file), "different staged line\n");
  await setReviewFileStaged(other, workspace, nested, file, true);
  const changed = await inspectWorkspaceCommit(other, workspace, nested);
  assert.equal(changed.staged_additions, snapshot.staged_additions);
  assert.notEqual(changed.revision, snapshot.revision);
  await assert.rejects(
    commitWorkspace(client, workspace, "Stale", false, true, nested, snapshot.revision),
    /Git target changed since inspection/,
  );
  assert.equal(head(nested), currentHead);
  assert.equal(git(nested, "show", `:${file}`), "different staged line");
  writeFileSync(join(nested, file), "index only\n");
  await stage(file);
  writeFileSync(join(nested, file), "worktree only\n");
  assert.equal((await inspectWorkspaceCommit(client, workspace, nested)).revision, snapshot.revision);
  console.log("PASS two clients, same-size index replacement rejected before commit");

  // Record the prompt locally without launching an installed model provider.
  // Even a stale "include unstaged" flag must be ignored for review writes.
  const binary = join(home, "test-provider");
  writeFileSync(binary, `#!/bin/sh
printf '%s\\n' "$@" > "$HOME/prompt"
echo "Selected changes"
`, { mode: 0o700 });
  const hostSettings = await client.request({ type: "getSettings" });
  assert(hostSettings.type === "settings");
  const configured = await client.request({
    type: "patchSettings", base: hostSettings.settings,
    settings: { ...hostSettings.settings, provider_binary_overrides: { codex: binary } },
  });
  assert(configured.type === "settings" && configured.settings.provider_binary_overrides.codex === binary);
  const invocation = {
    provider: "codex", binary: join(home, "ignore-client-binary"), model: null, reasoning_effort: null,
  } as const;
  const message = await generateWorkspaceCommitMessage(client, workspace, true, invocation, nested);
  assert.equal(message, "Selected changes");
  const prompt = readFileSync(join(home, "prompt"), "utf8");
  assert.match(prompt, /^\+index only$/m);
  assert.doesNotMatch(prompt, /worktree only|parent staged/);

  // Bypass the helper's client-side guard to verify daemon enforcement too.
  writeFileSync(join(home, "prompt"), "");
  const raw = await client.request({
    type: "workspace",
    operation: {
      type: "generateCommitMessage",
      cwd: workspace,
      repository: nested,
      include_unstaged: true,
      invocation,
    },
  });
  assert.deepEqual(raw, { type: "workspace", result: { type: "commitMessage", message } });
  assert.equal(readFileSync(join(home, "prompt"), "utf8"), prompt);

  await commitWorkspace(client, workspace, message, true, false, nested, snapshot.revision);
  assert.equal(git(nested, "log", "-1", "--format=%s"), message);
  assert.equal(git(nested, "show", `HEAD:${file}`), "index only");
  assert.equal(git(nested, "show", `HEAD:${renamed}`), "rename me");
  assert.equal(readFileSync(join(nested, file), "utf8"), "worktree only\n");
  assert.deepEqual((await status()).divergence, [1, 0]);
  assert.equal(head(origin), head(peer));
  await assert.rejects(
    pushWorkspace(other, workspace, nested, snapshot.revision),
    /Git target changed since inspection/,
  );
  assert.equal(head(origin), head(peer));
  const pending = await inspectWorkspaceCommit(client, workspace, nested);
  assert(pending.revision);
  await pushWorkspace(client, workspace, nested, pending.revision);
  assert.equal(head(origin), head(nested));
  await stage(file);
  // Pause the write between commit and push. A second client must not be
  // able to switch the branch or stage new files in the middle.
  const hook = join(nested, ".git", "hooks", "pre-push");
  const ready = join(home, "push-ready");
  const resume = join(home, "push-resume");
  writeFileSync(hook, `#!/bin/sh
touch "$HOME/push-ready"
i=0
while [ ! -f "$HOME/push-resume" ]; do
  i=$((i + 1))
  [ "$i" -lt 200 ] || exit 1
  sleep 0.05
done
`, { mode: 0o700 });
  const before = await inspectWorkspaceCommit(client, workspace, nested);
  const publishing = commitWorkspace(client, workspace, "Remaining change", false, true, nested, before.revision);
  try {
    await Promise.race([
      publishing.then(() => { throw new Error("Expected the test push hook to run"); }),
      (async () => {
        const until = Date.now() + 8_000;
        while (!existsSync(ready)) {
          assert(Date.now() < until, "Timed out waiting for the test push hook");
          await Bun.sleep(20);
        }
      })(),
    ]);
    await assert.rejects(checkoutWorkspaceBranch(other, nested, "wrong-branch", true, nested), /already in progress/);
    await assert.rejects(setReviewFileStaged(other, workspace, nested, file, false), /already in progress/);
  } finally {
    writeFileSync(resume, "");
    await publishing;
    rmSync(hook);
  }
  assert.equal(git(nested, "branch", "--show-current"), "main");
  console.log("PASS checkout and index writes blocked during another client's commit and push");
  assert.equal(git(origin, "show", `HEAD:${file}`), "worktree only");
  assert.equal((await status()).uncommitted, 0);

  const branch = await checkoutWorkspaceBranch(client, nested, "web/check", true, nested);
  assert.equal(branch.current, "web/check");
  assert.equal((await status()).branch, "web/check");
  await assert.rejects(pullRepository(client, nested), /remote upstream/);
  const switched = await checkoutWorkspaceBranch(client, nested, "main");
  assert.equal(switched.current, "main");
  assert.equal((await status()).branch, "main");
  assert.equal(git(workspace, "branch", "--show-current"), "parent");
  console.log("PASS create and switch branch, refuse pull without upstream");

  // A stale selection must never silently retarget a parent checkout.
  renameSync(join(nested, ".git"), join(home, "moved.git"));
  await assert.rejects(
    checkoutWorkspaceBranch(client, nested, "must-not-reach-parent", true, nested),
    /no longer available|repository unavailable/,
  );
  assert.equal(git(workspace, "branch", "--show-current"), "parent");
  await assert.rejects(
    commitWorkspace(client, workspace, "Stale selection", false, false, nested, before.revision),
    /no longer available/,
  );
  assert.equal(head(workspace), parentHead);
  assert.equal(git(workspace, "write-tree"), parentIndex);
  console.log("PASS staged-only prompt, commit, push, commit & push and parent isolation");

  // Without a review selection the regular Commit RPC runs in the workspace.
  // Its missing remote must leave a single local commit ready for Push alone.
  const parent = await inspectWorkspaceCommit(client, workspace);
  await assert.rejects(
    commitWorkspace(client, workspace, "Unconfirmed", false, true),
    /Inspect the Git target/,
  );
  const unseen = join(workspace, "late change.txt");
  writeFileSync(unseen, "unconfirmed");
  await assert.rejects(
    commitWorkspace(other, workspace, "Stale paths", true, false, null, parent.revision),
    /changed since inspection/,
  );
  assert.equal(git(workspace, "write-tree"), parentIndex);
  rmSync(unseen);
  console.log("PASS unconfirmed or expanded workspace commits leave the index unchanged");
  await assert.rejects(
    commitWorkspace(client, workspace, "Parent change", false, true, null, parent.revision),
    { message: "commit succeeded but push failed" },
  );
  const local = head(workspace);
  assert.equal(git(workspace, "rev-parse", "HEAD^"), parentHead);
  assert.equal(git(workspace, "rev-parse", "HEAD^{tree}"), parentIndex);
  git(workspace, "remote", "add", "origin", origin);
  await pushWorkspace(client, workspace, null, (await inspectWorkspaceCommit(client, workspace)).revision);
  assert.equal(head(workspace), local);
  assert.equal(git(origin, "rev-parse", "refs/heads/parent"), local);
  console.log("PASS workspace commit with failed push and push-only retry");
}

async function run() {
  const token = randomUUID();
  const child = spawn(cli, [
    "run", "--bind", "127.0.0.1:0", "--data-dir", join(home, "daemon"), "--no-background-quota",
  ], {
    cwd: home,
    // Simulate starting the daemon from inside a Git hook. Its inherited
    // checkout must never redirect a browser or desktop workspace action.
    env: {
      ...env, LAUNCHER_DAEMON_TOKEN: token,
      GIT_DIR: join(home, "wrong-dir"), GIT_INDEX_FILE: join(home, "wrong-index"),
    },
    stdio: ["ignore", "pipe", "inherit"],
  });
  const exited = new Promise<void>((done) => child.once("close", () => done()));
  const lines = createInterface({ input: child.stdout });
  const timer = setTimeout(() => child.kill("SIGKILL"), 60_000);
  let client: LauncherClient | undefined;
  let other: LauncherClient | undefined;
  try {
    const line = await new Promise<string>((ready, reject) => {
      lines.once("line", ready);
      child.once("error", reject);
      child.once("exit", () => reject(new Error("Daemon exited before readiness")));
    });
    const { address, pid } = JSON.parse(line);
    assert.match(address, /^127\.0\.0\.1:[1-9]\d{0,4}$/);
    assert.equal(pid, child.pid);
    client = new LauncherClient({ address, token, requestTimeoutMs: 15_000 });
    other = new LauncherClient({ address, token, requestTimeoutMs: 15_000 });
    await Promise.all([client.connect(), other.connect()]);
    await exercise(client, other);
  } finally {
    other?.disconnect();
    other?.service.dispose();
    client?.disconnect();
    client?.service.dispose();
    lines.close();
    if (child.exitCode === null && !child.signalCode) child.kill("SIGTERM");
    await exited;
    clearTimeout(timer);
  }
  assert.equal(child.exitCode, 0);
}

try {
  await run();
} finally {
  rmSync(home, { recursive: true, force: true });
}
