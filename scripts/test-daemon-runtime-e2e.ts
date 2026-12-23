// bun scripts/test-daemon-runtime-e2e.ts [launcher-daemon-cli]
// POSIX only. Real daemon, real SDK/WebSockets and Pi driver, deterministic
// local RPC process. No credentials, installed AI provider or network service.
import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { randomUUID } from "node:crypto";
import { appendFileSync, mkdirSync, mkdtempSync, readFileSync, realpathSync, renameSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { createInterface } from "node:readline";
import { LauncherClient } from "../packages/launcher-client/src/client";
import { editPaths, pendingPath } from "../packages/launcher-client/src/path-tags";
import { uploadEntries } from "../packages/launcher-client/src/transfers";
import { listTerminals, TerminalSession, type TerminalStatus } from "../packages/launcher-client/src/terminal";
import type { AgentSession, Command, QueuedMessage } from "../packages/launcher-client/src/generated";

const challenge = "confirm-fixture";
const prefix = "请读取 📎 ";
async function localPi() {
  const home = realpathSync(process.env.HOME!);
  assert.equal(home, process.argv[3]);
  assert.equal(home, realpathSync(tmpdir()));
  // Record inputs at the process boundary to detect duplicate side effects,
  // even if the transcript hides them.
  const log = (message: unknown) => appendFileSync(join(home, "trace.jsonl"), JSON.stringify(message) + "\n");
  const send = (message: unknown) => console.log(JSON.stringify(message));
  const finish = (text: string) => {
    send({ type: "message_end", message: { role: "assistant", content: [{ type: "text", text }] } });
    send({ type: "agent_settled" });
  };
  log({ type: "launch", cwd: process.cwd() });
  for await (const line of createInterface({ input: process.stdin })) {
    const input = JSON.parse(line);
    log(input);
    const { type, id, message } = input;
    if (type === "extension_ui_response") {
      if (!input.cancelled) finish(input.confirmed ? "approved" : "denied");
      continue;
    }
    const data = type === "get_state" ? { sessionId: "fixture-session" } : {};
    send({ type: "response", id, command: type, success: true, data });
    if (type === "abort") send({ type: "agent_settled" });
    if (type !== "prompt") continue;
    send({ type: "agent_start" });
    if (message === "confirm") {
      send({ type: "extension_ui_request", method: "confirm", id: challenge, title: "Test only", message: "Continue?" });
    } else if (message.startsWith(prefix)) {
      const path = realpathSync(message.slice(prefix.length));
      assert(path.startsWith(join(home, "data") + "/"));
      finish(readFileSync(path, "utf8"));
    } else if (message !== "hold") finish("echo " + message);
  }
}

async function until<T>(label: string, read: () => Promise<T>, ready: (value: T) => boolean): Promise<T> {
  const deadline = performance.now() + 8000;
  for (;;) {
    const value = await read();
    if (ready(value)) return value;
    if (performance.now() >= deadline) throw new Error(label + " timed out. Last observation " + JSON.stringify(value));
    await Bun.sleep(30);
  }
}

async function terminal(a: LauncherClient, b: LauncherClient, cwd: string) {
  const terminalId = randomUUID();
  const runtimeId = randomUUID();
  const view = (client: LauncherClient, existing: boolean) => {
    const bytes: Buffer[] = [];
    let status: TerminalStatus | undefined;
    const session = new TerminalSession({ terminalId, runtimeId, cwd, existing }, {
      changed: next => { status = next; },
      output: data => { bytes.push(Buffer.from(data, "base64")); },
      reset: () => { bytes.length = 0; },
    });
    const release = session.start(client);
    const text = () => Buffer.concat(bytes).toString("utf8");
    return {
      session, release, text,
      ready: (writable: boolean) => until("terminal attach", async () => status,
        s => s?.phase === "ready" && s.writable === writable && !s.gap),
      waitFor: (pattern: string) => until("shell output", async () => text(), s => s.includes(pattern)),
      write: (input: string) => session.write(Buffer.from(input + "\r").toString("base64")),
      exited: () => until("terminal termination", async () => status, s => s?.phase === "exited"),
    };
  };
  const one = view(a, false);
  await one.ready(true);
  // Split strings so an echoed command cannot satisfy the output assertion.
  one.write("e2e=retained; printf 'pty-%s\\n' \"$e2e\"");
  await one.waitFor("pty-retained");
  const two = view(b, true);
  try {
    await two.ready(false);
    await two.waitFor("pty-retained");
    const wrongOwner = /controlled by another connection/;
    await assert.rejects(b.request({ type: "closeTerminal" }, terminalId, runtimeId), wrongOwner);
    two.session.takeControl();
    await Promise.all([one.ready(false), two.ready(true)]);
    await assert.rejects(a.request({ type: "writeTerminal", data: "Cg==" }, terminalId, runtimeId), wrongOwner);
    await assert.rejects(b.request({ type: "resizeTerminal", cols: 92, rows: 21 }, terminalId, randomUUID()), /runtime has changed/);
    console.log("PASS real PTY replay, explicit takeover, read-only viewer and stale runtime guard");
    a.disconnect();
    two.write("printf 'resume-%s\\n' \"$e2e\"");
    await two.waitFor("resume-retained");
    await a.connect();
    await one.ready(false);
    await one.waitFor("resume-retained");
    assert.equal(one.text().split("pty-retained").length, 2);
    assert.equal(one.text().split("resume-retained").length, 2);
    await two.session.setKeepAlive(true);
    b.disconnect();
    await until("recoverable shell", () => listTerminals(a, cwd), rows =>
      rows.length === 1 && rows[0]?.runtimeId === runtimeId && !rows[0].hasWriter && rows[0].keepAlive);
    one.session.takeControl();
    await one.ready(true);
    await b.connect();
    await two.ready(false);
    one.write("printf 'same-%s\\n' \"$e2e\"");
    await two.waitFor("same-retained");
    await one.session.terminate();
    await Promise.all([one.exited(), two.exited()]);
    assert.deepEqual(await listTerminals(a, cwd), []);
    console.log("PASS reconnect without repeated output, shell state retained, writer loss, termination on both clients");
  } finally {
    one.release();
    two.release();
  }
}

async function run() {
  assert.notEqual(process.platform, "win32", "The fixture uses a POSIX wrapper");
  const cli = resolve(process.argv[2] ?? "target/debug/launcher-daemon-cli");
  const home = realpathSync(mkdtempSync(join(tmpdir(), "Launcher runtime ")));
  const root = join(home, "主机 跨端");
  const binary = join(home, "pi");
  const token = randomUUID();
  const trace = (type: string) => readFileSync(join(home, "trace.jsonl"), "utf8")
    .trim().split("\n").map(line => JSON.parse(line)).filter(row => row.type === type);
  const prompts = () => trace("prompt").map(row => row.message);
  const quoted = (value: string) => "'" + value.replaceAll("'", "'\\''") + "'";
  mkdirSync(root);
  writeFileSync(binary, "#!/bin/sh\nexec " + quoted(process.execPath) + " " + quoted(import.meta.path) +
    " --local-pi " + quoted(home) + "\n", { mode: 0o700 });
  const child = spawn(cli, [
    "run", "--bind", "127.0.0.1:0", "--data-dir", join(home, "data"), "--no-background-quota",
  ], {
    cwd: home, stdio: ["ignore", "pipe", "inherit"],
    env: { NODE_ENV: "test", HOME: home, TMPDIR: home, PATH: "/usr/bin:/bin", XDG_DATA_HOME: home, XDG_CONFIG_HOME: home,
      SHELL: "/bin/sh", LAUNCHER_DAEMON_TOKEN: token },
  });
  const exited = new Promise<void>(done => child.once("close", () => done()));
  const lines = createInterface({ input: child.stdout });
  const timer = setTimeout(() => child.kill("SIGKILL"), 60000);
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
    const connect = async () => {
      const client = new LauncherClient({ address, token, requestTimeoutMs: 8000 });
      clients.push(client);
      await client.connect();
      assert(client.daemonInfo?.capabilities.includes("daemonRuntime"));
      return client;
    };
    const [a, b] = await Promise.all([connect(), connect()]);
    const registered = await a.request({ type: "workspace", operation: { type: "ensureProject", path: root } });
    assert(registered.type === "workspace" && registered.result.type === "project");
    const projectId = registered.result.project.id;
    const settings = await a.request({ type: "getSettings" });
    assert(settings.type === "settings");
    const base = settings.settings;
    const patched = await b.request({ type: "patchSettings", base, settings: { ...base, provider_binary_overrides: { pi: binary } } });
    assert(patched.type === "settings" && patched.settings.provider_binary_overrides.pi === binary);
    const probe = await a.request({ type: "probeProvider", provider: "pi", binaryOverride: "/not-on-daemon", discoverModels: false, probeVersion: false });
    assert(probe.type === "providerProbe" && probe.probe.path === binary);
    const sessionId = randomUUID();
    const ids = [randomUUID(), randomUUID()] as const;
    const expected = { mode: "fullAccess", model: null, reasoningEffort: null, serviceTier: null, contextWindow: null };
    const start = (client: LauncherClient, runtimeId: string) => client.request({
      type: "startTask", projectId, options: {
        provider: "pi", binary: "/not-on-daemon", cwd: "/client-only", ...expected,
        agentPreset: null, providerCursor: null, computerUseEnabled: false,
      },
    }, sessionId, runtimeId);
    const results = await Promise.all([start(a, ids[0]), start(b, ids[1])]);
    assert.deepEqual(results.map(row => row.type).sort(), ["sessionRuntime", "started"]);
    const rid = results[0].type === "started" ? ids[0] : ids[1];
    assert.equal(results.find(row => row.type === "sessionRuntime")?.runtimeId, rid);
    const rpc = (client: LauncherClient, command: Command) => client.request(command, sessionId, rid);
    const snapshot = async (client: LauncherClient) => {
      const result = await client.request({ type: "hydrateSession", sessionId });
      assert(result.type === "session" && result.session);
      return result.session;
    };
    const context = { expected, displayContent: null, attachments: [] };
    const prompt = (text: string) => ({ type: "prompt" as const, prompt: text, turnId: randomUUID(), messageId: randomUUID(), context });
    const first = prompt("confirm");
    assert.equal((await rpc(a, first)).type, "ack");
    const waiting = await until("permission", () => snapshot(b), s => s.status === "waiting");
    assert.deepEqual(trace("launch"), [{ type: "launch", cwd: root }]);
    assert.deepEqual(prompts(), ["confirm"]);
    assert.equal(waiting.turns[0]?.id, first.turnId);
    console.log("PASS two concurrent starts, one host process using the configured executable and host cwd");

    const secret = "文件内容 " + randomUUID();
    const bytes = Buffer.from(secret);
    const file = await uploadEntries(a, "接力 📄.txt", [{
      components: [], isDir: false, size: bytes.length, read: async (offset, n) => bytes.subarray(offset, offset + n),
    }]);
    const doc = editPaths({ text: "", attachments: [] }, { start: 0, end: 0 }, prefix, [file]);
    assert.equal(doc.attachments[0]?.tag?.source, "managed");
    const queued = { id: randomUUID(), content: doc.text, attachments: doc.attachments, created_at: Math.floor(Date.now() / 1000) };
    const queue = async (client: LauncherClient, session: AgentSession, item: QueuedMessage) => {
      const result = await client.request({
        type: "saveTaskState", projects: [], liveSessionIds: [sessionId], sessions: [{ ...session, queued_messages: [item] }],
      });
      assert(result.type === "taskStateSaved" && result.sessions[0]?.queued_messages?.[0]?.id === item.id);
    };
    await queue(b, waiting, queued);
    a.disconnect();
    const c = await connect();
    const attached = await c.request({ type: "attachSession" }, sessionId);
    assert(attached.type === "sessionRuntime" && attached.runtimeId === rid);
    assert.equal(attached.pendingChallenges?.length, 1);
    assert.equal((await snapshot(c)).queued_messages?.[0]?.id, queued.id);
    assert.deepEqual(prompts(), ["confirm"]);
    console.log("PASS disconnect and fresh client attachment retain approval and queue without dispatch");

    const answer = (optionId: string) => ({ type: "respond" as const, requestId: challenge, optionId });
    await assert.rejects(rpc(c, answer("other")), /not an offered/);
    const approvals = await Promise.allSettled([rpc(b, answer("allow")), rpc(c, answer("allow"))]);
    assert.equal(approvals.filter(row => row.status === "fulfilled").length, 1);
    const loser = approvals.find(row => row.status === "rejected");
    assert(loser && /no longer pending/.test(String(loser.reason)));
    const completed = await until("queue", () => snapshot(c), s => s.status === "idle" && s.turns.length === 2);
    assert.equal(trace("extension_ui_response").length, 1);
    assert.deepEqual(prompts(), ["confirm", queued.content]);
    assert.deepEqual(completed.turns.map(row => row.status), ["completed", "completed"]);
    assert.equal(completed.queued_messages?.length ?? 0, 0);
    assert.deepEqual(completed.messages.map(row => row.content), ["confirm", "approved", prefix + file.path, secret]);
    assert.deepEqual(completed.messages[2]?.attachments?.[0]?.tag, doc.attachments[0]?.tag);
    console.log("PASS rejected invalid option, concurrent approval consumed once and server drained queue once");
    await assert.rejects(rpc(c, { ...prompt("unfinished"), context: { ...context, attachments: [pendingPath(randomUUID())] } }), /upload has not finished/);
    await assert.rejects(rpc(c, { ...prompt("missing path"), context: { ...context, attachments: doc.attachments, displayContent: doc.text } }), /missing attachment in prompt/);
    console.log("PASS path-only provider input, actual file read by provider, tag round-trip and rejected incomplete references");

    assert.equal((await rpc(c, first)).type, "ack");
    assert.deepEqual(prompts(), ["confirm", queued.content]);
    const held = prompt("hold");
    await assert.rejects(rpc(c, { ...held, context: { ...context, revision: 9123 } }), /settings revision changed/);
    assert.equal((await rpc(c, held)).type, "ack");
    const running = await until("running", () => snapshot(b), s => s.turns.at(-1)?.id === held.turnId && s.turns.at(-1)?.provider_turn_started === true);
    assert.deepEqual(prompts(), ["confirm", queued.content, "hold"]);
    console.log("PASS duplicate turn replayed without provider dispatch, stale settings rejected");

    const pending = { id: randomUUID(), content: "keep queued", created_at: Math.floor(Date.now() / 1000) };
    await queue(b, running, pending);
    await assert.rejects(rpc(b, { type: "cancelTurn", turnId: first.turnId }), /turn has ended/);
    await assert.rejects(rpc(b, { type: "cancel" }), /observed turn/);
    await assert.rejects(b.request({ type: "cancelTurn", turnId: held.turnId }, sessionId, randomUUID()), /no longer active/);
    assert.equal((await rpc(b, { type: "cancelTurn", turnId: held.turnId })).type, "ack");
    const finished = await until("cancellation", () => snapshot(c), s => s.turns.at(-1)?.completed_at != null);
    assert.equal(trace("abort").length, 1);
    assert.equal(finished.queued_messages?.[0]?.id, pending.id);
    assert.deepEqual(prompts(), ["confirm", queued.content, "hold"]);
    assert.equal(finished.turns.at(-1)?.status, "interrupted");
    console.log("PASS stale cancel rejected, observed turn interrupted, pending queue preserved");
    await terminal(b, c, root);
    renameSync(root, join(home, "original"));
    mkdirSync(root);
    await assert.rejects(start(b, randomUUID()), /workspace was replaced/);
    await assert.rejects(rpc(c, prompt("wrong workspace")), /workspace was replaced/);
    assert.equal((await snapshot(c)).queued_messages?.[0]?.id, pending.id);
    assert.deepEqual(prompts(), ["confirm", queued.content, "hold"]);
    console.log("PASS same path with replaced host directory rejects reattachment and prompt, queue preserved");
  } finally {
    for (const client of clients) { client.disconnect(); client.service.dispose(); }
    lines.close();
    if (child.exitCode === null && !child.signalCode) child.kill("SIGTERM");
    await exited;
    clearTimeout(timer);
    rmSync(home, { recursive: true, force: true });
  }
}

if (process.argv[2] === "--local-pi") await localPi();
else await run();
