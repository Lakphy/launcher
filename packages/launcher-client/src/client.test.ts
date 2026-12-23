import { describe, expect, test } from "bun:test";

import {
  LauncherClient,
  LauncherConnectionError,
  LauncherRpcError,
  daemonUrl,
  defaultRequestTimeoutMs,
  type WebSocketLike,
} from "./client";
import { PROTOCOL_VERSION } from "./generated";
import { listTerminals, TerminalSession, type TerminalStatus } from "./terminal";

class FakeSocket implements WebSocketLike {
  readyState = 0;
  sent: string[] = [];
  private listeners = new Map<string, Array<(...args: any[]) => void>>();

  addEventListener(type: "open", listener: () => void): void;
  addEventListener(type: "message", listener: (event: MessageEvent) => void): void;
  addEventListener(type: "error", listener: () => void): void;
  addEventListener(type: "close", listener: (event: CloseEvent) => void): void;
  addEventListener(type: string, listener: (...args: any[]) => void): void {
    const listeners = this.listeners.get(type) ?? [];
    listeners.push(listener);
    this.listeners.set(type, listeners);
  }

  send(data: string): void {
    this.sent.push(data);
  }

  close(code = 1000): void {
    if (code !== 1000 && (code < 3000 || code > 4999)) {
      throw new Error("Invalid browser WebSocket close code");
    }
    this.readyState = 3;
  }

  emitClose(): void {
    this.readyState = 3;
    this.emit("close", { reason: "" });
  }

  fail(reason: string): void {
    this.readyState = 3;
    this.emit("error", {});
    this.emit("close", { reason });
  }

  open(): void {
    this.readyState = 1;
    this.emit("open");
  }

  receive(message: unknown): void {
    this.emit("message", { data: JSON.stringify(message) });
  }

  private emit(type: string, event?: unknown): void {
    for (const listener of this.listeners.get(type) ?? []) listener(event);
  }
}

function fixture(requestTimeoutMs?: number, now?: () => number) {
  const sockets: FakeSocket[] = [];
  let nextId = 0;
  const client = new LauncherClient({
    requestTimeoutMs,
    now,
    address: "127.0.0.1:4312",
    token: "secret",
    randomUUID: () => `00000000-0000-4000-8000-${String(++nextId).padStart(12, "0")}`,
    webSocketFactory: () => {
      const socket = new FakeSocket();
      sockets.push(socket);
      return socket;
    },
  });
  return { client, sockets };
}

async function connect(client: LauncherClient, sockets: FakeSocket[]): Promise<FakeSocket> {
  const connected = client.connect();
  const socket = sockets.at(-1)!;
  socket.open();
  socket.receive({ type: "hello", protocolVersion: PROTOCOL_VERSION, daemonVersion: "test" });
  await connected;
  return socket;
}

