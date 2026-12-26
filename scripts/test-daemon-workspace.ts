// bun scripts/test-daemon-workspace.ts [launcher-daemon-cli] [legacy-launcher-daemon-cli]
// Independent SDK connections, disposable daemon state and a loopback-only
// preview fixture. No installed provider, browser or real login is involved.
import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { randomUUID } from "node:crypto";
import { mkdirSync, mkdtempSync, readFileSync, realpathSync, rmSync, writeFileSync } from "node:fs";
import { request as httpRequest } from "node:http";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { createInterface } from "node:readline";
import { LauncherClient } from "../packages/launcher-client/src/client";
import { inlineLegacyPaths } from "../packages/launcher-client/src/path-tags";
import { readEditorDraft, putEditorDraft } from "../packages/launcher-client/src/editor-drafts";
import { browseHostDirectory, readHostText, saveHostTextAs, writeHostText } from "../packages/launcher-client/src/host-files";
import { uploadEntries, downloadEntries } from "../packages/launcher-client/src/transfers";

const cli = resolve(process.argv[2] ?? "target/debug/launcher-daemon-cli");
const home = realpathSync(mkdtempSync(join(tmpdir(), "Launcher workspace ")));
const root = join(home, "host project 中文");
const token = randomUUID();

async function workspace(one: LauncherClient, two: LauncherClient) {
  mkdirSync(root);
  const register = async (client: LauncherClient, path: string) => {
    const result = await client.request({ type: "workspace", operation: { type: "ensureProject", path } });
    assert(result.type === "workspace" && result.result.type === "project");
    return result.result.project;
  };
  const [a, b] = await Promise.all([register(one, root), register(two, root + "/.")]);
  assert.equal(a.id, b.id);
  assert.equal(realpathSync(a.path), root);
  const legacy = (project: typeof a) => two.request({
    type: "saveTaskState", projects: [project], sessions: [], liveSessionIds: [],
  });
  await assert.rejects(legacy({ ...a, id: randomUUID(), path: root + "/." }), /already registered/i);
  await legacy({ ...a, path: home, name: "moved" });
  const catalog = await one.request({ type: "loadTaskState" });
  assert(catalog.type === "taskState");
  assert.deepEqual(catalog.projects.find(p => p.id === a.id), a);
  const created = await one.request({ type: "workspace", operation: { type: "createProjectlessWorkspace", prompt: "test" } });
  assert(created.type === "workspace" && created.result.type === "projectlessWorkspace");
  const pending = await register(one, created.result.cwd);
  assert.equal(pending.projectless, true);
  await legacy(a);
  assert.equal((await register(two, pending.path)).id, pending.id);
  console.log("PASS old snapshots cannot duplicate, move or drop registered projects");
  for (let i = 0; i < 10000; i++) writeFileSync(join(root, "entry-" + i), "");
  let cursor: string | null = null;
  const names = new Set<string>();
  let pages = 0;
  let maxBytes = 0;
  const start = performance.now();
  do {
    const page = await browseHostDirectory(one, root, "entry-", false, false, cursor);
    if (!pages) console.log("First page in", Math.round(performance.now() - start), "ms");
    maxBytes = Math.max(maxBytes, Buffer.byteLength(JSON.stringify(page)));
    for (const item of page.entries) names.add(item.name);
    pages++;
    cursor = page.next_cursor;
  } while (cursor);
  assert.equal(names.size, 10000);
  assert.equal(pages, 50);
  console.log("PASS concurrent project registration and 10k files", { pages, maxBytes });

  assert(one.daemonInfo?.capabilities.includes("hostFilePicker"));
  const pickerStart = performance.now();
  let seen = 0;
  do {
    const response = await one.request({ type: "workspace", operation: {
      type: "browsePicker", path: root, scope: root, query: "entry-", hidden: false,
      sort: "name", descending: false, cursor, limit: 200,
    } });
    assert(response.type === "workspace" && response.result.type === "pickerPage");
    const page = response.result;
    if (!seen) console.log("Picker first page in", Math.round(performance.now() - pickerStart), "ms");
    assert.equal(page.total, 10000);
    assert.equal(page.parent, null);
    assert.equal(page.relative, "");
    assert.equal(page.ancestors.length, 1);
    for (const item of page.entries) {
      assert.equal(item.name, "entry-" + seen++);
      assert.equal(item.size, 0);
      assert.equal(typeof item.modified, "number");
    }
    cursor = page.next_cursor;
  } while (cursor);
  assert.equal(seen, 10000);
  console.log("PASS host picker natural order and metadata across 10k entries");

  const file = "README 中文.md";
  writeFileSync(join(root, file), "from host");
  const base = await readHostText(one, root, file);
  assert(base.version && base.content === "from host");
  const draft = await putEditorDraft(one, root, file, null, base.version, "unsaved");
  assert(draft);
  assert.deepEqual(await readEditorDraft(two, root, file), draft);
  await assert.rejects(putEditorDraft(two, root, file, null, base.version, "stale"), /Draft changed/i);
  await writeHostText(two, root, file, "new", base.version);
  await assert.rejects(writeHostText(one, root, file, "stale", base.version), /changed on disk/i);
  await saveHostTextAs(one, root, "copy.md", draft.content, () => false);
  assert.equal(readFileSync(join(root, "copy.md"), "utf8"), "unsaved");
  assert.equal(readFileSync(join(root, file), "utf8"), "new");
  await putEditorDraft(one, root, file, draft.revision, base.version, null);
  assert.equal(await readEditorDraft(two, root, file), null);
  console.log("PASS cross-connection draft, stale write and save as");

  const folder = await one.request({ type: "workspace", operation: {
    type: "createPickerFolder", parent: root, scope: root, name: "Copies",
  } });
  assert(folder.type === "workspace" && folder.result.type === "pickerFolder");
  const copy = (path: string) => two.request({ type: "workspace", operation: {
    type: "savePickerCopy", root, source: file, relative_path: path, content: "edited", expected_version: null,
  } });
  await assert.rejects(copy(file), /different file/i);
  await copy(join("Copies", file));
  assert.equal(readFileSync(join(folder.result.path, file), "utf8"), "edited");
  assert.equal(readFileSync(join(root, file), "utf8"), "new");
  console.log("PASS host folder creation and guarded copy");

  // A 2×1 red PNG and a 1×2 blue PNG. Request them out of alphabetical
  // order with a text file between them to catch sorting and dropped slots.
  const parent = folder.result.path;
  writeFileSync(join(parent, "red.png"), Buffer.from(
    "iVBORw0KGgoAAAANSUhEUgAAAAIAAAABCAIAAAB7QOjdAAAAEklEQVR4AQEHAPj/AP8AAP8AAAj+Af/qXXn3AAAAAElFTkSuQmCC", "base64"));
  writeFileSync(join(parent, "blue.png"), Buffer.from(
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAACCAIAAAAW4yFwAAAAE0lEQVR4AQEIAPf/AAAA/wAAAP8GAgH/QM2wYgAAAABJRU5ErkJggg==", "base64"));
  const thumbnails = await one.request({ type: "workspace", operation: {
    type: "pickerThumbnails", parent, scope: root, names: ["red.png", file, "blue.png"],
  } });
  assert(thumbnails.type === "workspace" && thumbnails.result.type === "pickerThumbnails");
  assert.equal(thumbnails.result.images.length, 3);
  const [wide, text, tall] = thumbnails.result.images;
  assert.equal(text, null);
  assert(wide && tall);
  const red = Buffer.from(wide, "base64");
  const blue = Buffer.from(tall, "base64");
  assert.equal(red.length, 112 * 112 * 4);
  assert.equal(blue.length, 112 * 112 * 4);
  for (let y = 0; y < 112; y++) {
    for (let x = 0; x < 112; x++) {
      const offset = (y * 112 + x) * 4;
      // Read BGRA in wire order. Each short axis has 28 transparent pixels per side.
      assert.equal(red.readUInt32BE(offset), y >= 28 && y < 84 ? 0x0000ffff : 0);
      assert.equal(blue.readUInt32BE(offset), x >= 28 && x < 84 ? 0xff0000ff : 0);
    }
  }
  console.log("PASS ordered BGRA picker thumbnails with centered padding and a non-image");

  const data = new Uint8Array(567891).fill(71);
  const uploaded = await uploadEntries(one, "folder", [
    { components: [], isDir: true, size: 0 },
    { components: ["empty"], isDir: true, size: 0 },
    { components: ["📁.txt"], isDir: false, size: data.length,
      read: async (offset, count) => data.subarray(offset, offset + count) },
  ]);
  assert(uploaded.is_dir && uploaded.blob_reference);
  const { files } = await downloadEntries(two, uploaded.path);
  assert(files.some(f => f.isDir && f.components[0] === "empty"));
  assert.deepEqual(files.find(f => f.components[0] === "📁.txt")?.bytes, data);
  console.log("PASS chunked folder transfer with empty subdirectory");
}

// All writers use one observed version. A rejected write is only a pass
// for an actual revision conflict, never a timeout or dropped connection.
async function competingWriters(clients: LauncherClient[]) {
  const folder = join(home, "concurrent project");
  const name = "concurrent 编辑.md";
  mkdirSync(folder);
  writeFileSync(join(folder, name), "initial");
  const registrations = await Promise.all(clients.map(async (client, index) => {
    const result = await client.request({
      type: "workspace", operation: { type: "ensureProject", path: folder + (index % 2 ? "/." : "") },
    });
    assert(result.type === "workspace" && result.result.type === "project");
    return result.result.project.id;
  }));
  assert.equal(new Set(registrations).size, 1);

  async function race(write: (client: LauncherClient, i: number) => Promise<unknown>, conflict: RegExp) {
    const results = await Promise.allSettled(clients.map(write));
    const winners: number[] = [];
    results.forEach((result, i) => {
      if (result.status === "rejected") assert.match(String(result.reason), conflict);
      else winners.push(i);
    });
    assert.equal(winners.length, 1);
    return winners[0];
  }
  for (let round = 0; round < 25; round++) {
    const { version } = await readHostText(clients[0], folder, name);
    assert(version);
    const previous = await readEditorDraft(clients[1], folder, name);
    const text = (i: number) => `round ${round}, writer ${i}`;
    const file = await race((client, i) => writeHostText(client, folder, name, text(i), version), /changed on disk/i);
    assert.equal(readFileSync(join(folder, name), "utf8"), text(file));
    const draft = await race((client, i) =>
      putEditorDraft(client, folder, name, previous?.revision ?? null, version, text(i)), /draft changed/i);
    assert.equal((await readEditorDraft(clients[0], folder, name))?.content, text(draft));
  }
  console.log("PASS concurrent registration and 25 rounds of file and draft conflicts", { clients: clients.length });
}

async function preview(one: LauncherClient, two: LauncherClient, port: number, target: string) {
  const result = await one.request({ type: "workspace", operation: { type: "openPreview", url: target } });
  assert(result.type === "workspace" && result.result.type === "servicePreview");
  const { preview_id, url } = result.result;
  const { host, pathname } = new URL(url);
  const visit = (path: string, cookie = "") => new Promise<{ code?: number, body: string, cookie?: string }>((done, fail) => {
    const req = httpRequest({ host: "127.0.0.1", port, path, headers: { Host: host, cookie } }, response => {
      let body = "";
      response.setEncoding("utf8");
      response.on("data", chunk => { body += chunk });
      response.on("end", () => done({ code: response.statusCode, body, cookie: response.headers["set-cookie"]?.[0].split(";")[0] }));
      response.on("error", fail);
    });
    req.on("error", fail);
    req.end();
  });
  const grant = await visit(pathname);
  assert(grant.code === 303 && grant.cookie);
  assert.equal((await visit(pathname)).code, 403);
  const close = (client: LauncherClient) => client.request({ type: "workspace", operation: { type: "closePreview", preview_id } });
  await close(two);
  assert.equal((await visit("/app", grant.cookie)).body, "daemon loopback");
  await close(one);
  assert.equal((await visit("/app", grant.cookie)).code, 403);
  console.log("PASS preview ingress, one-time ticket, owner-only revocation");
}

// Use only the scratch database. A signed in-place manager update has its
// own schema-compatibility gate and is exercised by test-daemon-update.sh.
async function withWorker(binary: string, port: number, check: (a: LauncherClient, b: LauncherClient) => Promise<void>, stress = false) {
  const child = spawn(binary, [
    "run", "--bind", "127.0.0.1:0", "--data-dir", join(home, "data"), "--no-background-quota",
  ], {
    cwd: home, stdio: ["ignore", "pipe", "inherit"],
    env: { NODE_ENV: "test", HOME: home, TMPDIR: home, PATH: process.env.PATH, XDG_DATA_HOME: home, XDG_CONFIG_HOME: home,
      LAUNCHER_DAEMON_TOKEN: token, LAUNCHER_PREVIEW_DOMAIN: "preview.invalid", LAUNCHER_PREVIEW_PORT: String(port) },
  });
  const exited = new Promise<void>(done => child.once("close", () => done()));
  const lines = createInterface({ input: child.stdout });
  const timer = setTimeout(() => child.kill("SIGKILL"), 90000);
  const clients: LauncherClient[] = [];
  try {
    const line = await new Promise<string>((ready, fail) => {
      lines.once("line", ready);
      child.once("error", fail);
      child.once("exit", () => fail(new Error("Daemon not ready")));
    });
    const { address, pid } = JSON.parse(line);
    assert.equal(pid, child.pid);
    assert.match(address, /^127\.0\.0\.1:\d+$/);
    for (let i = 0; i < (stress ? 8 : 2); i++) clients.push(new LauncherClient({ address, token, requestTimeoutMs: 15000 }));
    await Promise.all(clients.map(client => client.connect()));
    await check(clients[0], clients[1]);
    if (stress) await competingWriters(clients);
  } finally {
    for (const client of clients) { client.disconnect(); client.service.dispose(); }
    lines.close();
    if (child.exitCode === null && !child.signalCode) child.kill("SIGTERM");
    await exited;
    clearTimeout(timer);
  }
}

async function run() {
  const fixture = Bun.serve({ hostname: "127.0.0.1", port: 0, fetch: () => new Response("daemon loopback") });
  const spare = Bun.serve({ hostname: "127.0.0.1", port: 0, fetch: () => new Response() });
  const port = spare.port!;
  await spare.stop(true);
  const old = process.argv[3];
  const projectId = randomUUID();
  const path = join(home, "old project");
  const file = join(path, "旧 文档.txt");
  const draft = { text: "read 📌", attachments: [
    { path: file, mention: "@file", name: "旧 文档.txt", is_dir: false, is_image: false },
  ] };
  const drafts = { new_sessions: { [projectId]: draft } };
  try {
    if (old) await withWorker(resolve(old), port, async (client) => {
      mkdirSync(path);
      writeFileSync(file, "old");
      await client.request({ type: "saveTaskState", projects: [
        { id: projectId, name: "old project", path, created_at: 1 },
      ], liveSessionIds: [], sessions: [] });
      await client.request({ type: "saveComposerDrafts", drafts, generation: 1 });
    });
    await withWorker(cli, port, async (a, b) => {
      if (old) {
        const catalog = await a.request({ type: "loadTaskState" });
        assert(catalog.type === "taskState" && catalog.projects.some(p => p.id === projectId && p.path === path));
        const load = async () => {
          const response = await a.request({ type: "loadComposerDrafts" });
          assert(response.type === "composerDrafts");
          const saved = response.drafts.new_sessions?.[projectId];
          assert(saved && saved.text && saved.attachments);
          return saved;
        };
        const observed = await load();
        const tagged = inlineLegacyPaths({ text: observed.text!, attachments: observed.attachments! });
        assert.equal(tagged.text, draft.text + " " + file);
        const result = await a.request({ type: "compareComposerDraftChanges", changes: [{
          change: { target: { type: "newSession", projectId }, draft: tagged },
          expected: observed, writeId: randomUUID(),
        }] });
        assert.equal(result.type, "ack");
        await assert.rejects(b.request({ type: "saveComposerDrafts", drafts, generation: 2 }));
        assert.deepEqual(await load(), tagged);
        console.log("PASS legacy project and attachment survive migration and a stale whole-draft write");
      }
      await workspace(a, b);
      await preview(a, b, port, fixture.url.href);
    }, true);
  } finally {
    await fixture.stop(true);
  }
}
try { await run(); } finally { rmSync(home, { recursive: true, force: true }); }
