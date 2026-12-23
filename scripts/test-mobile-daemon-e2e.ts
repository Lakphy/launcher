// bun scripts/test-mobile-daemon-e2e.ts [launcher-daemon-cli]
// Run the mobile link, draft queue, picker import, editor sync and Git review
// against a real worker restarted on the same address. No native UI or AI login.
import assert from "node:assert/strict";
import { execFileSync, spawn } from "node:child_process";
import { randomUUID } from "node:crypto";
import { mkdtempSync, readFileSync, realpathSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { createInterface } from "node:readline";
import { setTimeout as delay } from "node:timers/promises";
import {
  EditorDraftSync, LauncherClient, downloadEntries, editPaths, pendingPath, projectPaths, resolvePendingPath,
} from "@launcher/client";
import { importLocalAttachment, readAttachmentImage } from "../apps/mobile/src/lib/attachments";
import { ComposerDraftWriteQueue } from "../apps/mobile/src/lib/composer-draft-sync";
import {
  hydrateSession, listWorkspaceTree, loadComposerDrafts, loadDaemonSettings, loadTaskState, persistProject,
  persistSession, readWorkspaceTextFile, removeDaemonSession, saveWorkspaceTextAs,
  writeWorkspaceTextFile,
} from "../apps/mobile/src/lib/daemon-api";
import { DaemonLink, type DaemonLinkPhase } from "../apps/mobile/src/lib/daemon-link";
import { normalizeDaemonProfile } from "../apps/mobile/src/lib/daemon-profile";
import { GitReview } from "../apps/mobile/src/lib/git-review";
import { beginTurn, createSession } from "../apps/mobile/src/lib/mobile-runtime";
import { providerEditor, providerSettings, workspaceTargets } from "../apps/mobile/src/lib/provider-settings";

const cli = resolve(process.argv[2] ?? "target/debug/launcher-daemon-cli");
const home = realpathSync(mkdtempSync(join(tmpdir(), "Launcher mobile ")));
const data = join(home, "data");
const root = join(home, "项目 📌");
const file = "README [1] 中文.md";
const original = "read me\n";
const token = randomUUID();
const env = {
  NODE_ENV: "test" as const,
  HOME: home, TMPDIR: home, USERPROFILE: home, TEMP: home, TMP: home, APPDATA: home, LOCALAPPDATA: home,
  PATH: process.env.PATH, SystemRoot: process.env.SystemRoot, XDG_DATA_HOME: home, XDG_CONFIG_HOME: home,
  GIT_CONFIG_NOSYSTEM: "1", GIT_ALLOW_PROTOCOL: "file", GIT_TERMINAL_PROMPT: "0",
  GIT_AUTHOR_NAME: "Mobile Test", GIT_COMMITTER_NAME: "Mobile Test",
  GIT_AUTHOR_EMAIL: "mobile@example.invalid", GIT_COMMITTER_EMAIL: "mobile@example.invalid",
};

function git(...args: string[]) {
  return execFileSync("git", args, { cwd: home, env, encoding: "utf8", timeout: 10000 }).trimEnd();
}

async function startWorker(bind = "127.0.0.1:0") {
  const child = spawn(cli, ["run", "--bind", bind, "--data-dir", data, "--no-background-quota"], {
    cwd: home, stdio: ["ignore", "pipe", "inherit"], env: { ...env, LAUNCHER_DAEMON_TOKEN: token },
  });
  const exited = new Promise<void>(done => child.once("close", () => done()));
  const timer = setTimeout(() => child.kill("SIGKILL"), 60000);
  const stop = async () => {
    if (child.exitCode === null && !child.signalCode) child.kill("SIGTERM");
    await exited;
    clearTimeout(timer);
  };
  const output = createInterface({ input: child.stdout });
  try {
    const line = await new Promise<string>((ready, fail) => {
      output.once("line", ready);
      child.once("error", fail);
      child.once("exit", () => fail(new Error("Worker exited before startup")));
    });
    const { address, pid } = JSON.parse(line);
    assert.equal(pid, child.pid);
    assert.match(address, /^127\.0\.0\.1:\d+$/);
    return { address: String(address), stop };
  } catch (error) {
    await stop();
    throw error;
  } finally {
    output.close();
  }
}

async function waitFor(link: DaemonLink, phase: DaemonLinkPhase) {
  const deadline = performance.now() + 15000;
  while (link.state.phase !== phase && performance.now() < deadline) await delay(25);
  assert.equal(link.state.phase, phase, JSON.stringify(link.state));
}

async function run() {
  git("init", "-q", "-b", "main", root);
  git("-C", root, "config", "core.autocrlf", "false");
  git("-C", root, "config", "commit.gpgsign", "false");
  writeFileSync(join(root, file), original);
  git("-C", root, "add", ".");
  git("-C", root, "commit", "-qm", "Initial");

  let worker = await startWorker();
  const links: DaemonLink[] = [];
  function mobileLink(credential = token) {
    const profile = normalizeDaemonProfile({ name: "", address: worker.address }, undefined, randomUUID());
    assert.equal(profile.address, "ws://" + worker.address);
    const client = new LauncherClient({ address: profile.address, token: credential, requestTimeoutMs: 10000 });
    const link = new DaemonLink({ client });
    links.push(link);
    return link;
  }
  try {
    const rejected = mobileLink(randomUUID());
    assert.equal(await rejected.open(), false);
    assert.equal(rejected.state.phase, "error");
    assert.match(rejected.state.error ?? "", /token/i);
    rejected.close();

    const phone = mobileLink();
    const peer = mobileLink();
    assert.deepEqual(await Promise.all([phone.open(), peer.open()]), [true, true]);
    const a = phone.client;
    const b = peer.client;
    assert(a.daemonInfo?.capabilities.includes("pathTransfers"));
    assert(a.daemonInfo?.capabilities.includes("conditionalDrafts"));
    const { project } = await persistProject(a, { path: root });
    assert.equal((await persistProject(b, { path: root + "/." })).project.id, project.id);
    assert((await listWorkspaceTree(a, root, [])).some(entry => entry.relativePath === file));
    const clock = { nowSeconds: () => Math.floor(Date.now() / 1000), randomUUID };
    const fresh = await persistSession(a, createSession(project.id, "codex", false, clock));
    assert.equal((await hydrateSession(b, fresh.id))?.project_id, project.id);
    console.log("PASS token rejection, mobile profile, shared project tree and session");

    // Complete a two-file paste out of order. Only the completed PNG is
    // durable while the earlier binary upload still holds a placeholder.
    const prefix = "📱 查看 ";
    const suffix = " 后继续";
    const first = randomUUID();
    const second = randomUUID();
    const inserted = editPaths({ text: prefix + suffix, attachments: [] },
      { start: prefix.length, end: prefix.length }, "", [pendingPath(first), pendingPath(second)]);
    const png = readFileSync(join(import.meta.dir, "../apps/mobile/assets/images/icon.png"));
    const image = "data:image/png;base64," + png.toString("base64");
    const name = "测试 图.png";
    const uploaded = await importLocalAttachment(a, {
      uri: "content://device-only/opaque-id", name, size: png.length, base64: image,
    });
    assert(uploaded.blob_reference && uploaded.is_image);
    assert.equal(await readAttachmentImage(b, uploaded), image);
    const pending = resolvePendingPath(inserted, second, uploaded);
    const key = project.id;
    const target = { type: "newSession", projectId: key } as const;
    const queue = new ComposerDraftWriteQueue(randomUUID);
    const conflictId = randomUUID();
    const stale = new ComposerDraftWriteQueue(() => conflictId);
    const fail = () => assert.fail("Unexpected concurrent edit");
    assert(queue.hydrate(key, target, await loadComposerDrafts(a)));
    assert(stale.hydrate(key, target, await loadComposerDrafts(b)));
    await queue.save(a, key, target, pending, fail);
    const partial = (await loadComposerDrafts(b)).new_sessions?.[key];
    assert.equal(partial?.text, prefix + " " + uploaded.path + suffix);
    assert.equal(partial?.attachments?.length, 1);
    assert.equal(partial?.attachments?.[0]?.tag?.start, prefix.length + 1);

    const bytes = Buffer.alloc(2 * 256 * 1024 + 19);
    for (let i = 0; i < bytes.length; i++) bytes[i] = i % 251;
    const binaryFile = await importLocalAttachment(a, {
      uri: "content://device-only/binary", name: "data.bin", size: bytes.length, base64: bytes.toString("base64"),
    });
    const downloaded = await downloadEntries(b, binaryFile.path);
    assert.deepEqual(downloaded.files[0]?.bytes, new Uint8Array(bytes));
    const ready = resolvePendingPath(pending, first, binaryFile);
    assert.equal(projectPaths(ready).text, prefix + "⟦data.bin⟧ ⟦" + name + "⟧" + suffix);
    // The daemon intentionally omits blank sessions from disk. Seed one
    // completed turn using the same projection as a mobile submission.
    const turn = beginTurn(fresh, ready.text, clock, ready.attachments);
    assert.equal(turn.messages[0]?.content, prefix + binaryFile.path + " " + uploaded.path + suffix);
    const session = await persistSession(a, {
      ...turn, status: "idle",
      turns: turn.turns.map(t => ({ ...t, status: "completed", completed_at: clock.nowSeconds() })),
    });
    await queue.save(a, key, target, ready, fail);
    assert.deepEqual((await loadComposerDrafts(b)).new_sessions?.[key], ready);
    console.log("PASS mobile picker import, chunk boundaries, pending tag omission and path-only prompt");

    let conflicts = 0;
    await stale.save(b, key, target, { text: "手机离线编辑" }, () => conflicts++);
    assert.equal(conflicts, 1);
    const recovery = join(data, "draft-recovery", "conflict-" + conflictId + ".json");
    assert.equal(JSON.parse(readFileSync(recovery, "utf8")).new_sessions[key].text, "手机离线编辑");
    assert.deepEqual((await loadComposerDrafts(a)).new_sessions?.[key], ready);
    console.log("PASS competing mobile writers and daemon-side conflict recovery");

    const source = await readWorkspaceTextFile(a, root, file);
    assert(source.version && source.content === original);
    const sync = new EditorDraftSync(a, root, file);
    const edited = "手机草稿\n" + "文档📝 ".repeat(32000) + "\nEND";
    sync.start();
    sync.schedule(edited, source.version);
    await sync.flush();
    assert.equal(sync.getSnapshot().status, "saved");
    assert.equal(readFileSync(join(root, file), "utf8"), original);
    const oldReview = new GitReview(a, root, root, () => true);
    const oldSettings = providerEditor(a, "codex", root);
    const base = await loadDaemonSettings(a);
    const otherBase = await loadDaemonSettings(b);
    const binary = join(home, "fake binary");
    await oldSettings.saveSettings(base, providerSettings(base, "codex", true, binary));
    const settings = providerEditor(b, "codex", root);
    await assert.rejects(settings.saveSettings(otherBase, providerSettings(otherBase, "codex", true, binary + "2")),
      /changed on another client/i);
    const merged = await settings.saveSettings(otherBase, providerSettings(otherBase, "claude", false, ""));
    assert.equal(merged.provider_binary_overrides.codex, binary);
    assert(merged.disabled_providers.includes("claude"));
    console.log("PASS stale provider setting refused and independent field changes merged");
    const generation = a.generation;
    phone.setActive(false);
    const address = worker.address;
    await worker.stop();
    await Promise.all([waitFor(phone, "reconnecting"), waitFor(peer, "reconnecting")]);
    assert.equal(phone.state.outage?.nextRetryAt, null);
    assert.equal(phone.state.outage?.interrupted, true);
    worker = await startWorker(address);
    await waitFor(peer, "connected");
    assert.equal(phone.state.phase, "reconnecting");
    phone.setActive(true);
    await waitFor(phone, "connected");
    assert.equal(phone.state.connections, 2);
    assert(a.generation > generation);
    assert(!oldReview.current());
    await assert.rejects(oldSettings.saveSettings(merged, base), /workspace changed/i);
    assert.equal((await loadDaemonSettings(a)).provider_binary_overrides.codex, binary);
    const catalog = await loadTaskState(a);
    assert(catalog.projects.some(p => p.id === project.id));
    assert.equal(workspaceTargets(catalog).find(t => t.key === project.id)?.root, project.path);
    const reopened = await hydrateSession(a, session.id);
    assert.equal(reopened?.project_id, project.id);
    assert.equal(reopened?.messages[0]?.content, ready.text);
    assert.deepEqual(reopened?.messages[0]?.attachments, ready.attachments);
    assert.deepEqual((await loadComposerDrafts(a)).new_sessions?.[key], ready);
    assert.equal(await readAttachmentImage(a, uploaded), image);
    console.log("PASS foreground and background links reconnect after a real worker restart");

    const restored = new EditorDraftSync(a, root, file);
    await restored.flush();
    const recovered = restored.restore();
    assert(recovered && recovered.content === edited && recovered.baseVersion === source.version);
    const other = await writeWorkspaceTextFile(b, root, file, "peer\n", source.version);
    await assert.rejects(writeWorkspaceTextFile(a, root, file, edited, source.version), /changed on disk/i);
    const copy = "备份.md";
    assert(await saveWorkspaceTextAs(a, root, copy, edited, fail));
    assert.equal((await readWorkspaceTextFile(b, root, copy)).content, edited);
    assert.equal(await saveWorkspaceTextAs(a, root, file, edited, () => false), null);
    await assert.rejects(saveWorkspaceTextAs(a, root, file, edited, async () => {
      await writeWorkspaceTextFile(b, root, file, "newer\n", other);
      return true;
    }), /changed/i);
    assert.equal(readFileSync(join(root, file), "utf8"), "newer\n");
    await restored.discardLocal();
    const clean = new EditorDraftSync(b, root, file);
    await clean.flush();
    assert.deepEqual(clean.getSnapshot(), { status: "idle" });
    console.log("PASS large editor draft restore, stale save, Save As cancel and confirmation race");

    const review = new GitReview(a, root, root, () => true);
    const concurrent = new GitReview(b, root, root, () => true);
    const discard = await review.prepareDiscard(file, "unstaged");
    await concurrent.stage(file, true);
    await assert.rejects(review.apply(discard), /selected file changed/i);
    assert.equal(readFileSync(join(root, file), "utf8"), "newer\n");
    const confirmation = await review.prepareCommit("commit", "Mobile changes");
    assert.equal(await review.apply(confirmation), "done");
    await assert.rejects(review.apply(confirmation), /workspace changed/i);
    assert.equal(git("-C", root, "log", "-1", "--format=%s"), "Mobile changes");
    assert.equal(git("-C", root, "show", "HEAD:" + file), "newer");
    assert.deepEqual(await concurrent.changes(), [{ path: copy, staged: false, unstaged: true }]);
    console.log("PASS mobile Git review blocks stale discard, consumes confirmation once and isolates unstaged files");

    // No provider processes are started. Both editors work on text in the
    // same host project, including a disabled MCP fixture with opaque args.
    const editor = providerEditor(a, "claude", root);
    const otherEditor = providerEditor(b, "claude", root);
    const nameOnHost = "mobile-skill";
    const path = join(root, ".claude", "skills", nameOnHost, "SKILL.md");
    await editor.saveSkill({ scope: "project", name: nameOnHost, description: "mobile", body: "主机内容", path: "" });
    const skill = await otherEditor.readSkill(path);
    assert.equal(skill.body.trim(), "主机内容");
    await otherEditor.saveSkill({ ...skill, body: "changed" });
    assert.equal((await editor.readSkill(path)).body.trim(), "changed");
    await editor.removeSkill(path);
    await assert.rejects(otherEditor.readSkill(path), /skill file not found/i);
    const configPath = join(root, ".mcp.json");
    const entry = { name: "mobile-mcp", transport: "stdio" as const, scope: "project", configPath, enabled: false };
    const server = { ...entry, target: binary, source: "project", editable: true };
    await editor.saveMcp({ ...entry, command: binary, args: ["one two"], env: [["KEY", "a=b"]], headers: [] });
    const config = await otherEditor.readMcp(server);
    assert.deepEqual(config.args, ["one two"]);
    assert.deepEqual(config.env, [["KEY", "a=b"]]);
    await otherEditor.removeMcp(server);
    await assert.rejects(editor.readMcp(server), /MCP server .*not found/i);
    console.log("PASS mobile project-scoped skill and MCP edits across clients");

    await Promise.all([queue.save(a, key, target, { text: "edit" }, fail), queue.save(a, key, target, null, fail)]);
    assert.equal((await loadComposerDrafts(b)).new_sessions?.[key], undefined);
    await removeDaemonSession(b, session.id);
    await assert.rejects(persistSession(a, session), /no longer exists/);
    assert.equal(await hydrateSession(b, session.id), null);
    console.log("PASS draft submit ordering and deleted-session stale save");
  } finally {
    for (const link of links) { link.close(); link.client.service.dispose(); }
    await worker.stop();
  }
}

try { await run(); } finally { rmSync(home, { recursive: true, force: true }); }