describe("LauncherClient", () => {
  test("local diagnostics correlate failures without peer text or repeated warnings", async () => {
    const sockets: FakeSocket[] = [];
    const events: { name: string; request?: string; connection?: string }[] = [];
    let now = 0;
    const client = new LauncherClient({
      address: "localhost:34123", token: "private-token", now: () => now,
      onDiagnostic: (event) => events.push(event),
      webSocketFactory: () => {
        const socket = new FakeSocket();
        sockets.push(socket);
        return socket;
      },
    });
    const failed = client.connect();
    sockets[0]!.fail("private-reason");
    await expect(failed).rejects.toThrow();
    const socket = await connect(client, sockets);
    const timeout = client.request({ type: "getSettings" }, undefined, undefined, { timeoutMs: 1 });
    const requestId = JSON.parse(socket.sent.at(-1)!).requestId;
    await expect(timeout).rejects.toThrow();
    for (const tick of [1, 2, 10_001]) {
      now = tick;
      const request = client.request({ type: "getSettings" });
      socket.receive({ type: "response", requestId: JSON.parse(socket.sent.at(-1)!).requestId,
        outcome: { status: "error", error: { message: "private-error" } } });
      await expect(request).rejects.toThrow("private-error");
    }
    socket.fail("private-close");
    expect(events.map((e) => e.name)).toEqual(["connection.failed", "connection.recovered",
      "rpc.wait_failed", "rpc.client_failed", "rpc.client_failed", "connection.closed"]);
    expect(events[2]).toMatchObject({ request: requestId, connection: client.clientId, cause: "timeout" });
    expect(JSON.stringify(events)).not.toMatch(/private|localhost|:34123/);
  });

  test("invalid replies settle even when diagnostics throw and IDs are untrusted", async () => {
    const socket = new FakeSocket();
    let observed = "";
    const client = new LauncherClient({
      address: "localhost", token: "token", randomUUID: () => "private-id",
      webSocketFactory: () => socket,
      onDiagnostic: (event) => {
        observed = JSON.stringify(event);
        throw new Error("observer failed");
      },
    });
    await connect(client, [socket]);
    const request = client.request({ type: "getSettings" });
    socket.receive({ type: "response", requestId: "private-id", outcome: null });
    await expect(request).rejects.toThrow("Invalid launcher-daemon response");
    expect(observed).toContain("connection.invalid_response");
    expect(observed).not.toContain("private-id");
    client.disconnect();
  });

  test("exposes authenticated release information and resets it on a legacy connection", async () => {
    const { client, sockets } = fixture();
    expect(client.daemonInfo).toBeNull();
    const connected = client.connect();
    const socket = sockets[0]!;
    socket.open();
    const metadata = {
      protocolVersion: PROTOCOL_VERSION,
      daemonVersion: "1.2.3",
      releaseVersion: "1.2.3",
      buildId: "linux-arm64-abc",
      epoch: "00000000-0000-4000-8000-000000000001",
      installationKind: "standalone" as const,
      capabilities: ["daemonInfo", "futureCapability"],
    };
    socket.receive({
      type: "hello", ...metadata, futureField: true, rememberedSession: "private-ticket",
    });
    await connected;
    expect(client.daemonInfo).toEqual(metadata);
    expect(client.serverEpoch).toBe(metadata.epoch);
    client.disconnect();
    expect(client.daemonInfo).toBeNull();
    expect(client.serverEpoch).toBeNull();

    const reconnected = client.connect();
    sockets[1]!.open();
    sockets[1]!.receive({ type: "hello", protocolVersion: 9, daemonVersion: "0.1.0" });
    await reconnected;
    expect(client.daemonInfo).toEqual({
      protocolVersion: 9, daemonVersion: "0.1.0", releaseVersion: null, buildId: null,
      epoch: null, installationKind: null, capabilities: [],
    });
    expect(sockets[1]!.sent).toHaveLength(1);
    client.disconnect();
  });

  test("unknown distribution kinds do not grant update capabilities", async () => {
    const { client, sockets } = fixture();
    const connected = client.connect();
    sockets[0]!.open();
    sockets[0]!.receive({
      type: "hello", protocolVersion: 9, daemonVersion: "2.0.0",
      installationKind: "futureDistribution", releaseVersion: " ",
    });
    await connected;
    expect(client.daemonInfo?.installationKind).toBe("unknown");
    expect(client.daemonInfo?.releaseVersion).toBeNull();
    expect(client.daemonInfo?.capabilities).toEqual([]);
    client.disconnect();
  });

  test("reconnects a remembered web login using its ticket", async () => {
    const sockets: FakeSocket[] = [];
    const urls: string[] = [];
    const client = new LauncherClient({
      address: "localhost:34123", token: "initial password", webLogin: "remember",
      webSocketFactory: (url) => {
        urls.push(url);
        const socket = new FakeSocket();
        sockets.push(socket);
        return socket;
      },
    });
    const first = client.connect();
    sockets[0]!.open();
    expect(JSON.parse(sockets[0]!.sent[0]!).token).toBe("initial password");
    sockets[0]!.receive({ type: "hello", protocolVersion: PROTOCOL_VERSION, daemonVersion: "test", rememberedSession: "signed ticket" });
    await first;
    expect(client.rememberedSession).toBe("signed ticket");
    client.disconnect();
    await connect(client, sockets);
    expect(JSON.parse(sockets[1]!.sent[0]!).token).toBe("signed ticket");
    expect(urls).toEqual(["ws://localhost:34123/web/v1?remember", "ws://localhost:34123/web/v1?resume"]);
    const refresh = client.service.refresh();
    const management = sockets.at(-1)!;
    management.open();
    expect(JSON.parse(management.sent[0]!).token).toBe("signed ticket");
    expect(urls.at(-1)).toBe("ws://localhost:34123/manage/v1");
    management.receive({type:"status",result:{instanceId:"identity", managementProtocol:1, update:{state:"idle"}}});
    await refresh;
    expect(JSON.stringify(client.service.snapshot())).not.toContain("signed ticket");
    client.disconnect();
    const verify = async () => {
      const service = sockets.at(-1)!;
      service.open();
      expect(JSON.parse(service.sent[0]!)).toMatchObject({instanceId:"identity",token:"signed ticket"});
      service.receive({type:"status",result:{instanceId:"identity",managementProtocol:1}});
      await new Promise((resolve) => setTimeout(resolve, 0));
      sockets.at(-1)!.open();
      expect(JSON.parse(sockets.at(-1)!.sent[0]!).token).toBe("signed ticket");
    };
    const maintenance = client.connect();
    await verify();
    sockets.at(-1)!.receive({type:"rejected",message:"maintenance in progress"});
    await expect(maintenance).rejects.toMatchObject({kind:"unreachable",retryable:true});
    const resumed = client.connect();
    await verify();
    sockets.at(-1)!.receive({type:"hello",protocolVersion:9,daemonVersion:"test"});
    await resumed;
    client.disconnect();
  });

  test("reports connection state changes, including remote closure", async () => {
    const { client, sockets } = fixture();
    const states: string[] = [];
    const unsubscribe = client.subscribeConnectionState((state) => states.push(state));

    const connected = client.connect();
    const socket = sockets[0]!;
    socket.open();
    socket.receive({ type: "hello", protocolVersion: PROTOCOL_VERSION, daemonVersion: "test" });
    await connected;
    socket.close();
    socket.emitClose();
    unsubscribe();

    expect(states).toEqual(["disconnected", "connecting", "connected", "disconnected"]);
  });

  test("authenticates and correlates typed responses", async () => {
    const { client, sockets } = fixture();
    const connected = client.connect();
    const socket = sockets[0]!;
    socket.open();
    expect(JSON.parse(socket.sent[0]!)).toEqual({
      type: "hello",
      protocolVersion: PROTOCOL_VERSION,
      token: "secret",
      clientId: "00000000-0000-4000-8000-000000000001",
      resumeFrom: [],
      supportsResync: true,
      supportsChunks: true,
      supportsProviderReceipts: true,
      supportsDaemonRuntime: true,
    });
    socket.receive({ type: "hello", protocolVersion: PROTOCOL_VERSION, daemonVersion: "test" });
    await connected;

    const response = client.request({ type: "getSettings" });
    const request = JSON.parse(socket.sent[1]!);
    socket.receive({
      type: "response",
      requestId: request.requestId,
      outcome: { status: "ok", payload: { type: "ack" } },
    });
    await expect(response).resolves.toEqual({ type: "ack" });
  });

  test("surfaces daemon errors", async () => {
    const { client, sockets } = fixture();
    const socket = sockets[0] ?? new FakeSocket();
    const connected = client.connect();
    const active = sockets[0] ?? socket;
    active.open();
    active.receive({ type: "hello", protocolVersion: PROTOCOL_VERSION, daemonVersion: "test" });
    await connected;

    const response = client.request({ type: "getSettings" });
    const request = JSON.parse(active.sent[1]!);
    active.receive({
      type: "response",
      requestId: request.requestId,
      outcome: { status: "error", error: { message: "nope" } },
    });
    await expect(response).rejects.toBeInstanceOf(LauncherRpcError);
  });

  test("keeps v9 inline resume when more than a page still fits", async () => {
    const { client, sockets } = fixture();
    const first = await connect(client, sockets);
    for (let i = 0; i < 300; i++) {
      first.receive({
        type: "event", sessionId: crypto.randomUUID(), runtimeId: crypto.randomUUID(),
        epoch: crypto.randomUUID(), sequence: 1, event: { kind: "textDelta", payload: "x" },
      });
    }
    client.disconnect();
    const resumed = client.connect();
    const second = sockets[1]!;
    second.open();
    expect(JSON.parse(second.sent[0]!).resumeFrom).toHaveLength(300);
    second.receive({ type: "hello", protocolVersion: PROTOCOL_VERSION, daemonVersion: "test" });
    await resumed;
    expect(second.sent).toHaveLength(1);
    client.disconnect();
  });

  test("sends large sets of cursors in bounded pages only after capability negotiation", async () => {
    const { client, sockets } = fixture();
    const first = await connect(client, sockets);
    for (let i = 0; i < 400; i++) {
      first.receive({
        type: "event", sessionId: crypto.randomUUID(), runtimeId: crypto.randomUUID(),
        epoch: crypto.randomUUID(), sequence: 1, event: { kind: "textDelta", payload: "x" },
      });
    }
    const original = client.replayCursors();
    expect(original).toHaveLength(400);
    client.disconnect();
    const resumed = client.connect();
    const second = sockets[1]!;
    second.open();
    expect(second.sent).toHaveLength(1);
    expect(JSON.parse(second.sent[0]!)).toMatchObject({ resumePages: 2, resumeFrom: [] });
    second.receive({ type: "hello", protocolVersion: PROTOCOL_VERSION, daemonVersion: "test", capabilities: ["pagedResume"] });
    await resumed;
    const pages = second.sent.slice(1).map((frame) => JSON.parse(frame));
    expect(pages.map((page) => page.type)).toEqual(["resumePage", "resumePage"]);
    expect(pages.flatMap((page) => page.cursors)).toEqual(original);
    expect(second.sent.every((frame) => frame.length < 65536)).toBe(true);

    client.disconnect();
    const legacy = client.connect();
    const old = sockets[2]!;
    old.open();
    old.receive({ type: "hello", protocolVersion: PROTOCOL_VERSION, daemonVersion: "old" });
    await legacy;
    expect(client.replayCursors()).toEqual([]);
    expect(old.sent).toHaveLength(1);
  });

  test("deduplicates events and resumes from the last sequence", async () => {
    const { client, sockets } = fixture();
    const firstConnection = client.connect();
    const first = sockets[0]!;
    first.open();
    first.receive({ type: "hello", protocolVersion: PROTOCOL_VERSION, daemonVersion: "test" });
    await firstConnection;

    const received: number[] = [];
    client.subscribe("session", "runtime", (event) => received.push(event.sequence));
    const event = {
      type: "event",
      sessionId: "session",
      runtimeId: "runtime",
      epoch: "epoch-one",
      sequence: 4,
      event: { kind: "textDelta", payload: { text: "hi" } },
    };
    first.receive(event);
    first.receive(event);
    expect(received).toEqual([4]);

    client.disconnect();
    const secondConnection = client.connect();
    const second = sockets[1]!;
    second.open();
    expect(JSON.parse(second.sent[0]!).resumeFrom).toEqual([
      { sessionId: "session", runtimeId: "runtime", epoch: "epoch-one", sequence: 4 },
    ]);
    second.receive({ type: "hello", protocolVersion: PROTOCOL_VERSION, daemonVersion: "test" });
    await secondConnection;
  });

  test("disconnect rejects an in-flight handshake and permits reconnecting", async () => {
    const { client, sockets } = fixture();
    const firstConnection = client.connect();
    client.disconnect();
    await expect(firstConnection).rejects.toThrow("Launcher client disconnected");

    const secondConnection = client.connect();
    const second = sockets[1]!;
    second.open();
    second.receive({ type: "hello", protocolVersion: PROTOCOL_VERSION, daemonVersion: "test" });
    await expect(secondConnection).resolves.toBeUndefined();
  });

  test("surfaces the native socket failure reason", async () => {
    const { client, sockets } = fixture();
    const connection = client.connect();

    sockets[0]!.fail("The network connection was lost");

    await expect(connection).rejects.toThrow("The network connection was lost");
  });

  test("accepts sequence one again when the daemon epoch changes", async () => {
    const { client, sockets } = fixture();
    const socket = await connect(client, sockets);
    const received: Array<[string, number]> = [];
    client.subscribe("session", "runtime", (event) => {
      received.push([event.epoch, event.sequence]);
    });

    socket.receive({
      type: "event",
      sessionId: "session",
      runtimeId: "runtime",
      epoch: "old",
      sequence: 9,
      event: { kind: "textDelta", payload: null },
    });
    socket.receive({
      type: "event",
      sessionId: "session",
      runtimeId: "runtime",
      epoch: "new",
      sequence: 1,
      event: { kind: "textDelta", payload: null },
    });

    expect(received).toEqual([
      ["old", 9],
      ["new", 1],
    ]);
  });

  test("delivers settingsChanged and quotaUpdated broadcasts to subscribers", async () => {
    const { client, sockets } = fixture();
    const socket = await connect(client, sockets);
    const settingsRevisions: number[] = [];
    const quotaProviders: string[] = [];
    const unsubSettings = client.subscribeSettingsChanges((rev) => settingsRevisions.push(rev));
    const unsubQuota = client.subscribeQuotaUpdates((provider) => quotaProviders.push(provider));

    socket.receive({ type: "settingsChanged", revision: 3 });
    socket.receive({ type: "quotaUpdated", provider: "codex" });
    unsubSettings();
    unsubQuota();
    socket.receive({ type: "settingsChanged", revision: 4 });
    socket.receive({ type: "quotaUpdated", provider: "claude" });

    expect(settingsRevisions).toEqual([3]);
    expect(quotaProviders).toEqual(["codex"]);
  });

  test("buffers replayed events until a refreshed app attaches to the runtime", async () => {
    const { client, sockets } = fixture();
    const socket = await connect(client, sockets);

    socket.receive({
      type: "event",
      sessionId: "session",
      runtimeId: "runtime",
      epoch: "epoch",
      sequence: 1,
      event: { kind: "textDelta", payload: "before attach" },
    });
    socket.receive({
      type: "event",
      sessionId: "session",
      runtimeId: "runtime",
      epoch: "epoch",
      sequence: 2,
      event: { kind: "textDelta", payload: "still before attach" },
    });

    const received: number[] = [];
    client.subscribe("session", "runtime", (event) => received.push(event.sequence));
    expect(received).toEqual([1, 2]);
  });

  test("notifies connected apps when another client changes task state", async () => {
    const { client, sockets } = fixture();
    const socket = await connect(client, sockets);
    const revisions: number[] = [];
    client.subscribeTaskState((revision) => revisions.push(revision));

    socket.receive({ type: "taskStateChanged", revision: 7 });
    expect(revisions).toEqual([7]);
  });

  test("disconnected requests reject instead of throwing synchronously", async () => {
    const { client } = fixture();
    const request = client.request({ type: "getSettings" });
    await expect(request).rejects.toThrow("launcher-daemon is disconnected");
  });

  test("disconnected notifications reject instead of throwing synchronously", async () => {
    const { client } = fixture();
    const notification = client.notify({ type: "refreshBackgroundWork" });
    await expect(notification).rejects.toThrow("launcher-daemon is disconnected");
  });

  test("notifications use the response-free nil request id", async () => {
    const { client, sockets } = fixture();
    const socket = await connect(client, sockets);

    await client.notify(
      { type: "writeTerminal", data: "bHM=" },
      "terminal",
      "terminal",
    );

    expect(JSON.parse(socket.sent[1]!)).toEqual({
      type: "request",
      requestId: "00000000-0000-0000-0000-000000000000",
      sessionId: "terminal",
      runtimeId: "terminal",
      command: { type: "writeTerminal", data: "bHM=" },
    });
  });
});

