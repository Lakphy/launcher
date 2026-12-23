// bun scripts/test-daemon-transfers-e2e.ts [launcher-daemon-cli]
// Exercise both the public upload/download SDK and the on-wire transfer state
// machine. The worker, home directories and every source file are disposable.
import assert from "node:assert/strict";
import { execFileSync, spawn } from "node:child_process";
import { randomUUID } from "node:crypto";
import {
  existsSync, mkdirSync, mkdtempSync, readFileSync, readdirSync, realpathSync,
  rmSync, statSync, symlinkSync, writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { createInterface } from "node:readline";
import { setTimeout as delay } from "node:timers/promises";
import { LauncherClient } from "../packages/launcher-client/src/client";
import type { TransferEntry, TransferOperation } from "../packages/launcher-client/src/generated";
import { downloadEntries, resolveHostPath, uploadEntries, type UploadEntry } from "../packages/launcher-client/src/transfers";

const cli = resolve(process.argv[2] ?? "target/debug/launcher-daemon-cli");
// The worker also treats /tmp and /var/tmp as temporary. Keep ordinary
// fixtures outside those paths even when a CI runner sets TMPDIR=/tmp.
const regularBase = process.platform === "darwin"
  ? execFileSync("/usr/bin/getconf", ["DARWIN_USER_TEMP_DIR"], { encoding: "utf8" }).trim()
  : process.platform === "linux" ? "/dev/shm" : null;
const home = realpathSync(mkdtempSync(join(tmpdir(), "launcher-xfer-")));
const ordinary = join(regularBase ?? home, "ordinary 目录 " + randomUUID());
const temporary = join(home, "scratch");
const data = join(home, "data");
const store = join(data, "attachments");
const token = randomUUID();
const chunk = 256 * 1024;

async function withWorker(check: (one: LauncherClient, two: LauncherClient) => Promise<void>) {
  const child = spawn(cli, [
    "run", "--bind", "127.0.0.1:0", "--data-dir", data, "--no-background-quota",
  ], {
    cwd: home, stdio: ["ignore", "pipe", "inherit"],
    env: {
      NODE_ENV: "test", HOME: home, USERPROFILE: home, TMPDIR: temporary, TEMP: temporary, TMP: temporary,
      PATH: process.env.PATH, SystemRoot: process.env.SystemRoot, APPDATA: home, LOCALAPPDATA: home,
      XDG_DATA_HOME: home, XDG_CONFIG_HOME: home, LAUNCHER_DAEMON_TOKEN: token,
    },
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
    const one = new LauncherClient({ address, token, requestTimeoutMs: 15000 });
    const two = new LauncherClient({ address, token, requestTimeoutMs: 15000 });
    clients.push(one, two);
    await Promise.all(clients.map(client => client.connect()));
    await check(one, two);
  } finally {
    for (const client of clients) { client.disconnect(); client.service.dispose(); }
    lines.close();
    if (child.exitCode === null && !child.signalCode) child.kill("SIGTERM");
    await exited;
    clearTimeout(timer);
  }
}

async function slowRead(one: LauncherClient, two: LauncherClient) {
  // Same pause as a delayed cloud-volume read, after beginUpload has returned.
  const result = await uploadEntries(one, "slow.bin", [{
    components: [], isDir: false, size: 2,
    read: async () => { await delay(500); return new Uint8Array([1, 2]); },
  }]);
  const { files } = await downloadEntries(two, result.path);
  assert.deepEqual(files[0]?.bytes, new Uint8Array([1, 2]));
  console.log("PASS delayed device read keeps active transfer alive");
}
async function rpc(client: LauncherClient, operation: TransferOperation) {
  const response = await client.request({ type: "transfer", operation });
  assert(response.type === "transfer");
  return response.result;
}

function directory(...components: string[]): TransferEntry {
  return { components, isDir: true, size: 0 };
}

function source(bytes: Uint8Array, ...components: string[]) {
  return {
    components, isDir: false, size: bytes.length,
    read: async (offset: number, count: number) => bytes.subarray(offset, offset + count),
  };
}

const bytes = Uint8Array.from({ length: 2 * chunk + 71 }, (_, i) => (i * 17 + (i >> 16)) % 256);
const entry = { components: [], isDir: false, size: bytes.length };

async function reference(one: LauncherClient, two: LauncherClient) {
  const folder = ordinary;
  const file = join(folder, "文件 📌.bin");
  writeFileSync(file, bytes);
  const original = await resolveHostPath(one, folder);
  assert.equal(original.is_dir, true);
  assert.equal(original.blob_reference, null);
  assert.equal(realpathSync(original.path), realpathSync(folder));
  const info = statSync(file, { bigint: true });
  const key = info.dev + ":" + info.ino;
  const identity = process.platform === "win32" ? null : { entry: key, target: key };
  const direct = await rpc(one, { type: "resolvePath", path: file, identity });
  assert(direct.type === "resolved" && !direct.isDir && !direct.reference);
  assert.equal(realpathSync(direct.path), realpathSync(file));
  await assert.rejects(rpc(two, { type: "resolvePath", path: file, identity: { entry: "other", target: "other" } }),
    /same file/);
  console.log("PASS stable file and directory reference the originals, mismatched identity rejected");

  const tempFolder = join(temporary, "临时 📁");
  const fileName = "copy.bin";
  const tempFile = join(tempFolder, fileName);
  mkdirSync(join(tempFolder, "空"), { recursive: true });
  writeFileSync(tempFile, bytes);
  const copy = await resolveHostPath(one, tempFile);
  const tree = await resolveHostPath(two, tempFolder);
  assert(copy.blob_reference && tree.blob_reference && copy.blob_reference !== tree.blob_reference);
  assert(tree.is_dir && !copy.is_dir);
  rmSync(tempFolder, { recursive: true });
  assert.deepEqual(readFileSync(copy.path), Buffer.from(bytes));
  assert(statSync(join(tree.path, "空")).isDirectory());
  const child = await resolveHostPath(one, join(tree.path, fileName));
  assert.equal(child.blob_reference, tree.blob_reference);
  assert.deepEqual((await downloadEntries(two, child.path)).files[0]?.bytes, bytes);
  console.log("PASS temporary files and folders survive source deletion, reselecting a child preserves ownership");

  const snapshot = await rpc(one, { type: "beginDownload", path: file });
  assert(snapshot.type === "ready");
  writeFileSync(file, new Uint8Array(bytes.length).fill(9));
  const read = { type: "readChunk", id: snapshot.id, offset: 0 } as const;
  const first = await rpc(one, read);
  assert(first.type === "chunk");
  assert.deepEqual(Buffer.from(first.data, "base64"), Buffer.from(bytes.subarray(0, chunk)));
  assert.deepEqual(await rpc(one, read), first);
  await rpc(one, { type: "cancel", id: snapshot.id });
  assert.deepEqual(readFileSync(file), Buffer.alloc(bytes.length, 9));
  console.log("PASS download reads a consistent snapshot, including repeated reads after the host file changed");
}

async function roundTrip(one: LauncherClient, two: LauncherClient) {
  const tail = new Uint8Array([255, 0, 255, 128]);
  const manifest: UploadEntry[] = [
    directory(), directory("子目录"), directory("空文件夹"),
    source(new Uint8Array(0), "zero"), source(bytes, "子目录", "🧪.bin"), source(tail, "end.bin"),
  ];
  const progress: number[] = [];
  const uploaded = await uploadEntries(one, "目录 文件", manifest, {
    progress(completed, total) {
      assert.equal(total, bytes.length + tail.length);
      progress.push(completed);
    },
  });
  assert.deepEqual(progress, [chunk, chunk * 2, bytes.length, bytes.length + tail.length]);
  assert(uploaded.is_dir && uploaded.blob_reference);
  const downloaded = await downloadEntries(two, uploaded.path);
  assert.equal(downloaded.name, uploaded.name);
  assert.equal(downloaded.files.length, manifest.length);
  for (const item of manifest) {
    const found = downloaded.files.find(f => f.components.join("/") === item.components.join("/"));
    assert(found);
    assert.equal(found.isDir, item.isDir);
    assert.deepEqual(found.bytes, item.read ? await item.read(0, item.size) : new Uint8Array(0));
  }
  console.log("PASS Unicode tree, empty files and directories, multi-chunk binary and exact progress");

  const transfers = Array.from({ length: 12 }, (_, i) => new Uint8Array(chunk + i).fill(i));
  const uploadedFiles = await Promise.all(transfers.map(payload => uploadEntries(one, "same.bin", [source(payload)])));
  assert.equal(new Set(uploadedFiles.map(file => file.path)).size, transfers.length);
  await Promise.all(uploadedFiles.map(async (file, i) => {
    assert.deepEqual((await downloadEntries(two, file.path)).files[0]?.bytes, transfers[i]);
  }));
  console.log("PASS 12 same-name uploads and downloads submitted together produce 12 independent files");
}

async function limits(one: LauncherClient, two: LauncherClient) {
  const payload = new Uint8Array(32 * 1024 * 1024);
  for (let i = 0; i < payload.length; i += chunk) payload.fill(i / chunk, i, i + chunk);
  const largest = await uploadEntries(one, "32 MiB.bin", [source(payload)]);
  const { files } = await downloadEntries(two, largest.path);
  assert.deepEqual(files[0]?.bytes, payload);
  console.log("PASS exact 32 MiB, 128 distinct chunks in each direction");

  const entries = [directory(), ...Array.from({ length: 4096 }, (_, i) => ({
    components: ["child-" + i], size: 0, isDir: false,
  }))];
  const folder = await uploadEntries(one, "4096", entries);
  const names = (await downloadEntries(two, folder.path)).files.map(f => f.components.join("/"));
  assert.deepEqual(names.sort(), entries.map(e => e.components.join("/")).sort());
  await assert.rejects(rpc(one, { type: "beginUpload", name: "4097", entries: [...entries, directory("extra")] }),
    /entry count/);
  console.log("PASS exactly 4,096 children round trip, one additional entry rejected");
}

async function begin(client: LauncherClient) {
  const reply = await rpc(client, { type: "beginUpload", name: "partial.bin", entries: [entry] });
  assert(reply.type === "ready");
  return reply.id;
}

function pendingPath(id: string) { return join(store, "." + id + ".tmp"); }
function writePart(id: string) {
  return { type: "writeChunk", id, offset: 0, data: "AQI=" } as const;
}

async function lifecycle(one: LauncherClient, two: LauncherClient) {
  const id = await begin(one);
  const write = writePart(id);
  const partial = { type: "progress", offset: 2, total: bytes.length };
  assert.deepEqual(await rpc(one, write), partial);
  assert.deepEqual(await rpc(one, write), partial);
  assert(existsSync(pendingPath(id)));
  assert(!existsSync(join(store, id)));
  await assert.rejects(rpc(two, { type: "status", id }), /expired/);
  await assert.rejects(rpc(two, write), /expired/);
  await assert.rejects(rpc(two, { type: "finish", id }), /expired/);
  await rpc(two, { type: "cancel", id });
  assert.deepEqual(await rpc(one, { type: "status", id }), partial);
  await assert.rejects(rpc(one, { ...write, data: "AwQ=" }), /different bytes/);
  assert(!existsSync(pendingPath(id)) && !existsSync(join(store, id)));
  console.log("PASS second client cannot resume, change, finish or cancel another transfer, conflicting retry rejected");

  const lost = await begin(one);
  await rpc(one, writePart(lost));
  one.disconnect();
  for (let i = 0; i < 100 && existsSync(pendingPath(lost)); i++) await delay(20);
  assert(!existsSync(pendingPath(lost)) && !existsSync(join(store, lost)));
  await one.connect();
  await assert.rejects(rpc(one, { type: "status", id: lost }), /expired/);
  console.log("PASS disconnect removes staging, a reconnected client cannot resume stale handles");

  const before = readdirSync(store).sort();
  const cancel = new AbortController();
  await assert.rejects(uploadEntries(one, "cancelled.bin", [source(bytes)], {
    signal: cancel.signal, progress: () => cancel.abort(),
  }), /cancelled/);
  await assert.rejects(uploadEntries(one, "truncated.bin", [
    { ...source(bytes), read: async () => new Uint8Array(1) },
  ]), /Source file changed/);
  await assert.rejects(uploadEntries(one, "lost.bin", [{
    ...source(bytes),
    read: async (offset, length) => {
      one.disconnect();
      await one.connect();
      return bytes.subarray(offset, offset + length);
    },
  }]), /Connection changed/);
  for (let i = 0; i < 100 && readdirSync(store).length !== before.length; i++) await delay(20);
  assert.deepEqual(readdirSync(store).sort(), before);
  console.log("PASS SDK cancellation, interrupted read and connection replacement never publish partial files");

  const controller = new AbortController();
  const started = Promise.withResolvers<void>();
  const late = Promise.withResolvers<Uint8Array>();
  const blocked = uploadEntries(one, "cloud.bin", [{
    ...entry, read: () => { started.resolve(); return late.promise; },
  }], { signal: controller.signal });
  await started.promise;
  assert(readdirSync(store).some(name => name.endsWith(".tmp")));
  controller.abort();
  // Fallback bounds the regression case without unblocking a successful run.
  const fallback = setTimeout(() => late.reject(new Error("Device read still blocks cancellation")), 3000);
  try {
    await assert.rejects(blocked, /cancelled/);
    assert.deepEqual(readdirSync(store).sort(), before);
  } finally {
    clearTimeout(fallback);
    late.resolve(bytes.subarray(0, chunk));
  }
  console.log("PASS cancelling a stalled cloud read releases staging before local I/O completes");
}

async function rejected(one: LauncherClient) {
  const before = readdirSync(store).sort();
  const upload = (name: string, entries: TransferEntry[]) =>
    rpc(one, { type: "beginUpload", name, entries });
  for (const name of ["../file", "NUL.txt", "file.", "a\\b"]) {
    await assert.rejects(upload(name, [entry]), /invalid transfer component|reserved transfer name/);
  }
  await assert.rejects(upload("large", [{ ...entry, size: 32 * 1024 * 1024 + 1 }]), /32 MB/);
  await assert.rejects(upload("tree", [directory(), directory("a", "b")]), /missing directory/);
  await assert.rejects(upload("tree", [directory(), directory("é"), directory("e\u0301")]), /duplicate transfer path/);
  await assert.rejects(upload("tree", [directory(), directory("a"), directory("A")]), /duplicate transfer path/);
  await assert.rejects(rpc(one, { type: "beginDownload", path: "relative" }), /host path/);
  await assert.rejects(resolveHostPath(one, "relative"), /absolute/);
  if (process.platform !== "win32") {
    const link = join(temporary, "link");
    symlinkSync(ordinary, link);
    await assert.rejects(rpc(one, { type: "beginDownload", path: link }), /links and special files/);
  }
  await assert.rejects(rpc(one, { type: "finish", id: await begin(one) }), /incomplete transfer/);
  await assert.rejects(rpc(one, { ...writePart(await begin(one)), offset: 2 }), /unexpected transfer offset/);
  await assert.rejects(rpc(one, { type: "readChunk", id: await begin(one), offset: 0 }), /wrong transfer direction/);
  assert.deepEqual(readdirSync(store).sort(), before);
  console.log("PASS invalid names, duplicate paths, missing parents, oversized, incomplete and out-of-order transfers leave no files");
}

let created = false;
try {
  mkdirSync(ordinary);
  created = true;
  mkdirSync(temporary);
  await withWorker(async (one, two) => {
    for (const client of [one, two]) {
      assert(client.daemonInfo?.capabilities.includes("pathTransfers"));
      assert(client.daemonInfo?.capabilities.includes("dedicatedTransfers"));
    }
    await reference(one, two);
    await roundTrip(one, two);
    await lifecycle(one, two);
    await rejected(one);
    await slowRead(one, two);
    await limits(one, two);
    assert(!readdirSync(store).some(name => name.endsWith(".tmp")));
  });
} finally {
  if (created) rmSync(ordinary, { recursive: true, force: true });
  rmSync(home, { recursive: true, force: true });
}
