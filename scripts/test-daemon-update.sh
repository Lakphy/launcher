#!/usr/bin/env bash
# Inputs are the isolated predecessor build's CLI (alongside its worker and
# manager) and the current platform .tgz. No service registration or publishing.
set -euo pipefail
umask 077
cli="${1:?absolute path to predecessor launcher-daemon-cli}"
archive="${2:?absolute path to new platform .tgz}"
[[ "$cli" = /* && "$archive" = /* ]] || exit 2
signer="$(cd "$(dirname "$0")" && pwd)/sign-daemon-update.mjs"
sandbox="$(mktemp -d "${TMPDIR:-/tmp}/launcher-update.XXXXXXXX")"
trap 'rm -rf "$sandbox"' EXIT
cd "$sandbox"
env -i HOME="$PWD" TMPDIR="$PWD" XDG_DATA_HOME="$PWD/data" XDG_CONFIG_HOME="$PWD/config" \
  PATH="$PATH" node --input-type=module - "$cli" "$archive" "$signer" <<'JS'
import assert from "node:assert/strict";
import { execFileSync, spawn, spawnSync } from "node:child_process";
import { generateKeyPairSync, randomUUID } from "node:crypto";
import { once } from "node:events";
import {
  existsSync,
  mkdirSync,
  readFileSync,
  realpathSync,
  renameSync,
  writeFileSync,
} from "node:fs";
import { createServer } from "node:net";
import { join, resolve } from "node:path";
import { createInterface } from "node:readline";
import { setTimeout as delay } from "node:timers/promises";

const [, , cli, archive, signer] = process.argv;
const key = resolve("test-signing-key.pem");
const { privateKey } = generateKeyPairSync("ed25519");
writeFileSync(key, privateKey.export({ type: "pkcs8", format: "pem" }), { mode: 0o600 });
const mirror = resolve("mirror");
const trust = execFileSync(process.execPath, [
  signer,
  "--package",
  archive,
  "--from-cli",
  cli,
  "--out",
  mirror,
  "--sequence",
  "1",
  "--key",
  key,
]);
const index = join(mirror, "stable.json");
const signed = readFileSync(index);
const target = JSON.parse(JSON.parse(signed).payload);
const server = createServer();
await new Promise((res, rej) => server.once("error", rej).listen(0, "127.0.0.1", res));
const bind = "127.0.0.1:" + server.address().port;
await new Promise((res) => server.close(res));
const query = (args, env = process.env, expected = 0) => {
  const r = spawnSync(cli, [...args, "--json"], { encoding: "utf8", env, timeout: 25_000 });
  if (r.error) throw r.error;
  assert.equal(
    r.status,
    expected,
    "CLI " + args.slice(0, 2).join(" ") + " failed: " + r.stdout + " " + r.stderr,
  );
  return JSON.parse(r.stdout);
};
const home = query(["init", "--instance", "home", "--bind", bind, "--no-background-quota"]);
const root = realpathSync(home.root);
assert(root.startsWith(realpathSync(process.cwd()) + "/"));
const updates = join(root, "updates");
writeFileSync(join(updates, "trust.json"), trust, { mode: 0o600 });
const old = query(["--version", "--instance", "home"]);
assert.equal(old.cliVersion, target.sourceVersion);
const client = (n) => {
  const dir = resolve(n);
  mkdirSync(dir);
  const env = { ...process.env, HOME: dir, XDG_DATA_HOME: dir };
  const remote = (...args) => query(["remote", ...args], env);
  remote.reject = (code, ...args) => query(["remote", ...args], env, code);
  return remote;
};
const a = client("client-A"),
  b = client("client-B");
const request = (id, idle = false, alias = "home") => [
  "update",
  alias,
  "--to",
  target.version,
  ...(idle ? ["--when-idle"] : ["--no-wait"]),
  "--request-id",
  id,
  "--yes",
];
const operations = () => JSON.parse(readFileSync(join(updates, "journal.json"))).operations;
const journal = () => operations().at(-1);
let manager;
async function start(name = "home", expected = home) {
  manager = spawn(cli, ["service", "run", "--instance", name], { stdio: ["ignore", "pipe", "inherit"] });
  const lines = createInterface({ input: manager.stdout });
  const first = await new Promise((res, rej) => {
    const timer = setTimeout(() => rej(Error("startup timed out")), 20000);
    lines.once("line", (line) => {
      clearTimeout(timer);
      res(line);
    });
    manager.once("error", rej);
    manager.once("exit", () => {
      clearTimeout(timer);
      rej(Error("startup failed"));
    });
  });
  const ready = JSON.parse(first);
  assert.equal(ready.workerReady, true);
  assert.equal(ready.instanceId, expected.instanceId);
  assert.equal(ready.address, bind);
}
async function stop() {
  if (!manager || manager.exitCode !== null || manager.signalCode) return;
  const stopped = new Promise((res) => manager.once("exit", res));
  manager.kill("SIGTERM");
  const kill = setTimeout(() => manager.kill("SIGKILL"), 20000);
  try {
    await stopped;
  } finally {
    clearTimeout(kill);
  }
  assert.equal(manager.exitCode, 0);
}
async function waitFor(check, label, timeout = 75000) {
  const end = Date.now() + timeout;
  while (Date.now() < end) {
    if (check()) return;
    if (manager.exitCode !== null || manager.signalCode)
      throw Error("Manager exited while waiting for " + label);
    await delay(100);
  }
  throw Error("Timeout waiting for " + label + ", last phase " + journal()?.state);
}
async function terminal(id, state) {
  await waitFor(() => journal()?.state === state, state);
  let info;
  await waitFor(() => {
    try {
      info = b("update-status", "home", "--request-id", id);
      return info.state === state;
    } catch {
      return false;
    }
  }, state + " over management");
  assert.equal(info.operationId, journal().id);
  return info;
}

// Populate the same store used by the real worker over its business socket.
// Checking every body after reopening also exercises cold reads beyond the
// resident transcript window. No provider or external workspace is involved.
const created = Math.floor(Date.now() / 1000);
const project = { id: randomUUID(), name: "Test", path: process.cwd(), created_at: created };
const sessions = Array.from({ length: 1000 }, (_, i) => ({
  id: randomUUID(), project_id: project.id, title: "Session " + i,
  provider: "codex", runtime_mode: "ask", status: "idle",
  created_at: created, updated_at: created, provider_cursor: null,
  transcript_blocks: [], turns: [], detail_loaded: true,
  messages: [{
    id: randomUUID(), turn_id: null, role: "user", content: "历史内容 " + i,
    created_at: created, streaming: false,
  }],
}));
async function checkHistory(info, seed = false) {
  const socket = new WebSocket("ws://" + bind + "/v1");
  const next = (event) => once(socket, event, { signal: AbortSignal.timeout(10000) });
  const exchange = async (message) => {
    const response = next("message");
    socket.send(JSON.stringify(message));
    return JSON.parse((await response)[0].data);
  };
  const runtimeId = randomUUID();
  const request = async (command) => {
    const requestId = randomUUID();
    const reply = await exchange({
      type: "request", requestId, sessionId: command.sessionId ?? project.id, runtimeId, command,
    });
    assert.equal(reply.requestId, requestId);
    assert.equal(reply.outcome.status, "ok", reply.outcome.message);
    return reply.outcome.payload;
  };
  try {
    await next("open");
    const hello = await exchange({
      type: "hello", clientId: randomUUID(), token: readFileSync(home.tokenFile, "utf8").trim(),
      protocolVersion: info.protocolVersion, resumeFrom: [],
    });
    assert.equal(hello.epoch, info.epoch);
    if (seed) {
      await request({
        type: "saveTaskState", projects: [project], liveSessionIds: [], sessions, compactAck: true,
      });
    }
    const catalog = await request({ type: "loadTaskState" });
    const titles = new Map(catalog.sessions.map((s) => [s.id, s.title]));
    assert.equal(catalog.sessions.length, sessions.length);
    for (const expected of sessions) {
      assert.equal(titles.get(expected.id), expected.title);
      const { session } = await request({ type: "hydrateSession", sessionId: expected.id });
      assert.equal(session.id, expected.id);
      assert.equal(session.messages.length, 1);
      assert.equal(session.messages[0].id, expected.messages[0].id);
      assert.equal(session.messages[0].content, expected.messages[0].content);
    }
  } finally {
    if (socket.readyState === WebSocket.OPEN) {
      const closed = next("close");
      socket.close();
      await closed;
    } else {
      socket.close();
    }
  }
}
try {
  await start();
  for (const client of [a, b]) {
    const status = client(
      "add",
      "home",
      "--address",
      "ws://" + bind,
      "--token-file",
      home.tokenFile,
    );
    assert.equal(status.instanceId, home.instanceId);
  }
  const bad = JSON.parse(signed);
  bad.payload = bad.payload.replace('"sequence":1', '"sequence":2');
  writeFileSync(index, JSON.stringify(bad));
  assert.throws(() => a("update", "home", "--check"));
  writeFileSync(index, signed);
  const check = a("update", "home", "--check");
  assert.equal(check.targetVersion, target.version);
  assert.equal(check.expectedBuildId, old.buildId);
  assert.equal(check.targetDigest, target.archiveSha256);
  console.log("PASS locally pinned signature, exact package and current build");
  const packageCopy = join(
    mirror,
    target.packageName.slice(1).replace("/", "-") + "-" + target.version + ".tgz",
  );
  assert(realpathSync(packageCopy).startsWith(realpathSync(mirror) + "/"));
  const contents = readFileSync(packageCopy);
  writeFileSync(packageCopy, contents.subarray(1));
  const corrupt = randomUUID();
  a(...request(corrupt));
  const refusal = await terminal(corrupt, "failed");
  assert.equal(refusal.error, "invalidArchive");
  assert.equal(b("version", "home").buildId, old.buildId);
  writeFileSync(packageCopy, contents);
  console.log("PASS archive length and digest mismatch fail before switching");
  // A business peer without supportsResync remains an idle blocker. Keep it
  // separate from both management credentials until revocation is confirmed.
  const invite = resolve("invite.json");
  b("pair-code", "home", "--out", invite);
  const guest = a("pair", "guest", "--invite-file", invite, "--token-file", resolve("guest-token"));
  const before = b("version", "home");
  await checkHistory(before, true);
  console.log("PASS persisted 1000 sessions via the business API");
  const legacy = new WebSocket("ws://" + bind + "/v1");
  const event = (name) => once(legacy, name, { signal: AbortSignal.timeout(5000) });
  const revoked = randomUUID();
  try {
    await event("open");
    const response = event("message");
    legacy.send(JSON.stringify({
      type: "hello", clientId: randomUUID(), token: readFileSync(home.tokenFile, "utf8").trim(),
      protocolVersion: before.protocolVersion, resumeFrom: [],
    }));
    const hello = JSON.parse((await response)[0].data);
    assert.equal(hello.type, "hello");
    assert.equal(hello.epoch, before.epoch);
    const count = operations().length;
    const blocked = b("update", "home", "--check");
    assert.equal(blocked.canApplyNow, false);
    assert.equal(blocked.canSchedule, true);
    const connected = (v) => v.blockers.some((x) => x.kind === "connectedClient" && x.count > 0);
    assert(connected(blocked));
    const busy = a.reject(5, ...request(randomUUID()));
    assert.equal(busy.error.code, "busy");
    assert(connected(busy));
    assert.equal(operations().length, count);
    const pending = a(...request(revoked, true, "guest"));
    assert.equal(pending.state, "waitingForIdle");
    assert(connected(pending));
    const retried = a(...request(revoked, true, "guest"));
    assert.equal(retried.operationId, pending.operationId);
    assert.equal(a.reject(5, ...request(revoked, false, "guest")).error.code, "updateConflict");
    assert.equal(operations().length, count + 1);
    assert.equal(b("revoke", "home", "--device-id", guest.deviceId, "--yes").revoked, true);
    assert.equal(a.reject(4, "version", "guest").error.code, "authenticationFailed");
    assert.equal(legacy.readyState, WebSocket.OPEN);
  } finally {
    legacy.close();
  }
  await terminal(revoked, "cancelled");
  assert.equal(b("version", "home").epoch, before.epoch);
  assert.equal(b("version", "home").buildId, old.buildId);
  console.log("PASS legacy busy, idempotent idle request and cancellation after owner revocation");
  // Take the mirror offline only after the durable acceptance. Waiting
  // requests survive the originating client and a manager restart.
  const waiting = randomUUID();
  const booked = a(...request(waiting, true));
  assert(booked.operationId);
  renameSync(index, index + ".offline");
  await stop();
  await start();
  const observed = b("update-status", "home", "--request-id", waiting);
  assert.equal(observed.operationId, booked.operationId);
  const cancelled = b("update-cancel", "home", "--operation-id", booked.operationId);
  assert.equal(cancelled.state, "cancelled");
  await terminal(waiting, "cancelled");
  renameSync(index + ".offline", index);
  console.log("PASS durable idle reservation, offline restart and cross-client cancellation");
  // During the pre-commit health window make one candidate component
  // unavailable. Never touch the packaged inputs or replace live data.
  const fail = randomUUID();
  const rollbackStart = performance.now();
  a(...request(fail));
  await waitFor(() => journal()?.state === "verifying", "candidate health window");
  await delay(2000);
  assert.equal(journal().state, "verifying");
  const candidate = join(root, "releases", target.buildId, "launcher-manager");
  assert(realpathSync(candidate).startsWith(root + "/releases/"));
  renameSync(candidate, candidate + ".held");
  await terminal(fail, "rolledBack");
  const rollbackMs = Math.round(performance.now() - rollbackStart);
  const restored = b("version", "home");
  assert.equal(restored.managerBuildId, old.buildId);
  assert.equal(restored.serverCliBuildId, old.buildId);
  assert.equal(restored.buildId, old.buildId);
  await checkHistory(restored);
  renameSync(candidate + ".held", candidate);
  console.log("PASS failed pre-commit check rolls back all three components");
  const accepted = randomUUID();
  const joined = randomUUID();
  const blocker = new WebSocket("ws://" + bind + "/v1");
  const watched = (name) => once(blocker, name, { signal: AbortSignal.timeout(5000) });
  const updateStart = performance.now();
  const operationCount = operations().length;
  let idleStart;
  try {
    await watched("open");
    const response = watched("message");
    blocker.send(JSON.stringify({
      type: "hello", clientId: randomUUID(), token: readFileSync(home.tokenFile, "utf8").trim(),
      protocolVersion: restored.protocolVersion, resumeFrom: [],
    }));
    assert.equal(JSON.parse((await response)[0].data).epoch, restored.epoch);
    const reserved = a(...request(accepted, true));
    assert.equal(reserved.state, "waitingForIdle");
    assert(reserved.blockers.some(({kind}) => kind === "connectedClient"));
    // The submitting CLI has exited. A second CLI joins the same release.
    const also = b(...request(joined, true));
    assert.equal(also.operationId, reserved.operationId);
    await delay(600);
    assert.equal(journal().state, "waitingForIdle");
    assert.equal(operations().length, operationCount + 1);
  } finally {
    idleStart = performance.now();
    blocker.close();
  }
  const completed = await terminal(accepted, "succeeded");
  const afterJoin = await terminal(joined, "succeeded");
  assert.equal(afterJoin.requestId, joined);
  assert.equal(completed.operationId, afterJoin.operationId);
  assert.equal(operations().length, operationCount + 1);
  const afterIdleMs = Math.round(performance.now() - idleStart);
  console.log("PASS two independent requests join, then switch once after the old client leaves");
  const updateMs = Math.round(performance.now() - updateStart);
  const updated = b("version", "home");
  for (const field of ["managerVersion", "serverCliVersion", "runningVersion"])
    assert.equal(updated[field], target.version);
  for (const field of ["managerBuildId", "serverCliBuildId", "buildId"])
    assert.equal(updated[field], target.buildId);
  assert.equal(updated.instanceId, home.instanceId);
  assert.notEqual(updated.epoch, restored.epoch);
  assert.equal(query(["--version", "--instance", "home"]).buildId, target.buildId);
  const routed = query(["remote", "version", "ws://" + bind], {
    ...process.env, LAUNCHER_DAEMON_TOKEN: readFileSync(home.tokenFile, "utf8").trim(),
  });
  assert.equal(routed.cliBuildId, target.buildId);
  assert.equal(routed.runningVersion, target.version);
  assert.equal(JSON.parse(readFileSync(join(root, "previous.json"))).buildId, old.buildId);
  assert(existsSync(join(updates, journal().id + ".sqlite")));
  await checkHistory(updated);
  console.log(JSON.stringify({
    metric: "update.requestToTerminal", sessions: sessions.length, updateMs, afterIdleMs, rollbackMs,
  }));
  console.log("PASS signed whole-service switch, new epoch, durable result and old CLI routing");
  await stop();
  await start();
  const restarted = b("version", "home");
  assert.equal(restarted.instanceId, home.instanceId);
  assert.notEqual(restarted.epoch, updated.epoch);
  for (const field of ["managerBuildId", "serverCliBuildId", "buildId"])
    assert.equal(restarted[field], target.buildId);
  const result = await terminal(accepted, "succeeded");
  const count = operations().length;
  assert.equal(a(...request(accepted, true)).operationId, result.operationId);
  assert.equal(operations().length, count);
  console.log("PASS restart keeps the selected release and replays the original result");
  await stop();
  const releaseCli = join(root, "releases", target.buildId, "launcher-daemon");
  const bootstrap = join(root, "launcher-bootstrap");
  renameSync(bootstrap, bootstrap + ".held");
  const repair = JSON.parse(
    execFileSync(releaseCli, ["service", "repair", "--instance", "home", "--json"], {
      timeout: 15_000,
    }),
  );
  assert.equal(repair.bootstrapRepaired, true);
  const fixed = JSON.parse(
    execFileSync(bootstrap, ["--version", "--instance", "home", "--json"], { timeout: 15_000 }),
  );
  assert.equal(fixed.buildId, target.buildId);
  await start();
  const repaired = b("version", "home");
  await checkHistory(repaired);
  console.log("PASS 1000 session and message identities and bodies after rollback, update and repair");
  assert.equal(repaired.instanceId, home.instanceId);
  assert.equal(repaired.buildId, target.buildId);
  console.log("PASS offline bootstrap repair preserves the current version and instance");
  assert.equal(b("version", "home").epoch, repaired.epoch);
  await stop();
  const sibling = query(["init", "--instance", "isolated", "--bind", bind, "--no-background-quota"]);
  assert.notEqual(sibling.instanceId, home.instanceId);
  // With multiple local instances, host-independent `--version` stays on the
  // invoked CLI instead of guessing an instance, while host commands require
  // explicit `--instance NAME`.
  assert.equal(query(["--version"]).buildId, old.buildId);
  assert.equal(query(["doctor"], process.env, 2).error.code, "configuration");
  assert.equal(query(["--version", "--instance", "isolated"]).buildId, old.buildId);
  assert.equal(query(["--version", "--instance", "home"]).buildId, target.buildId);
  console.log("PASS two instances keep distinct CLI releases and require unambiguous selection");
  // Reuse the released port, with a new identity and no active business peers.
  // A regular immediate request must finish without an idle reservation.
  writeFileSync(join(sibling.root, "updates", "trust.json"), trust, { mode: 0o600 });
  await start("isolated", sibling);
  for (const client of [a, b]) {
    const info = client("add", "isolated", "--address", "ws://" + bind, "--token-file", sibling.tokenFile);
    assert.equal(info.instanceId, sibling.instanceId);
    assert.equal(info.buildId, old.buildId);
  }
  const immediate = randomUUID();
  const started = performance.now();
  const receipt = a(...request(immediate, false, "isolated"));
  assert.equal(receipt.state, "staging");
  await waitFor(() => {
    try {
      const status = b("update-status", "isolated", "--request-id", immediate);
      return status.operationId === receipt.operationId && status.state === "succeeded";
    } catch {
      return false;
    }
  }, "immediate update over management");
  const done = b("version", "isolated");
  assert.equal(done.instanceId, sibling.instanceId);
  for (const field of ["managerBuildId", "serverCliBuildId", "buildId"])
    assert.equal(done[field], target.buildId);
  assert.equal(query(["--version", "--instance", "isolated"]).buildId, target.buildId);
  assert.equal(operations().length, count);
  console.log("PASS immediate switch on a second instance in " + Math.round(performance.now() - started) + " ms");
} finally {
  await stop();
}
JS