test("daemonUrl pins the versioned endpoint", () => {
  expect(daemonUrl("localhost:3030/anything?old=1")).toBe("ws://localhost:3030/v1");
  expect(daemonUrl("wss://launcher.example.test")).toBe("wss://launcher.example.test/v1");
});

describe("LauncherClient connection failures", () => {
  async function failure(setup: (socket: FakeSocket) => void): Promise<LauncherConnectionError> {
    const { client, sockets } = fixture();
    const connected = client.connect();
    setup(sockets[0]!);
    const error = await connected.catch((cause: unknown) => cause);
    expect(error).toBeInstanceOf(LauncherConnectionError);
    return error as LauncherConnectionError;
  }

  test("types handshake failures so callers can tell what needs a person", async () => {
    const rejected = await failure((socket) => {
      socket.open();
      socket.receive({ type: "rejected", message: "authentication failed" });
    });
    expect(rejected.kind).toBe("rejected");
    expect(rejected.retryable).toBe(false);
    expect(rejected.message).toBe("daemon rejected connection: authentication failed");

    const unsupported = await failure((socket) => {
      socket.open();
      socket.receive({ type: "rejected", message: "protocol 3 is unsupported; expected 7" });
    });
    expect(unsupported.kind).toBe("protocol");

    const mismatch = await failure((socket) => {
      socket.open();
      socket.receive({ type: "hello", protocolVersion: PROTOCOL_VERSION + 1, daemonVersion: "x" });
    });
    expect(mismatch.kind).toBe("protocol");
    expect(mismatch.retryable).toBe(false);

    const garbage = await failure((socket) => {
      socket.open();
      socket.receive({ type: "event", sessionId: "x" });
    });
    expect(garbage.kind).toBe("handshake");

    const refused = await failure((socket) => socket.fail("Connection refused"));
    expect(refused.kind).toBe("unreachable");
    expect(refused.retryable).toBe(true);
    expect(refused.message).toBe("Connection refused");
  });

  test("times out a handshake the daemon never answers", async () => {
    const sockets: FakeSocket[] = [];
    const client = new LauncherClient({
      address: "127.0.0.1:4312",
      token: "secret",
      connectTimeoutMs: 1,
      randomUUID: () => "00000000-0000-4000-8000-000000000001",
      webSocketFactory: () => {
        const socket = new FakeSocket();
        sockets.push(socket);
        return socket;
      },
    });
    const error = (await client.connect().catch((cause: unknown) => cause)) as LauncherConnectionError;
    expect(error.kind).toBe("timeout");
    expect(error.retryable).toBe(true);
    expect(client.connectionState).toBe("disconnected");
    expect(sockets[0]!.readyState).toBe(3);

    // The abandoned socket's late events are ignored and a fresh attempt works.
    sockets[0]!.open();
    const again = client.connect();
    expect(sockets).toHaveLength(2);
    sockets[1]!.open();
    sockets[1]!.receive({ type: "hello", protocolVersion: PROTOCOL_VERSION, daemonVersion: "test" });
    await again;
    expect(client.connected).toBe(true);
  });

  test("routes installer progress only to its pending request, including after cancellation", async () => {
    const { client, sockets } = fixture();
    const socket = await connect(client, sockets);
    const stages: string[] = [];
    const result = client.request(
      { type: "updateProviderClient", provider: "pi", expectedPath: "/pi", reportProgress: true },
      undefined, undefined, { onUpdateProgress: (id, stage) => stages.push(id + ":" + stage) },
    );
    const { requestId } = JSON.parse(socket.sent.at(-1)!);
    const progress = (id: string, stage: string) =>
      socket.receive({ type: "providerUpdateProgress", requestId: id, stage });
    progress("other", "installing");
    progress(requestId, "installingNpm");
    const cancel = client.request({ type: "cancelProviderUpdate", provider: "pi", updateRequestId: requestId });
    const control = JSON.parse(socket.sent.at(-1)!);
    expect(control.command.updateRequestId).toBe(requestId);
    socket.receive({ type: "response", requestId: control.requestId, outcome: { status: "ok", payload: { type: "ack" } } });
    await cancel;
    progress(requestId, "verifying");
    socket.receive({ type: "response", requestId, outcome: { status: "ok", payload: {
      type: "providerUpdateFailed", failure: { type: "cancelled" }, version: "2.0.0",
      probe: { provider: "pi", path: "/pi", installed: true, models: [], agent_presets: [] },
    } } });
    expect(await result).toMatchObject({ failure: { type: "cancelled" }, version: "2.0.0" });
    progress(requestId, "installing");
    expect(stages).toEqual([requestId + ":installingNpm", requestId + ":verifying"]);
    client.disconnect();
  });

  test("reserves extra time for commit generation and client updates", () => {
    expect(defaultRequestTimeoutMs({
      type: "updateProviderClient", provider: "pi", expectedPath: "/pi",
    })).toBe(300_000);
    expect(defaultRequestTimeoutMs({ type: "workspace", operation: {
      type: "generateCommitMessage", cwd: "/repo", include_unstaged: false,
      invocation: { provider: "codex", binary: "codex", model: null, reasoning_effort: null },
    } })).toBe(300_000);
    expect(defaultRequestTimeoutMs({ type: "workspace", operation: {
      type: "push", cwd: "/repo",
    } })).toBe(120_000);
  });

  test("a lost checkout reply queries its receipt without repeating the write", async () => {
    const { client, sockets } = fixture(15);
    const connected = client.connect();
    const socket = sockets[0]!;
    socket.open();
    socket.receive({ type: "hello", protocolVersion: PROTOCOL_VERSION, daemonVersion: "test",
      capabilities: ["workspaceReceipts"] });
    await connected;
    const send = socket.send.bind(socket);
    socket.send = wire => {
      send(wire);
      const message = JSON.parse(wire);
      if (message.command.operation.type === "awaitMutation") {
        socket.receive({ type: "response", requestId: message.requestId,
          outcome: { status: "ok", payload: { type: "workspace", result: { type: "ack" } } } });
      }
    };
    await expect(client.request({ type: "workspace", operation: {
      type: "checkoutBranch", cwd: "/repo", branch: "topic", create: true,
    } })).resolves.toMatchObject({ type: "workspace" });
    const sent = socket.sent.slice(1).map(wire => JSON.parse(wire));
    expect(sent.map(row => row.command.operation.type)).toEqual(["checkoutBranch", "awaitMutation"]);
    expect(sent[1].command.operation.request_id).toBe(sent[0].requestId);
  });

  test("a versioned edit cannot overwrite a file on a downgraded host", async () => {
    const { client, sockets } = fixture();
    const socket = await connect(client, sockets);
    await expect(client.request({ type: "workspace", operation: {
      type: "writeTextFile", root: "/repo", relative_path: "README", content: "test", expected_version: "old",
    } })).rejects.toThrow("cannot verify the file version");
    expect(socket.sent).toHaveLength(1);
  });

  test("lets a request shorten its own timeout", async () => {
    const { client, sockets } = fixture();
    await connect(client, sockets);
    await expect(
      client.request({ type: "getSettings" }, undefined, undefined, { timeoutMs: 1 }),
    ).rejects.toThrow("timed out waiting for launcher-daemon");
  });

  test("settles requests and clears the socket before listeners hear a remote close", async () => {
    const { client, sockets } = fixture();
    const socket = await connect(client, sockets);
    const request = client.request({ type: "getSettings" });
    let reconnected: Promise<void> | null = null;
    client.subscribeConnectionState((state) => {
      if (state === "disconnected" && !reconnected) reconnected = client.connect();
    });

    socket.fail("Software caused connection abort");
    const error = (await request.catch((cause: unknown) => cause)) as LauncherConnectionError;
    expect(error.kind).toBe("closed");
    expect(client.lastDisconnectReason).toBe("Software caused connection abort");
    expect(sockets).toHaveLength(2);

    sockets[1]!.open();
    sockets[1]!.receive({ type: "hello", protocolVersion: PROTOCOL_VERSION, daemonVersion: "test" });
    await reconnected!;
    expect(client.connected).toBe(true);
    const next = client.request({ type: "getSettings" });
    expect(sockets[1]!.sent).toHaveLength(2);
    const sent = JSON.parse(sockets[1]!.sent[1]!) as { requestId: string };
    sockets[1]!.receive({
      type: "response",
      requestId: sent.requestId,
      outcome: { status: "ok", payload: { type: "ack" } },
    });
    await expect(next).resolves.toEqual({ type: "ack" });
  });

  test("records when the daemon last spoke", async () => {
    const sockets: FakeSocket[] = [];
    let now = 41;
    const client = new LauncherClient({
      address: "127.0.0.1:4312",
      token: "secret",
      now: () => now,
      randomUUID: () => "00000000-0000-4000-8000-000000000001",
      webSocketFactory: () => {
        const socket = new FakeSocket();
        sockets.push(socket);
        return socket;
      },
    });
    expect(client.lastMessageAt).toBe(0);
    const connected = client.connect();
    now = 42;
    sockets[0]!.open();
    sockets[0]!.receive({ type: "hello", protocolVersion: PROTOCOL_VERSION, daemonVersion: "test" });
    await connected;
    expect(client.lastMessageAt).toBe(42);
    now = 43;
    sockets[0]!.receive({ type: "taskStateChanged", revision: 1 });
    expect(client.lastMessageAt).toBe(43);
  });
});

describe("management and replay recovery", () => {
  test("a disconnected reply is reconciled without sending the answer again", async () => {
    const sockets: FakeSocket[] = [];
    const statuses: string[] = [];
    const client = new LauncherClient({
      address: "localhost", token: "test",
      webSocketFactory: () => {
        const socket = new FakeSocket();
        sockets.push(socket);
        return socket;
      },
      onRecoveredSession: (snapshot) => statuses.push(snapshot.status),
    });
    const first = await connect(client, sockets);
    client.subscribe("s", "r", () => {}, () => {});
    const answer = client.request({ type: "respond", requestId: "p", optionId: "once" }, "s", "r");
    first.emitClose();
    await expect(answer).rejects.toThrow();
    const next = await connect(client, sockets);
    const respond = async (payload: unknown) => {
      const requestId = JSON.parse(next.sent.at(-1)!).requestId;
      next.receive({ type: "response", requestId, outcome: { status: "ok", payload } });
      await Promise.resolve();
    };
    await respond({ type: "session", session: {
      id: "s", status: "waiting", turns: [{ status: "running" }],
      runtime_event_cursor: { runtime_id: "r", epoch: "e", sequence: 1 },
    } });
    await respond({ type: "sessionRuntime", runtimeId: "r", supportsSteer: true, pendingChallenges: [] });
    expect(statuses).toEqual(["working"]);
    expect(next.sent.slice(1).map((wire) => JSON.parse(wire).command.type)).toEqual(["hydrateSession", "attachSession"]);
    client.disconnect();
  });

  test("restores outstanding prompts before releasing live events across a replay gap", async () => {
    const sockets: FakeSocket[] = [];
    const delivered: string[] = [];
    const client = new LauncherClient({
      address: "localhost", token: "test",
      webSocketFactory: () => {
        const socket = new FakeSocket();
        sockets.push(socket);
        return socket;
      },
      onRecoveredSession: (snapshot) => delivered.push(`snapshot:${snapshot.runtime_event_cursor!.sequence}`),
    });
    const socket = await connect(client, sockets);
    const wire = { sessionId: "s", runtimeId: "r", epoch: "e" };
    const prompt = { ...wire, sequence: 9, event: { kind: "permission", payload: { requestId: "p" } } };
    const session = {
      id: "s", status: "waiting", turns: [{ status: "running" }],
      runtime_event_cursor: { runtime_id: "r", epoch: "e", sequence: 10 },
    };
    const response = async (payload: unknown, requestId = JSON.parse(socket.sent.at(-1)!).requestId) => {
      socket.receive({ type: "response", requestId, outcome: { status: "ok", payload } });
      await Promise.resolve();
    };
    const runtime = { type: "sessionRuntime", runtimeId: "r", supportsSteer: true, pendingChallenges: [prompt] };
    const gap = async () => {
      client.reconcileSession("s");
      await response({ type: "session", session });
      expect(JSON.parse(socket.sent.at(-1)!)).toMatchObject({ sessionId: "s", command: { type: "attachSession" } });
    };
    const unsubscribe = client.subscribe("s", "r",
      (event) => delivered.push(`live:${event.sequence}`),
      (snapshot, attached) => delivered.push(attached.runtimeId !== "r"
        ? `replaced:${attached.runtimeId}`
        : `restored:${snapshot.status}:${attached.pendingChallenges?.[0]?.sequence ?? "none"}`));
    await gap();
    socket.receive({ type: "event", ...prompt });
    socket.receive({ type: "event", ...wire, sequence: 11, event: { kind: "textDelta", payload: "x" } });
    expect(delivered).toEqual([]);
    await response(runtime);
    expect(delivered).toEqual(["snapshot:10", "restored:waiting:9", "live:11"]);

    // Acknowledging a prompt updates the daemon's status without advancing
    // its event cursor. Don't pair a pre-ack waiting snapshot with empty controls.
    delivered.length = 0;
    client.reconcileSession("s");
    const snapshotId = JSON.parse(socket.sent.at(-1)!).requestId;
    const ack = client.request({ type: "respond", requestId: "p", optionId: "once" }, "s", "r");
    const answerId = JSON.parse(socket.sent.at(-1)!).requestId;
    await response({ type: "session", session }, snapshotId);
    await response({ type: "ack" }, answerId);
    await ack;
    await response({ ...runtime, pendingChallenges: [] });
    expect(delivered).toEqual([]);
    expect(JSON.parse(socket.sent.at(-1)!).command.type).toBe("hydrateSession");
    await response({ type: "session", session: { ...session, status: "working" } });
    await response({ ...runtime, pendingChallenges: [] });
    expect(delivered).toEqual(["snapshot:10", "restored:working:none"]);

    delivered.length = 0;
    await gap();
    client.reconcileSession("s");
    await response(runtime);
    expect(delivered).toEqual([]);
    await response({ type: "session", session });
    await response({ ...runtime, runtimeId: "replacement" });
    expect(JSON.parse(socket.sent.at(-1)!).command.type).toBe("hydrateSession");
    expect(delivered).toEqual([]);
    await response({ type: "session", session: { ...session, runtime_event_cursor: {
      runtime_id: "replacement", epoch: "e", sequence: 2,
    } } });
    await response({ ...runtime, runtimeId: "replacement", pendingChallenges: [] });
    expect(delivered).toEqual(["snapshot:2", "replaced:replacement"]);
    delivered.length = 0;
    await gap();
    await response({ ...runtime, pendingChallenges: undefined }); // Legacy daemon.
    expect(delivered).toEqual(["snapshot:10", "restored:waiting:none"]);
    delivered.length = 0;
    client.reconcileSession("s");
    socket.receive({ type: "event", ...wire, sequence: 11, event: { kind: "processExited", payload: null } });
    await response({ type: "session", session: {
      ...session, turns: [], status: "idle", runtime_event_cursor: { ...session.runtime_event_cursor, sequence: 11 },
    } });
    await response({ ...runtime, runtimeId: null, pendingChallenges: undefined });
    expect(delivered).toEqual(["snapshot:11", "replaced:null"]);
    expect(client.replayCursors()).toEqual([]);
    delivered.length = 0;
    await gap();
    unsubscribe();
    await response(runtime);
    expect(delivered).toEqual(["snapshot:10"]);
    client.disconnect();
  });

  test("waits for the authoritative snapshot before applying newer live deltas", async () => {
    const sockets: FakeSocket[] = [];
    const delivered: number[] = [];
    const client = new LauncherClient({
      address: "127.0.0.1:4312", token: "test",
      webSocketFactory: () => {
        const socket = new FakeSocket();
        sockets.push(socket);
        return socket;
      },
      onRecoveredSession: (session) => delivered.push(session.runtime_event_cursor!.sequence),
    });
    const socket = await connect(client, sockets);
    client.subscribe("s", "r", (event) => delivered.push(event.sequence));
    socket.receive({type:"resyncRequired",sessionIds:["s"]});
    const request = JSON.parse(socket.sent.at(-1)!);
    expect(request.command).toEqual({type:"hydrateSession",sessionId:"s"});
    for (const sequence of [7,8,9]) {
      socket.receive({type:"event", sessionId:"s",runtimeId:"r",epoch:"e",sequence,
        event:{kind:"textDelta",payload:"x"}});
    }
    expect(delivered).toEqual([]);
    socket.receive({type:"response",requestId:request.requestId,outcome:{status:"ok",
      payload:{type:"session",session:{id:"s",runtime_event_cursor:{runtime_id:"r",epoch:"e",sequence:8}}}}});
    await Promise.resolve();
    expect(delivered).toEqual([8,9]);
    client.disconnect();
  });

  const instanceId = "00000000-0000-4000-8000-000000000003";
  const status = {
    instanceId, managementProtocol: 1, runningVersion: "1.2.3",
    update: { state: "idle", terminal: true },
  };
  const plan = {
    instanceId, latestEligible: "2.0.0", planId: "plan-1", targetDigest: "digest-1",
    expectedBuildId: "build-1", canSchedule: true, canApplyNow: false,
    blockers: [{ kind: "connectedClient", count: 1 }],
  };

  function reply(sockets: FakeSocket[], result: object, type = "result") {
    const socket = sockets.at(-1)!;
    socket.open();
    const request = JSON.parse(socket.sent[0]!);
    socket.receive({ type, result });
    expect(socket.readyState).toBe(3);
    return request;
  }

  test("remote addresses never negotiate plaintext", () => {
    expect(daemonUrl("host.example:80")).toBe("wss://host.example:80/v1");
    expect(daemonUrl("127.0.0.1:443")).toBe("ws://127.0.0.1:443/v1");
    expect(() => daemonUrl("ws://192.168.1.3:4312")).toThrow("secureAddressRequired");
    expect(() => daemonUrl("wss://user:pass@example.com")).toThrow("secureAddressRequired");
  });

  test("a busy gateway is retryable but an identity change between preflight and hello is not", async () => {
    const {client, sockets} = fixture();
    const refresh = client.service.refresh();
    reply(sockets, status, "status");
    await refresh;
    const busy = client.connect();
    reply(sockets, {schema:1,error:{code:"busy"}});
    await expect(busy).rejects.toMatchObject({kind:"unreachable",retryable:true});
    const dial = client.connect();
    reply(sockets, status, "status");
    await new Promise((resolve) => setTimeout(resolve, 0));
    const business = sockets.at(-1)!;
    business.open();
    expect(JSON.parse(business.sent[0]!)).toMatchObject({type:"hello",expectedInstanceId:instanceId});
    business.receive({type:"hello",protocolVersion:9,daemonVersion:"2",instanceId:"different"});
    await expect(dial).rejects.toMatchObject({kind:"handshake",retryable:false});
    expect(client.daemonInfo).toBeNull();
    expect(client.service.snapshot().status).toBeUndefined();
  });

  test("stale plan confirmations cannot upgrade a changed target or disposed profile", async () => {
    const {client, sockets} = fixture();
    const refresh = client.service.refresh();
    reply(sockets, status, "status");
    await refresh;
    const check = client.service.check();
    reply(sockets, plan);
    await check;
    const stale = client.service.snapshot().update!;
    const again = client.service.check();
    reply(sockets, {...plan,planId:"plan-2",latestEligible:"3.0.0"});
    await again;
    const count = sockets.length;
    await client.service.apply("whenIdle", stale);
    expect(client.service.snapshot().error).toBe("checkRequired");
    client.service.dispose();
    await client.service.check();
    expect(sockets).toHaveLength(count);
  });

  test("accepts a coalesced request only for the same mode, digest, build and version", async () => {
    for (const changed of [false, true]) {
      const {client, sockets} = fixture();
      const refresh = client.service.refresh();
      reply(sockets, status, "status");
      await refresh;
      const check = client.service.check();
      reply(sockets, plan);
      await check;
      const schedule = client.service.apply("whenIdle");
      reply(sockets, {
        instanceId, requestId:"original", operationId:"op", state:"waitingForIdle",
        targetDigest:changed ? "other" : plan.targetDigest, targetVersion:plan.latestEligible,
        mode:"whenIdle", expectedBuildId:plan.expectedBuildId,
      });
      await schedule;
      expect(client.service.snapshot().error).toBe(changed ? "operationMismatch" : undefined);
      expect(client.service.snapshot().update?.operationId).toBe(changed ? undefined : "op");
      client.service.dispose();
    }
  });

  test("observes an existing reservation returned inside checkUpdate instead of applying a second one", async () => {
    const {client, sockets} = fixture();
    const refresh = client.service.refresh();
    reply(sockets, status, "status");
    await refresh;
    const check = client.service.check();
    reply(sockets, {...plan, update:{instanceId, operationId:"existing",state:"waitingForIdle"}});
    await check;
    expect(client.service.snapshot().update?.operationId).toBe("existing");
    expect(client.service.snapshot().update?.latestEligible).toBeUndefined();
    client.service.dispose();
  });

  test("recovers a sequence gap and keeps an exit buffered until snapshot delivery", async () => {
    const sockets: FakeSocket[] = [];
    const delivered: number[] = [];
    const client = new LauncherClient({
      address:"localhost",token:"test",webSocketFactory: () => {
        const socket = new FakeSocket();
        sockets.push(socket);
        return socket;
      },
      onRecoveredSession: (session) => delivered.push(session.runtime_event_cursor!.sequence),
    });
    const socket = await connect(client, sockets);
    client.subscribe("s","r",(event) => delivered.push(event.sequence));
    const event = (sequence: number, kind = "textDelta") =>
      socket.receive({type:"event",sessionId:"s",runtimeId:"r",epoch:"e",sequence,event:{kind,payload:"x"}});
    const snapshot = (sequence: number) => socket.receive({type:"response",
      requestId:JSON.parse(socket.sent.at(-1)!).requestId,outcome:{status:"ok",
      payload:{type:"session",session:{id:"s",runtime_event_cursor:{runtime_id:"r",epoch:"e",sequence}}}}});
    event(2);
    event(4);
    expect(client.replayCursors()).toEqual([]);
    snapshot(6);
    await Promise.resolve();
    event(5);
    expect(delivered).toEqual([2,6]);
    expect(client.replayCursors()[0]?.sequence).toBe(6);
    client.reconcileSession("s");
    event(7);
    event(8, "processExited");
    snapshot(6);
    await Promise.resolve();
    expect(delivered).toEqual([2,6,6,7,8]);
    expect(client.replayCursors()).toEqual([]);
    client.disconnect();
  });

  test("pins a managed service and schedules and cancels via independent authenticated sockets", async () => {
    const { client, sockets } = fixture();
    const business = await connect(client, sockets);
    const refresh = client.service.refresh();
    expect(reply(sockets, status, "status")).toEqual({
      type: "getStatus", token: "secret", managementProtocol: 1,
    });
    await refresh;
    const check = client.service.check();
    expect(reply(sockets, plan)).toMatchObject({ type: "checkUpdate", instanceId });
    await check;
    const schedule = client.service.apply("whenIdle");
    const operation = { instanceId, operationId: "op", state: "waitingForIdle", canCancel: true };
    const request = reply(sockets, operation);
    expect(request).toMatchObject({
      type: "applyUpdate", mode: "whenIdle", instanceId, planId: plan.planId,
      targetVersion: plan.latestEligible, targetDigest: plan.targetDigest, expectedBuildId: plan.expectedBuildId,
    });
    expect(request.requestId).toBeTruthy();
    await schedule;
    expect(business.readyState).toBe(1);
    const cancel = client.service.cancel();
    const cancellation = reply(sockets, { ...operation, state: "cancelled", terminal: true });
    expect(cancellation).toMatchObject({ type: "cancelUpdate", operationId: "op", instanceId });
    expect(cancellation.requestId).not.toBe(request.requestId);
    await cancel;
    expect(client.service.snapshot().update?.state).toBe("cancelled");
    expect(client.service.snapshot().paused).toBe(false);
    client.disconnect();
  });

  test("does not interrupt active turns or other connected clients for a scheduled operation", async () => {
    const { client, sockets } = fixture();
    const business = await connect(client, sockets);
    const refresh = client.service.refresh();
    reply(sockets, status, "status");
    await refresh;
    const check = client.service.check();
    reply(sockets, { ...plan, canApplyNow: true, blockers: [] });
    await check;
    const event = { type: "event", sessionId: "s", runtimeId: "r", epoch: "e" };
    business.receive({ ...event, sequence: 1, event: { kind: "turnStarted" } });
    const release = client.service.registerSaveGuard(() => false);
    await client.service.apply("whenIdle");
    expect(client.service.snapshot().error).toBe("clientBusy");
    release();
    await client.service.apply("now");
    expect(client.service.snapshot().error).toBe("clientBusy");
    expect(business.readyState).toBe(1);
    const schedule = client.service.apply("whenIdle");
    const waiting = { instanceId, operationId: "op", state: "waitingForIdle", blockers: plan.blockers };
    reply(sockets, waiting);
    await schedule;
    const poll = client.service.progress();
    reply(sockets, waiting);
    await poll;
    expect(business.readyState).toBe(1);
    business.receive({ ...event, sequence: 2, event: { kind: "turnFinished" } });
    const idle = client.service.progress();
    reply(sockets, waiting);
    await idle;
    expect(client.service.snapshot().paused).toBe(false);
    expect(business.readyState).toBe(1);
    const completion = client.service.progress();
    reply(sockets, { ...waiting, state: "failed", terminal: true, error: "busy" });
    await completion;
    expect(client.service.snapshot().paused).toBe(false);
    expect(client.service.snapshot().update?.error).toBe("busy");
    expect(client.service.snapshot().error).toBeUndefined();
  });

  test("rejects switched identities even when the service claims success", async () => {
    const { client, sockets } = fixture();
    const refresh = client.service.refresh();
    reply(sockets, status, "status");
    await refresh;
    const replacement = client.service.refresh();
    const request = reply(sockets, { ...status, instanceId: "other" }, "status");
    await replacement;
    expect(request.instanceId).toBe(instanceId);
    expect(client.service.snapshot().error).toBe("instanceMismatch");
    expect(client.service.snapshot().status).toBeUndefined();
    const dial = client.connect();
    const count = sockets.length;
    reply(sockets, { ...status, instanceId: "other" }, "status");
    await expect(dial).rejects.toMatchObject({kind: "handshake", retryable: false});
    expect(sockets).toHaveLength(count);
  });

  test("distinguishes an unavailable update source from an up-to-date service", async () => {
    const { client, sockets } = fixture();
    const refresh = client.service.refresh();
    reply(sockets, status, "status");
    await refresh;
    const check = client.service.check();
    reply(sockets, { instanceId, error: { code: "updateSourceUnavailable" } });
    await check;
    expect(client.service.snapshot().error).toBe("updateSourceUnavailable");
    expect(client.service.snapshot().update).toBeUndefined();
    const retry = client.service.check();
    reply(sockets, { instanceId, updateAvailable: false, latestEligible: null });
    await retry;
    expect(client.service.snapshot().error).toBeUndefined();
    expect(client.service.snapshot().update?.latestEligible).toBeNull();
  });

  test("drops affected buffered deltas and cursors before invalidating snapshots", async () => {
    const { client, sockets } = fixture();
    const business = await connect(client, sockets);
    for (const sessionId of ["s", "other"]) {
      business.receive({ type: "event", sessionId, runtimeId: "r", epoch: "e", sequence: 8,
        event: { kind: "textDelta", payload: "delta" } });
    }
    business.receive({ type: "resyncRequired", sessionIds: ["s"] });
    const invalidated: string[] = [];
    client.subscribeTaskState((_rev, sessions) => invalidated.push(...sessions ?? []));
    const delivered: number[] = [];
    client.subscribe("s", "r", (e) => delivered.push(e.sequence));
    expect(delivered).toEqual([]);
    expect(invalidated).toEqual(["s"]);
    expect(client.replayCursors()).toEqual([{sessionId: "other", runtimeId: "r", epoch: "e", sequence: 8}]);
    client.disconnect();
  });
});

describe("chunked daemon responses", () => {
  test("assembles ordered UTF-8 fragments while routing other requests", async () => {
    const {client, sockets} = fixture();
    const socket = await connect(client, sockets);
    const one = client.request({type:"getSettings"});
    const two = client.request({type:"getSettings"});
    const requestId = JSON.parse(socket.sent[1]!).requestId;
    const response = {type:"response", requestId, outcome:{status:"ok", payload:{type:"ack"}}};
    const body = JSON.stringify(response);
    socket.receive({type:"responseChunk",requestId,index:0,last:false,data:body.slice(0,15)});
    socket.receive({ ...response, requestId: JSON.parse(socket.sent[2]!).requestId });
    await expect(two).resolves.toEqual({type:"ack"});
    socket.receive({type:"responseChunk",requestId,index:1,last:true,data:body.slice(15)});
    await expect(one).resolves.toEqual({type:"ack"});
    client.disconnect();
  });

  test("rejects gaps, oversized UTF-8 fragments and mismatched response envelopes", async () => {
    const {client, sockets} = fixture();
    const socket = await connect(client, sockets);
    const response = {type:"response",requestId:"other",outcome:{status:"ok",payload:{type:"ack"}}};
    for (const [index,data] of [[1,"x"],[0,JSON.stringify(response)],[0,JSON.stringify({type:"shuttingDown"})],
        [0,"字".repeat(50_000)]]) {
      const pending = client.request({type:"getSettings"});
      const requestId = JSON.parse(socket.sent.at(-1)!).requestId;
      socket.receive({type:"responseChunk",requestId,index,last:true,data});
      await expect(pending).rejects.toThrow("response chunks");
      expect(client.connected).toBe(true);
    }
    client.disconnect();
  });

  test("drops partial responses on disconnect and ignores stale ids", async () => {
    const {client,sockets} = fixture();
    const first = await connect(client,sockets);
    const pending = client.request({type:"getSettings"});
    const requestId = JSON.parse(first.sent[1]!).requestId;
    first.receive({type:"responseChunk",requestId,index:0,last:false,data:'{"type":'});
    client.disconnect();
    await expect(pending).rejects.toThrow("disconnected");
    const second = await connect(client,sockets);
    second.receive({type:"responseChunk",requestId,index:1,last:true,data:'"shuttingDown"}'});
    expect(client.connected).toBe(true);
    client.disconnect();
  });
});

describe("dedicated attachment transport", () => {
  const hello = {
    type: "hello", protocolVersion: PROTOCOL_VERSION, daemonVersion: "test",
    epoch: "worker-epoch", instanceId: "service-id", capabilities: ["dedicatedTransfers"],
  };
  const upload = { type: "storeBlob", mimeType: "image/png", bytes: "YQ==" } as const;
  const download = { type: "readBlob", reference: "blob" } as const;

  async function setup(now?: () => number) {
    const { client, sockets } = fixture(undefined, now);
    const ready = client.connect();
    const primary = sockets[0]!;
    primary.open();
    primary.receive(hello);
    await ready;
    return { client, sockets, primary };
  }

  async function openTransfer(socket: FakeSocket) {
    socket.open();
    expect(JSON.parse(socket.sent[0]!)).toMatchObject({
      type: "hello", transferOnly: true, supportsChunks: true,
      expectedInstanceId: hello.instanceId, resumeFrom: [],
    });
    expect(socket.sent.length).toBe(1);
    socket.receive(hello);
    await Promise.resolve();
  }

  function ack(socket: FakeSocket, frame = socket.sent.at(-1)!) {
    const { requestId } = JSON.parse(frame);
    socket.receive({ type: "response", requestId, outcome: { status: "ok", payload: { type: "ack" } } });
  }

  test("uses a single attachment socket without delaying ordered controls or replaying events", async () => {
    const { client, sockets, primary } = await setup();
    const events: number[] = [];
    client.subscribe("s", "r", (event) => events.push(event.sequence));
    const live = { type: "event", sessionId: "s", runtimeId: "r", epoch: hello.epoch,
      event: { kind: "turnStarted" }, sequence: 1 };
    primary.receive(live);
    const uploads = [
      client.request(upload),
      client.request({ type: "importAttachment", name: "test", upload: { kind: "file", data_base64: "Yg==" } }),
      client.request(download),
      client.request({ type: "readAttachment", reference: "folder", path: "test" }),
    ];
    const transfer = sockets[1]!;
    expect(sockets).toHaveLength(2);
    await openTransfer(transfer);
    expect(transfer.sent).toHaveLength(2);
    transfer.receive({ ...live, sequence: 2 });
    expect(events).toEqual([1]);
    expect(client.replayCursors()[0]?.sequence).toBe(1);
    const controls = [
      client.request({ type: "prompt", prompt: "local" }, "s", "r"),
      client.request({ type: "respond", requestId: "p", optionId: "decline" }, "s", "r"),
      client.request({ type: "cancel" }, "s", "r"),
    ];
    const frames = primary.sent.slice(1);
    expect(frames.map((frame) => JSON.parse(frame).command.type)).toEqual(["prompt", "respond", "cancel"]);
    for (const frame of frames) ack(primary, frame);
    await Promise.all(controls);
    expect(transfer.sent).toHaveLength(2);
    for (const [index, type] of ["storeBlob", "importAttachment", "readBlob", "readAttachment"].entries()) {
      const { command, requestId } = JSON.parse(transfer.sent.at(-1)!);
      expect(command.type).toBe(type);
      if (type === "readBlob") {
        const body = JSON.stringify({ type: "response", requestId,
          outcome: { status: "ok", payload: { type: "blobData", bytes: "YQ==" } } });
        transfer.receive({ type: "responseChunk", requestId, index: 0, last: false, data: body.slice(0, 15) });
        transfer.receive({ type: "responseChunk", requestId, index: 1, last: true, data: body.slice(15) });
        expect(await uploads[index]).toEqual({ type: "blobData", bytes: "YQ==" });
      } else {
        ack(transfer);
        await uploads[index];
      }
    }
    expect(sockets).toHaveLength(2);
    client.disconnect();
    expect(transfer.readyState).toBe(3);
  });

  test("keeps the existing socket for older workers", async () => {
    const { client, sockets } = fixture();
    const primary = await connect(client, sockets);
    const result = client.request(upload);
    expect(JSON.parse(primary.sent[1]!).command).toEqual(upload);
    ack(primary);
    await result;
    expect(sockets).toHaveLength(1);
    client.disconnect();
  });

  test("authenticates the transfer with the issued web ticket, never the original password", async () => {
    const urls: string[] = [];
    const sockets: FakeSocket[] = [];
    const client = new LauncherClient({
      address: "wss://host.example", webLogin: "remember", token: "initial",
      webSocketFactory: (url) => {
        const socket = new FakeSocket();
        sockets.push(socket);
        urls.push(url);
        return socket;
      },
    });
    const ready = client.connect();
    sockets[0]!.open();
    sockets[0]!.receive({ ...hello, rememberedSession: "ticket" });
    await ready;
    const pending = client.request(download);
    const transfer = sockets[1]!;
    expect(urls).toEqual(["wss://host.example/web/v1?remember", "wss://host.example/web/v1?resume"]);
    await openTransfer(transfer);
    expect(JSON.parse(transfer.sent[0]!).token).toBe("ticket");
    ack(transfer);
    await pending;
    expect(sockets).toHaveLength(2);
    client.disconnect();
  });

  test("refuses to send bytes across instance, epoch or capability changes", async () => {
    const { client, sockets, primary } = await setup();
    for (const changed of [{ instanceId: "replacement" }, { instanceId: undefined },
      { epoch: "restarted" }, { epoch: undefined }, { capabilities: [] }]) {
      const response = client.request(upload);
      const transfer = sockets.at(-1)!;
      transfer.open();
      transfer.receive({ ...hello, ...changed });
      await expect(response).rejects.toMatchObject({ kind: "handshake" });
      expect(transfer.sent).toHaveLength(1);
      expect(transfer.readyState).toBe(3);
      expect(client.connected).toBe(true);
    }
    expect(primary.sent).toHaveLength(1);
    client.disconnect();
  });

  test("never repeats an interrupted upload and rejects queued work on either socket closing", async () => {
    for (const dropPrimary of [false, true]) {
      const { client, sockets, primary } = await setup();
      const results = Promise.allSettled([client.request(upload), client.request(download)]);
      const transfer = sockets[1]!;
      await openTransfer(transfer);
      (dropPrimary ? primary : transfer).emitClose();
      expect((await results).map((r) => r.status)).toEqual(["rejected", "rejected"]);
      expect(transfer.readyState).toBe(3);
      expect(transfer.sent).toHaveLength(2);
      expect(sockets).toHaveLength(2);
      expect(client.connected).toBe(!dropPrimary);
      client.disconnect();
    }
  });

  test("tracks the transfer during negotiation, rejects immediate updates and aborts a pending handshake", async () => {
    const { client, sockets } = await setup();
    const check = client.service.check();
    const service = sockets.at(-1)!;
    service.open();
    service.receive({ type: "result", result: { instanceId: hello.instanceId, latestEligible: "next",
      planId: "p", expectedBuildId: "build", targetDigest: "digest", canApplyNow: true } });
    await check;
    const result = client.request(upload);
    const transfer = sockets.at(-1)!;
    await client.service.apply("now");
    expect(client.service.snapshot().error).toBe("clientBusy");
    client.disconnect();
    await expect(result).rejects.toMatchObject({ kind: "aborted" });
    transfer.open();
    transfer.receive(hello);
    expect(transfer.sent).toHaveLength(0);
  });

  function replyTransfer(socket: FakeSocket, result: unknown) {
    const { requestId } = JSON.parse(socket.sent.at(-1)!);
    socket.receive({ type: "response", requestId, outcome: { status: "ok", payload: { type: "transfer", result } } });
  }

  test("an open handle blocks service updates between chunks until its transport closes", async () => {
    const { client, sockets } = await setup();
    const check = client.service.check();
    const service = sockets.at(-1)!;
    service.open();
    service.receive({ type: "result", result: { instanceId: hello.instanceId, latestEligible: "next",
      planId: "p", expectedBuildId: "build", targetDigest: "digest", canSchedule: true } });
    await check;
    const start = client.request({ type: "transfer", operation: { type: "beginDownload", path: "/file" } });
    const transfer = sockets.at(-1)!;
    await openTransfer(transfer);
    replyTransfer(transfer, { type: "ready", id: "a", name: "file", entries: [] });
    await start;
    await client.service.apply("whenIdle");
    expect(client.service.snapshot().error).toBe("clientBusy");
    transfer.emitClose();
    const apply = client.service.apply("whenIdle");
    const fresh = sockets.at(-1)!;
    expect(fresh).not.toBe(transfer);
    fresh.open();
    fresh.receive({ type: "result", result: { instanceId: hello.instanceId } });
    await apply;
    expect(client.service.snapshot().error).toBeUndefined();
    client.disconnect();
  });

  test("unrelated attachment requests do not extend an abandoned handle", async () => {
    let clock = 0;
    const { client, sockets } = await setup(() => clock);
    const start = client.request({ type: "transfer", operation: { type: "beginDownload", path: "/file" } });
    const transfer = sockets[1]!;
    await openTransfer(transfer);
    replyTransfer(transfer, { type: "ready", id: "a", name: "file", entries: [] });
    await start;
    clock += 300_001;
    const other = client.request(upload);
    ack(transfer);
    await other;
    await new Promise(resolve => setTimeout(resolve, 225));
    expect(transfer.readyState).toBe(3);
    expect(client.connected).toBe(true);
    client.disconnect();
  });

  test("keeps active file handles across pauses, then releases after cancel and finish", async () => {
    const { client, sockets } = await setup();
    const entries = [{ components: [], isDir: false, size: 1 }];
    const first = client.request({ type: "transfer", operation: { type: "beginUpload", name: "slow", entries } });
    const transfer = sockets[1]!;
    await openTransfer(transfer);
    replyTransfer(transfer, { type: "ready", id: "a", name: "slow", entries });
    await first;
    const second = client.request({ type: "transfer", operation: { type: "beginDownload", path: "/other" } });
    replyTransfer(transfer, { type: "ready", id: "b", name: "other", entries });
    await second;
    const cancel = client.request({ type: "transfer", operation: { type: "cancel", id: "b" } });
    replyTransfer(transfer, { type: "done" });
    await cancel;
    await new Promise(resolve => setTimeout(resolve, 225));
    expect(transfer.readyState).toBe(1);
    const chunk = client.request({ type: "transfer", operation: { type: "writeChunk", id: "a", offset: 0, data: "AA==" } });
    replyTransfer(transfer, { type: "progress", offset: 1, total: 1 });
    await chunk;
    const finish = client.request({ type: "transfer", operation: { type: "finish", id: "a" } });
    replyTransfer(transfer, { type: "resolved", path: "/slow", name: "slow", isDir: false, reference: "file" });
    await finish;
    await new Promise(resolve => setTimeout(resolve, 225));
    expect(sockets).toHaveLength(2);
    expect(transfer.readyState).toBe(3);
    expect(client.connected).toBe(true);
    client.disconnect();
  });

  test("a failed read gives up the handle without keeping its socket busy", async () => {
    const { client, sockets } = await setup();
    const start = client.request({ type: "transfer", operation: { type: "beginDownload", path: "/file" } });
    const transfer = sockets[1]!;
    await openTransfer(transfer);
    replyTransfer(transfer, { type: "ready", id: "a", name: "file", entries: [] });
    await start;
    const read = client.request({ type: "transfer", operation: { type: "readChunk", id: "a", offset: 0 } });
    const { requestId } = JSON.parse(transfer.sent.at(-1)!);
    transfer.receive({ type: "response", requestId, outcome: { status: "error", error: { message: "expired" } } });
    await expect(read).rejects.toThrow("expired");
    await new Promise(resolve => setTimeout(resolve, 225));
    expect(transfer.readyState).toBe(3);
    expect(client.connected).toBe(true);
    client.disconnect();
  });

  test("closes an idle transfer after a short burst while keeping the primary socket open", async () => {
    const { client, sockets, primary } = await setup();
    const first = client.request(upload);
    const transfer = sockets[1]!;
    await openTransfer(transfer);
    ack(transfer);
    await first;
    const second = client.request(download);
    expect(sockets).toHaveLength(2);
    ack(transfer);
    await second;
    await new Promise((resolve) => setTimeout(resolve, 225));
    expect(transfer.readyState).toBe(3);
    expect(primary.readyState).toBe(1);
    expect(client.connected).toBe(true);
    client.disconnect();
  });

  test("times out an in-flight transfer, drops its queued work and ignores stale replies", async () => {
    const { client, sockets } = await setup();
    const first = client.request(upload, undefined, undefined, { timeoutMs: 10 });
    const queued = client.request(download);
    const results = Promise.allSettled([first, queued]);
    const old = sockets[1]!;
    await openTransfer(old);
    expect((await results).map((r) => r.status)).toEqual(["rejected", "rejected"]);
    expect(old.readyState).toBe(3);
    expect(old.sent).toHaveLength(2);
    const next = client.request(download);
    const fresh = sockets[2]!;
    await openTransfer(fresh);
    ack(old, fresh.sent[1]!);
    const { requestId } = JSON.parse(fresh.sent[1]!);
    fresh.receive({ type: "response", requestId, outcome: { status: "ok", payload: { type: "blobData", bytes: "Yg==" } } });
    expect(await next).toEqual({ type: "blobData", bytes: "Yg==" });
    expect(client.connected).toBe(true);
    client.disconnect();
  });

  test("reuses the transfer after an ordinary RPC error on an unmanaged worker", async () => {
    const { client, sockets } = fixture();
    const ready = client.connect();
    const standalone = { ...hello, instanceId: undefined };
    sockets[0]!.open();
    sockets[0]!.receive(standalone);
    await ready;
    const missing = client.request(download);
    const transfer = sockets[1]!;
    transfer.open();
    transfer.receive(standalone);
    await Promise.resolve();
    const { requestId } = JSON.parse(transfer.sent[1]!);
    transfer.receive({ type: "response", requestId, outcome: { status: "error", error: { message: "not found" } } });
    await expect(missing).rejects.toThrow("not found");
    const next = client.request(upload);
    ack(transfer);
    await next;
    expect(sockets).toHaveLength(2);
    client.disconnect();
  });

  test("bounds the queue and includes queue time in request deadlines", async () => {
    const { client, sockets } = await setup();
    const active = client.request(download);
    const expired = client.request(upload, undefined, undefined, { timeoutMs: 2 });
    await expect(expired).rejects.toMatchObject({ kind: "timeout" });
    const transfer = sockets[1]!;
    await openTransfer(transfer);
    const jobs = Array.from({ length: 63 }, () => client.request(download));
    await expect(client.request(upload)).rejects.toThrow("Transfer queue is full");
    const results = Promise.allSettled([active, ...jobs]);
    client.disconnect();
    expect((await results).filter((job) => job.status === "rejected")).toHaveLength(64);
    expect(transfer.sent).toHaveLength(2);
  });
});

describe("daemon terminal sessions", () => {
  const target = { terminalId: "tab", runtimeId: "shell", cwd: "/project" };
  const tick = () => new Promise<void>((resolve) => setTimeout(resolve, 0));
  const commands = (socket: FakeSocket) => socket.sent.slice(1).map((line) => JSON.parse(line));
  function ack(socket: FakeSocket, payload: unknown = { type: "ack" }) {
    const { requestId } = JSON.parse(socket.sent.at(-1)!);
    socket.receive({ type: "response", requestId, outcome: { status: "ok", payload } });
  }

  async function setup(options: { existing?: boolean; legacy?: boolean } = {}) {
    const { client, sockets } = fixture();
    const output: string[] = [];
    let state!: TerminalStatus;
    let wait: Promise<void> | undefined;
    const shell = new TerminalSession({ ...target, existing: options.existing }, {
      changed: (next) => { state = next; },
      output: (data) => {
        if (state.phase === "replaying") shell.write("query-reply");
        output.push(data);
        return wait;
      },
      reset: () => { output.push("reset"); },
    });
    const stop = shell.start(client);
    async function reconnect(epoch = "daemon") {
      const connecting = client.connect();
      const socket = sockets.at(-1)!;
      socket.open();
      socket.receive({
        type: "hello", protocolVersion: PROTOCOL_VERSION, epoch, daemonVersion: "test",
        capabilities: options.legacy ? [] : ["terminalV2"],
      });
      await connecting;
      await tick();
      return socket;
    }
    function emit(kind: string, payload: unknown, runtimeId = options.legacy ? "tab" : "shell") {
      // All envelopes deliberately repeat their number. The only cursor
      // on this path is the one inside terminalOutput's payload.
      sockets.at(-1)!.receive({ type: "event", sessionId: "tab", runtimeId,
        epoch: "daemon", sequence: 7, event: { kind, payload } });
    }
    function attach(writable = true, gap = false) {
      emit("terminalAttached", { writable, gap, keepAlive: false, cols: 80, rows: 24 });
    }
    function ready(sequence: number) {
      emit("terminalReady", { sequence });
      ack(sockets.at(-1)!);
    }
    return { client, socket: await reconnect(), reconnect, shell, stop, output,
      emit, attach, ready, state: () => state, block: (promise: Promise<void>) => { wait = promise; } };
  }

  test("bounds a paste, coalesces adjacent resizes and never submits Enter after a failed write", async () => {
    const { socket, client, shell, attach, ready, state, stop } = await setup();
    attach();
    ready(0);
    await tick();
    const prefix = "YWFh".repeat(16 * 1024);
    shell.write(prefix + "eA==");
    for (let cols = 81; cols <= 150; cols++) shell.resize(cols, 24);
    shell.write("DQ==");
    const writes = () => commands(socket).filter(({ command }) => command.type === "writeTerminal");
    expect(writes().map((item) => item.command.data)).toEqual([prefix]);
    ack(socket);
    await tick();
    expect(writes().map((item) => item.command.data)).toEqual([prefix, "eA=="]);
    ack(socket);
    await tick();
    expect(commands(socket).slice(-2).map((item) => item.command)).toEqual([
      { type: "resizeTerminal", cols: 150, rows: 24 },
      { type: "writeTerminal", data: "DQ==" },
    ]);
    ack(socket);
    await tick();
    shell.write("eA==");
    shell.write("DQ==");
    const { requestId } = commands(socket).at(-1);
    socket.receive({ type: "response", requestId,
      outcome: { status: "error", error: { message: "partial input" } } });
    await tick();
    expect(state()).toMatchObject({ phase: "error", writable: false, error: "partial input" });
    shell.retry();
    await tick();
    expect(commands(socket).at(-1).command.type).toBe("attachTerminal");
    attach();
    ready(0);
    await tick();
    expect(state().writable).toBe(true);
    expect(writes()).toHaveLength(4);
    stop();
    client.disconnect();
  });

  test("an oversized paste sends nothing and queued input never crosses reconnect", async () => {
    const { socket, client, shell, attach, ready, reconnect, state, stop } = await setup();
    attach();
    ready(0);
    await tick();
    shell.write("eA==");
    shell.write("DQ==");
    socket.emitClose();
    const next = await reconnect();
    attach();
    ready(0);
    await tick();
    shell.write("YWFh".repeat(2 * 1024 * 1024));
    expect(state().phase).toBe("error");
    expect(commands(next).some((item) => item.command.type === "writeTerminal")).toBe(false);
    stop();
    client.disconnect();
  });

  test("resumes only written bytes, with no shell restart, chat cursors or replay query replies", async () => {
    const { socket, reconnect, client, shell, output, emit, attach, ready, state, stop } = await setup();
    expect(commands(socket)[0]).toMatchObject({
      sessionId: "tab", runtimeId: "shell", command: { type: "createTerminal", cwd: "/project" },
    });
    attach();
    ready(0);
    emit("terminalOutput", { data: "YQ==", sequence: 1, replay: false });
    emit("terminalOutput", { data: "YQ==", sequence: 1, replay: false });
    emit("terminalOutput", { data: "old", sequence: 2, replay: false }, "old-shell");
    await tick();
    expect(output).toEqual(["YQ=="]);
    expect(client.replayCursors()).toEqual([]);
    socket.emitClose();
    shell.write("disconnected");
    shell.resize(100, 50);
    const next = await reconnect();
    expect(commands(next)[0].command).toEqual({
      type: "attachTerminal", afterSequence: 1, claimIfFree: true, takeControl: false,
    });
    attach();
    emit("terminalOutput", { data: "YmM=", firstSequence: 2, sequence: 3, replay: true });
    ready(3);
    emit("terminalOutput", { data: "ZA==", sequence: 4, replay: false });
    await tick();
    expect(output).toEqual(["YQ==", "YmM=", "ZA=="]);
    expect(state()).toMatchObject({ phase: "ready", writable: true });
    expect(commands(next).map((item) => item.command)).toEqual([
      expect.objectContaining({ type: "attachTerminal" }),
      { type: "resizeTerminal", cols: 100, rows: 50 },
    ]);
    shell.write("eA==");
    expect(commands(next).at(-1).command).toEqual({ type: "writeTerminal", data: "eA==" });
    stop();
    expect(commands(next).at(-1).command.type).toBe("detachTerminal");
    emit("terminalOutput", { data: "late", sequence: 5, replay: false });
    expect(client.replayCursors()).toEqual([]);
    client.disconnect();
  });

  test("reconnect waits for an in-flight native write and discards the stale queue", async () => {
    const { socket, block, output, emit, attach, ready, reconnect, client, stop } = await setup();
    let release!: () => void;
    block(new Promise<void>((resolve) => { release = resolve; }));
    attach();
    ready(0);
    emit("terminalOutput", { data: "MQ==", sequence: 1, replay: false });
    emit("terminalOutput", { data: "Mg==", sequence: 2, replay: false });
    await tick();
    socket.emitClose();
    const next = await reconnect();
    expect(commands(next)).toEqual([]);
    release();
    await tick();
    expect(output).toEqual(["MQ=="]);
    expect(commands(next)[0].command.afterSequence).toBe(1);
    attach();
    emit("terminalOutput", { data: "Mg==", sequence: 2, replay: true });
    ready(2);
    await tick();
    expect(output).toEqual(["MQ==", "Mg=="]);
    stop();
    client.disconnect();
  });

  test("flags replay gaps, gates writes, transfers control explicitly and respects terminal exit", async () => {
    const { socket, shell, emit, attach, ready, output, state, stop, reconnect, client } =
      await setup({ existing: true });
    expect(commands(socket)[0].command).toMatchObject({ type: "attachTerminal", takeControl: false });
    attach(false, true);
    emit("terminalOutput", { data: "eA==", firstSequence: 5, sequence: 8, replay: true });
    ready(8);
    await tick();
    expect(output).toEqual(["reset", "eA=="]);
    expect(state()).toMatchObject({ phase: "ready", gap: true, writable: false });
    shell.write("forbidden");
    shell.resize(120, 24);
    await shell.terminate();
    await shell.setKeepAlive(true);
    expect(commands(socket)).toHaveLength(1);
    shell.takeControl();
    await tick();
    expect(commands(socket)[1].command).toMatchObject({
      type: "attachTerminal", takeControl: true, afterSequence: 8,
    });
    attach();
    ready(8);
    await tick();
    const pin = shell.setKeepAlive(true);
    expect(commands(socket).at(-1).command).toEqual({ type: "setTerminalKeepAlive", keepAlive: true });
    emit("terminalControl", { writable: true, keepAlive: true });
    ack(socket);
    await pin;
    await tick();
    expect(state().keepAlive).toBe(true);
    emit("terminalControl", { writable: false, keepAlive: true });
    await tick();
    expect(state().writable).toBe(false);
    emit("terminalExited", { closed: false });
    await tick();
    expect(state().phase).toBe("exited");
    socket.emitClose();
    expect(commands(await reconnect())).toEqual([]);
    stop();
    client.disconnect();
  });

  test("a live gap stops input and can retry from the last good cursor", async () => {
    const { socket, reconnect, shell, emit, attach, ready, state, stop, client } = await setup();
    attach();
    ready(0);
    emit("terminalOutput", { data: "eA==", sequence: 3, replay: false });
    await tick();
    expect(state().phase).toBe("error");
    expect(commands(socket).at(-1).command.type).toBe("detachTerminal");
    shell.retry();
    await tick();
    expect(commands(socket).at(-1).command).toMatchObject({ type: "attachTerminal", afterSequence: 0 });
    socket.emitClose();
    expect(commands(await reconnect("new-daemon"))).toEqual([]);
    expect(state().phase).toBe("exited");
    stop();
    client.disconnect();
  });

  test("a lagged stream resumes on its own socket, including a filtered replay batch", async () => {
    const { socket, emit, attach, ready, output, state, stop, client } = await setup({ existing: true });
    attach();
    emit("terminalOutput", { firstSequence: 1, sequence: 4, replay: true, data: "" });
    emit("terminalLagged", null);
    ack(socket);
    await tick();
    expect(commands(socket).at(-1).command).toEqual({
      type: "attachTerminal", afterSequence: 4, takeControl: false, claimIfFree: true,
    });
    attach();
    emit("terminalOutput", { firstSequence: 5, sequence: 7, replay: true, data: "YWJj" });
    ready(7);
    await tick();
    expect(output).toEqual(["YWJj"]);
    expect(state()).toMatchObject({ phase: "ready", writable: true, gap: false });
    stop();
    client.disconnect();
  });

  test("lists the selected workspace and only terminates after an explicit request", async () => {
    const { socket, emit, attach, ready, shell, state, stop, client } = await setup();
    attach();
    ready(0);
    await tick();
    const list = listTerminals(client, "/project");
    expect(commands(socket).at(-1).command).toEqual({ type: "listTerminals", cwd: "/project" });
    const entry = { ...target, cols: 80, rows: 24, keepAlive: false, hasWriter: true, exited: false };
    ack(socket, { type: "terminalList", terminals: [entry] });
    expect(await list).toEqual([entry]);
    const end = shell.terminate();
    expect(commands(socket).at(-1)).toMatchObject({
      sessionId: "tab", runtimeId: "shell", command: { type: "closeTerminal" },
    });
    emit("terminalExited", { closed: true });
    ack(socket);
    await end;
    await tick();
    expect(state().phase).toBe("exited");
    stop();
    expect(commands(socket).filter((r) => r.command.type === "closeTerminal")).toHaveLength(1);
    expect(commands(socket).at(-1).command.type).toBe("closeTerminal");
    client.disconnect();
  });

  test("legacy sockets retain their wire format and never reopen on reconnect", async () => {
    const { socket, reconnect, emit, state, output, stop, client } = await setup({ legacy: true });
    expect(await listTerminals(client, "/project")).toEqual([]);
    expect(commands(socket)[0]).toMatchObject({
      sessionId: "tab", runtimeId: "tab", command: { type: "openTerminal" },
    });
    ack(socket);
    emit("terminalOutput", { data: "YQ==" });
    emit("terminalOutput", "Yg==");
    await tick();
    expect(output).toEqual(["YQ==", "Yg=="]);
    expect(state().writable).toBe(true);
    socket.emitClose();
    const next = await reconnect();
    expect(state().phase).toBe("exited");
    stop();
    expect(commands(next)).toEqual([]);
    client.disconnect();
  });
});
