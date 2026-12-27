import { ServiceController, serviceEndpoint } from "./service";
import { revokeComputerAccess } from "./computer-use";
import {
  MAX_WIRE_MESSAGE_BYTES,
  PROTOCOL_VERSION,
  type AgentSession,
  type ClientMessage,
  type Command,
  type DaemonInfo,
  type ProviderKind,
  type ProviderUpdateStage,
  type ReplayCursor,
  type ResponsePayload,
  type SequencedEvent,
  type ServerMessage,
} from "./generated";

const NIL_UUID = "00000000-0000-0000-0000-000000000000";
const OPEN = 1;
const MAX_BUFFERED_EVENTS_PER_RUNTIME = 4096;
const MAX_RESPONSE_BYTES = 64 * 1024 * 1024;
const MAX_CHUNK_BYTES = 128 * 1024;
// Coalesce back-to-back selections without retaining a maintenance blocker.
const TRANSFER_IDLE_MS = 150;
// Matches the worker's per-handle inactivity timeout in attachments/transfers.rs.
const TRANSFER_INACTIVE_MS = 300_000;
const MAX_TRANSFER_REQUESTS = 64;
// Keep aligned with WorkspaceOperation::is_mutation in launcher-protocol.
const TRACKED_WRITES = new Set([
  "ensureProject", "createPickerFolder", "savePickerCopy", "saveAs", "putEditorDraft",
  "discardReviewFile", "discardRepositoryChanges",
  "checkoutBranch", "writeTextFile", "commit", "push", "setReviewFileStaged",
  "reviewCommit", "reviewPush", "fetch", "pull", "createWorktree",
]);
// Uploads are mostly ASCII base64. Bound the serialized strings retained by
// the queue (UTF-16 code units), including the in-flight request.
const MAX_TRANSFER_CHARS = 64 * 1024 * 1024;

/** Allow Git inspection (90s) and the provider (180s) to finish before
 * dropping a generation response. Explicit client/request deadlines win. */
export function defaultRequestTimeoutMs(command: Command): number {
  // Include the daemon queue and final version probe in the wait for an installer.
  if (command.type === "updateProviderClient") return 300_000;
  return command.type === "workspace" && command.operation.type === "generateCommitMessage"
    ? 300_000 : 120_000;
}

export type EventListener = (event: SequencedEvent) => void;
type Attachment = Extract<ResponsePayload, { type: "sessionRuntime" }>;
type RecoveryListener = (snapshot: AgentSession, attached: Attachment) => void;
export type LauncherConnectionState = "disconnected" | "connecting" | "connected";
export type ConnectionStateListener = (state: LauncherConnectionState) => void;

export interface WebSocketLike {
  readonly readyState: number;
  send(data: string): void;
  close(code?: number, reason?: string): void;
  addEventListener(type: "open", listener: () => void): void;
  addEventListener(type: "message", listener: (event: MessageEvent) => void): void;
  addEventListener(type: "error", listener: () => void): void;
  addEventListener(type: "close", listener: (event: CloseEvent) => void): void;
}

type WebLogin = "password" | "remember" | "resume";

type ClientDiagnostic = {
  name: "connection.failed" | "connection.closed" | "connection.recovered" | "connection.invalid_response"
    | "rpc.wait_failed" | "rpc.send_failed" | "rpc.client_failed" | "replay.buffer_overflow";
  timestamp_ms: number;
  cause?: LauncherConnectionFailure;
  connection?: string;
  request?: string;
};

const diagnosticId = (id?: string) => typeof id === "string" &&
  /^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/i.test(id) ? id : undefined;

export interface LauncherClientOptions {
  /** A daemon address (`127.0.0.1:34123`) or complete ws(s) URL. */
  address: string;
  token: string;
  /** Only set by the same-origin, bundled Web UI. */
  webLogin?: WebLogin;
  clientId?: string;
  instanceId?: string;
  storeId?: string;
  onInstanceId?: (id: string) => void;
  onStoreId?: (id: string) => void;
  onRecoveredSession?: (session: AgentSession) => void;
  /** Opt-in local transport diagnostics. No payload, peer text or address. */
  onDiagnostic?: (event: ClientDiagnostic) => void;
  requestTimeoutMs?: number;
  /** How long a handshake may take before the attempt fails as `timeout`. */
  connectTimeoutMs?: number;
  webSocketFactory?: (url: string) => WebSocketLike;
  randomUUID?: () => string;
  now?: () => number;
}

export interface RequestOptions {
  /** Overrides the client-wide request timeout for this request. */
  timeoutMs?: number;
  onUpdateProgress?: (requestId: string, stage: ProviderUpdateStage) => void;
}

export class LauncherRpcError extends Error {
  constructor(message: string) {
    super(message);
    this.name = "LauncherRpcError";
  }
}

/** Why a connection attempt failed or an established connection ended. */
export type LauncherConnectionFailure =
  /** The daemon refused the token. */
  | "rejected"
  /** The daemon speaks another protocol version. */
  | "protocol"
  /** Whatever answered did not speak the Launcher protocol. */
  | "handshake"
  /** The socket failed or closed before the handshake completed. */
  | "unreachable"
  /** The handshake did not settle within `connectTimeoutMs`. */
  | "timeout"
  /** An established connection closed. */
  | "closed"
  /** `disconnect()` ended the attempt. */
  | "aborted";

export class LauncherConnectionError extends Error {
  readonly kind: LauncherConnectionFailure;

  constructor(kind: LauncherConnectionFailure, message: string) {
    super(message);
    this.name = "LauncherConnectionError";
    this.kind = kind;
  }

  /** True when a later attempt could succeed without anyone changing anything. */
  get retryable(): boolean {
    return this.kind === "unreachable" || this.kind === "timeout" || this.kind === "closed";
  }
}

interface PendingRequest {
  onUpdateProgress?: RequestOptions["onUpdateProgress"];
  resolve: (payload: ResponsePayload) => void;
  reject: (error: Error) => void;
  timeout?: ReturnType<typeof setTimeout>;
  chunks?: { parts: string[]; bytes: number };
}

interface TransferRequest extends PendingRequest {
  requestId: string;
  wire: string;
  transferId?: string;
}

interface TransferLane {
  client: LauncherClient;
  queue: TransferRequest[];
  chars: number;
  expires: Map<string, number>;
  idle?: ReturnType<typeof setTimeout>;
}

interface LastSequence {
  epoch: string;
  sequence: number;
}

/** Browser-safe client for Launcher's versioned JSON-over-WebSocket protocol. */
export class LauncherClient {
  private report?: (name: ClientDiagnostic["name"], request?: string, cause?: LauncherConnectionFailure) => void;
  readonly clientId: string;
  readonly service: ServiceController;
  private activeTurns = new Set<string>();
  private resync = new Set<string>();
  private awaitingSnapshot = new Set<string>();
  private recoverQueue = new Set<string>();
  private recovering = false;
  private onRecoveredSession?: (session: AgentSession) => void;

  private readonly address: string;
  private token: string;
  private webLogin?: WebLogin;
  private readonly requestTimeoutMs?: number;
  private readonly connectTimeoutMs: number;
  private readonly socketFactory: (url: string) => WebSocketLike;
  private readonly randomUUID: () => string;
  private readonly now: () => number;
  private socket?: WebSocketLike;
  private state: LauncherConnectionState = "disconnected";
  private pending = new Map<string, PendingRequest>();
  private transfers?: TransferLane;
  private expectedStoreId?: string;
  private readonly onStoreId?: (id: string) => void;
  private transferTarget?: { epoch: string; instanceId?: string; storeId?: string };
  private recoverTimers = new Set<ReturnType<typeof setTimeout>>();
  private subscriptions = new Map<string, Map<EventListener, RecoveryListener | undefined>>();
  private pendingEvents = new Map<string, SequencedEvent[]>();
  private taskStateListeners = new Set<(revision: number, sessionIds?: string[]) => void>();
  private settingsListeners = new Set<(revision: number) => void>();
  private providerConfigListeners = new Set<(provider: ProviderKind) => void>();
  private composerDraftsListeners = new Set<(revision: number) => void>();
  private quotaListeners = new Set<(provider: ProviderKind) => void>();
  private connectionStateListeners = new Set<ConnectionStateListener>();
  private sequences = new Map<string, LastSequence>();
  private connectionGeneration = 0;
  private rejectConnect?: (error: Error) => void;
  private receivedAt = 0;
  private disconnectReason: string | null = null;
  private epoch: string | null = null;
  private info: DaemonInfo | null = null;

  constructor(options: LauncherClientOptions) {
    this.address = options.address;
    this.token = options.token;
    this.expectedStoreId = options.storeId;
    this.onStoreId = options.onStoreId;
    this.onRecoveredSession = options.onRecoveredSession;
    this.webLogin = options.webLogin;
    this.requestTimeoutMs = options.requestTimeoutMs;
    this.connectTimeoutMs = options.connectTimeoutMs ?? 15_000;
    this.socketFactory =
      options.webSocketFactory ??
      ((url) => {
        if (typeof WebSocket === "undefined") {
          throw new Error("WebSocket is unavailable; provide webSocketFactory");
        }
        return new WebSocket(url);
      });
    this.randomUUID =
      options.randomUUID ??
      (() => {
        if (typeof crypto === "undefined" || !crypto.randomUUID) {
          throw new Error("crypto.randomUUID is unavailable; provide randomUUID");
        }
        return crypto.randomUUID();
      });
    this.now = options.now ?? Date.now;
    this.clientId = options.clientId ?? this.randomUUID();
    const { onDiagnostic } = options;
    if (onDiagnostic) {
      // One cooldown per fixed event name, shared with attachment sockets.
      const last = new Map<ClientDiagnostic["name"], number>();
      this.report = (name, request, cause) => {
        try {
          const now = this.now();
          const previous = last.get(name);
          if (previous !== undefined && now >= previous && now - previous < 10_000) return;
          last.set(name, now);
          onDiagnostic({ name, timestamp_ms: now, cause,
            connection: diagnosticId(this.clientId), request: diagnosticId(request) });
        } catch { /* Diagnostics must never prevent settling an RPC. */ }
      };
    }
    this.service = new ServiceController({
      address: this.address, token: () => this.token, socket: this.socketFactory, uuid: this.randomUUID,
      expected: options.instanceId, onPin: options.onInstanceId,
      idle: () => !this.activeTurns.size,
      settled: () => !this.pending.size && !this.transfers?.queue.length && !this.transfers?.expires.size &&
        !this.awaitingSnapshot.size && this.state !== "connecting",
      pause: () => this.disconnect(),
      legacy: () => this.info && ({instanceId: null, runningVersion: this.info.releaseVersion,
        buildId: this.info.buildId, daemonVersion: this.info.daemonVersion, epoch: this.info.epoch}) || undefined,
    });
  }

  get rememberedSession(): string | null {
    return this.webLogin === "resume" ? this.token : null;
  }

  get connected(): boolean {
    return this.state === "connected";
  }

  get connectionState(): LauncherConnectionState {
    return this.state;
  }

  /** When the daemon last sent anything on the current or most recent connection; 0 before the first. */
  get lastMessageAt(): number {
    return this.receivedAt;
  }

  /** The close reason of the last established connection that ended remotely, when the peer gave one. */
  get lastDisconnectReason(): string | null {
    return this.disconnectReason;
  }

  get generation(): number { return this.connectionGeneration; }

  /** The daemon epoch observed during the latest handshake, or null before connecting. */
  get serverEpoch(): string | null {
    return this.epoch;
  }

  /** Authenticated metadata for the current connection, without login tickets. */
  get daemonInfo(): Readonly<DaemonInfo> | null {
    return this.info;
  }

  /** Closes any active/pending socket and establishes a fresh WebSocket connection. */
  forceReconnect(): Promise<void> {
    if (this.state !== "disconnected") {
      this.disconnect();
    }
    return this.connect();
  }

  /** Connects, or reconnects while replaying events after the last seen sequence. */
  connect(): Promise<void> {
    if (this.service.snapshot().paused)
      return Promise.reject(new LauncherConnectionError("aborted", "Service update in progress"));
    if (this.state === "connected") return Promise.resolve();
    if (this.state === "connecting") {
      return Promise.reject(new Error("Launcher client is already connecting"));
    }

    this.setConnectionState("connecting");
    const generation = ++this.connectionGeneration;
    const attempt = !this.transferTarget && this.service.pinned
      ? this.connectPinned(generation) : this.connectSocket(generation);
    if (!this.report) return attempt;
    return attempt.catch((error) => {
      const cause = error instanceof LauncherConnectionError ? error.kind : "unreachable";
      if (cause !== "aborted") this.report?.("connection.failed", undefined, cause);
      throw error;
    });
  }

  private async connectPinned(generation: number): Promise<void> {
    let expectedEpoch: string | null | undefined;
    try {
      expectedEpoch = (await this.service.verifyIdentity())?.epoch;
    } catch (cause) {
      if (generation !== this.connectionGeneration)
        throw new LauncherConnectionError("aborted", "Launcher client disconnected");
      this.setConnectionState("disconnected");
      const reason = asError(cause).message;
      if (reason === "authenticationFailed")
        throw new LauncherConnectionError("rejected", "Service authentication failed");
      if (reason === "connectionFailed" || reason === "timeout" || reason === "serviceBusy")
        throw new LauncherConnectionError("unreachable", "Could not verify the service identity");
      throw new LauncherConnectionError("handshake", "The remote service identity could not be verified");
    }
    if (generation !== this.connectionGeneration)
      throw new LauncherConnectionError("aborted", "Launcher client disconnected");
    return this.connectSocket(generation, expectedEpoch);
  }

  private connectSocket(generation: number, expectedEpoch?: string | null): Promise<void> {
    let socket: WebSocketLike;
    try {
      socket = this.socketFactory(daemonUrl(this.address, this.webLogin));
    } catch (error) {
      this.setConnectionState("disconnected");
      return Promise.reject(asError(error));
    }
    this.socket = socket;

    return new Promise((resolve, reject) => {
      let handshakeSettled = false;
      let established = false;
      let socketErrored = false;
      let connectTimer: ReturnType<typeof setTimeout> | undefined;
      const failHandshake = (error: Error) => {
        if (handshakeSettled) return;
        handshakeSettled = true;
        clearTimeout(connectTimer);
        if (this.rejectConnect === failHandshake) this.rejectConnect = undefined;
        this.setConnectionState("disconnected");
        reject(error);
      };
      this.rejectConnect = failHandshake;
      connectTimer = setTimeout(() => {
        if (handshakeSettled) return;
        // Abandon the socket: whatever it reports later must not touch this
        // client, which may already be on its next attempt.
        ++this.connectionGeneration;
        if (this.socket === socket) this.socket = undefined;
        failHandshake(
          new LauncherConnectionError("timeout", "timed out connecting to launcher-daemon"),
        );
        socket.close(1000, "connect timeout");
      }, this.connectTimeoutMs);

      // Sized to keep every resume message below the server's 64 KiB limit.
      const pageSize = 256;
      let resume: ReplayCursor[] = [];
      socket.addEventListener("open", () => {
        if (generation !== this.connectionGeneration) return;
        resume = this.replayCursors();
        if (resume.length > 32 * pageSize) {
          this.invalidateSessions(resume.map((cursor) => cursor.sessionId));
          resume = [];
        }
        const pages = Math.ceil(resume.length / pageSize);
        const hello: ClientMessage = {
          type: "hello",
          protocolVersion: PROTOCOL_VERSION,
          token: this.token,
          clientId: this.clientId,
          resumeFrom: resume,
          supportsResync: true,
          supportsChunks: true,
          supportsProviderReceipts: true,
          supportsDaemonRuntime: true,
          expectedInstanceId: this.service.expectedInstanceId,
          expectedStoreId: this.expectedStoreId,
          transferOnly: this.transferTarget ? true : undefined,
        };
        // Preserve the v9 handshake whenever it fits, even above one page.
        const inline = pages <= 2 ? JSON.stringify(hello) : undefined;
        if (inline && new TextEncoder().encode(inline).length <= 65536) {
          resume = [];
          socket.send(inline);
          return;
        }
        const paged = JSON.stringify({ ...hello, resumePages: pages, resumeFrom: [] });
        if (pages === 0 || new TextEncoder().encode(paged).length > 65536) {
          failHandshake(new LauncherConnectionError("handshake", "Daemon handshake is too large"));
          socket.close(4002, "handshake too large");
          return;
        }
        socket.send(paged);
      });
      socket.addEventListener("message", (event) => {
        if (generation !== this.connectionGeneration || this.socket !== socket || handshakeSettled && !established) return;
        this.receivedAt = this.now();
        let message: ServerMessage;
        try {
          message = JSON.parse(String(event.data)) as ServerMessage;
          if (typeof message?.type !== "string") throw new Error("Invalid envelope");
        } catch {
          if (established) this.report?.("connection.invalid_response");
          failHandshake(
            new LauncherConnectionError("handshake", "launcher-daemon sent invalid JSON"),
          );
          return;
        }

        if (!handshakeSettled) {
          if (message.type === "hello") {
            if (message.protocolVersion !== PROTOCOL_VERSION) {
              failHandshake(
                new LauncherConnectionError(
                  "protocol",
                  `daemon protocol ${message.protocolVersion} does not match client protocol ${PROTOCOL_VERSION}`,
                ),
              );
              socket.close(4002, "protocol version mismatch");
              return;
            }
            if (typeof message.daemonVersion !== "string") {
              failHandshake(new LauncherConnectionError("handshake", "Missing daemon version"));
              socket.close(4002, "invalid handshake");
              return;
            }
            const instance = message.instanceId;
            const store = message.storeId;
            if (store != null && (typeof store !== "string" || !store.trim() || store === "00000000-0000-0000-0000-000000000000")) {
              failHandshake(new LauncherConnectionError("handshake", "Invalid daemon store identity"));
              socket.close(4002, "invalid store identity");
              return;
            }
            if (this.transferTarget && (instance !== this.transferTarget.instanceId ||
                store !== this.transferTarget.storeId ||
                message.epoch !== this.transferTarget.epoch || !Array.isArray(message.capabilities) ||
                !message.capabilities.includes("dedicatedTransfers"))) {
              failHandshake(new LauncherConnectionError("handshake", "Transfer endpoint changed"));
              socket.close(4002, "transfer endpoint changed");
              return;
            }
            if (instance != null && (typeof instance !== "string" || !this.service.acceptIdentity(instance))) {
              failHandshake(new LauncherConnectionError("handshake", "The remote service identity has changed"));
              socket.close(4002, "instance mismatch");
              return;
            }
            if (this.expectedStoreId && store !== this.expectedStoreId) {
              failHandshake(new LauncherConnectionError("handshake", "The remote store identity has changed"));
              socket.close(4002, "store mismatch");
              return;
            }
            if (!this.expectedStoreId && typeof store === "string") {
              this.expectedStoreId = store;
              this.onStoreId?.(store);
            }
            if (!instance && expectedEpoch && message.epoch && expectedEpoch !== message.epoch) {
              // Older managers do not echo the identity. A restart between
              // preflight and hello requires a fresh authenticated check.
              failHandshake(new LauncherConnectionError("unreachable", "Service restarted during authentication"));
              socket.close(4002, "stale epoch");
              return;
            }
            if (this.webLogin === "remember") {
              if (!message.rememberedSession) {
                failHandshake(new LauncherConnectionError("handshake", "Daemon did not issue a remembered session"));
                socket.close(4002, "missing remembered session");
                return;
              }
              this.token = message.rememberedSession;
              this.webLogin = "resume";
            }
            const info = daemonInfo(message);
            if (info.epoch) {
              this.invalidateSessions(this.replayCursors().filter((cursor) => cursor.epoch !== info.epoch)
                .map((cursor) => cursor.sessionId));
            }
            if (resume.length > 0 && !info.capabilities.includes("pagedResume")) {
              this.invalidateSessions(resume.map((cursor) => cursor.sessionId));
            } else if (resume.length > 0) {
              for (let i = 0; i < resume.length; i += pageSize) {
                const page: ClientMessage = { type: "resumePage", cursors: resume.slice(i, i + pageSize) };
                socket.send(JSON.stringify(page));
              }
            }
            resume = [];
            this.info = info;
            this.epoch = this.info.epoch;
            handshakeSettled = true;
            established = true;
            clearTimeout(connectTimer);
            if (this.rejectConnect === failHandshake) this.rejectConnect = undefined;
            if (generation > 1) this.report?.("connection.recovered");
            this.setConnectionState("connected");
            for (const id of this.awaitingSnapshot) this.recoverQueue.add(id);
            void this.recoverSessions();
            if (!this.transferTarget && this.info?.installationKind === "managed" && !this.service.snapshot().status)
              void this.service.refresh();
            resolve();
            return;
          }
          if (message.type === "rejected") {
            failHandshake(rejectionError(message.message));
            socket.close(4008, "authentication rejected");
            return;
          }
          failHandshake(
            new LauncherConnectionError(
              "handshake",
              "launcher-daemon sent an invalid handshake response",
            ),
          );
          socket.close(4002, "invalid handshake");
          return;
        }
        if (this.transferTarget && message.type !== "response" && message.type !== "responseChunk" &&
            message.type !== "shuttingDown") return;
        this.handleMessage(message);
      });
      socket.addEventListener("error", () => {
        // React Native puts the useful native network error on the close
        // event's reason, immediately after this otherwise-empty error event.
        socketErrored = true;
      });
      socket.addEventListener("close", (event) => {
        if (generation !== this.connectionGeneration || this.socket !== socket) return;
        const reason = event.reason?.trim();
        if (established) {
          this.disconnectReason = reason || null;
          this.report?.("connection.closed");
        }
        failHandshake(
          new LauncherConnectionError(
            "unreachable",
            reason ||
              (socketErrored
                ? "launcher-daemon connection failed"
                : "launcher-daemon disconnected during handshake"),
          ),
        );
        this.markDisconnected(
          new LauncherConnectionError("closed", "launcher-daemon disconnected"),
        );
      });
    });
  }

  request(
    command: Command,
    sessionId = NIL_UUID,
    runtimeId = NIL_UUID,
    options: RequestOptions = {},
  ): Promise<ResponsePayload> {
    let socket: WebSocketLike;
    try {
      socket = this.requireSocket();
    } catch (error) {
      return Promise.reject(asError(error));
    }
    const requestId = this.randomUUID();
    const message: ClientMessage = {
      type: "request",
      requestId,
      sessionId,
      runtimeId,
      command,
    };

    try {
      const timeoutMs = options.timeoutMs ?? this.requestTimeoutMs ?? defaultRequestTimeoutMs(command);
      const wire = JSON.stringify(message);
      if (this.useTransfer(command)) {
        const id = command.type === "transfer" && "id" in command.operation ? command.operation.id : undefined;
        return this.queueTransfer(requestId, wire, timeoutMs, id);
      }
      if (command.type === "workspace" && command.operation.type === "writeTextFile" &&
          command.operation.expected_version != null && !this.info?.capabilities.includes("versionedFiles")) {
        throw new LauncherRpcError("This daemon cannot verify the file version. Your edits were not saved.");
      }
      const track = command.type === "workspace" && options.timeoutMs === undefined &&
        TRACKED_WRITES.has(command.operation.type) && this.info?.capabilities.includes("workspaceReceipts");
      const result = this.sendRequest(socket, requestId, wire, timeoutMs, options.onUpdateProgress, track);
      if (command.type !== "respond" && command.type !== "respondUserInput") return result;
      return result.then((payload) => {
        // An answer can change Waiting to Working without a new event sequence.
        // Retry a concurrent snapshot instead of restoring its pre-answer status.
        if (this.awaitingSnapshot.has(sessionId)) {
          this.recoverQueue.add(sessionId);
          void this.recoverSessions();
        }
        return payload;
      }, (error) => {
        // A lost reply can mean the provider already received the answer.
        // Read the authoritative controls on reconnect. Never resend it.
        if (this.onRecoveredSession && this.subscriptions.has(subscriptionKey(sessionId, runtimeId))) {
          this.invalidateSessions([sessionId]);
        }
        throw error;
      });
    } catch (error) {
      return Promise.reject(asError(error));
    }
  }

  private sendRequest(
    socket: WebSocketLike, requestId: string, wire: string, timeoutMs?: number,
    onUpdateProgress?: RequestOptions["onUpdateProgress"], trackWorkspaceWrite = false,
  ): Promise<ResponsePayload> {
    return new Promise((resolve, reject) => {
      // A transfer has one deadline spanning queueing, handshake and I/O.
      const timeout = timeoutMs === undefined ? undefined : setTimeout(() => {
        this.report?.("rpc.wait_failed", requestId, "timeout");
        this.pending.delete(requestId);
        // Follow the original write on this connection. Never issue it twice.
        if (trackWorkspaceWrite && this.socket === socket) {
          resolve(this.request({ type: "workspace", operation: { type: "awaitMutation", request_id: requestId } }));
        } else {
          reject(new Error("timed out waiting for launcher-daemon"));
        }
      }, timeoutMs);
      this.pending.set(requestId, { resolve, reject, timeout, onUpdateProgress });
      try {
        socket.send(wire);
      } catch (error) {
        this.report?.("rpc.send_failed", requestId);
        clearTimeout(timeout);
        this.pending.delete(requestId);
        reject(asError(error));
      }
    });
  }

  private useTransfer(command: Command): boolean {
    return !this.transferTarget && (command.type === "transfer" || command.type === "storeBlob" || command.type === "importAttachment" ||
      command.type === "readBlob" || command.type === "readAttachment") &&
      this.info?.capabilities.includes("dedicatedTransfers") === true;
  }

  /** Keep large frames off the socket that carries approvals and cancellation.
   * Only an authenticated hello matching the primary worker may receive data.
   * A fresh child reuses the regular handshake and chunk parser but has no
   * subscriptions, replay state, management queries or reconnect loop. */
  private queueTransfer(requestId: string, wire: string, timeoutMs: number, transferId?: string): Promise<ResponsePayload> {
    const info = this.info;
    if (!info?.epoch || info.instanceId !== this.service.expectedInstanceId ||
        (info.installationKind === "managed" && !info.instanceId))
      throw new LauncherConnectionError("handshake", "Missing transfer endpoint identity");
    if (wire.length > MAX_WIRE_MESSAGE_BYTES)
      throw new LauncherRpcError("Attachment request exceeds the message limit");
    if ((this.transfers?.queue.length ?? 0) >= MAX_TRANSFER_REQUESTS ||
        (this.transfers?.chars ?? 0) + wire.length > MAX_TRANSFER_CHARS)
      throw new LauncherRpcError("Transfer queue is full");
    if (this.transfers && !this.transfers.queue.length && !this.transfers.client.connected)
      this.closeTransfers();
    if (!this.transfers) {
      const client = new LauncherClient({
        address: this.address, token: this.token, webLogin: this.webLogin,
        clientId: this.clientId, instanceId: info.instanceId, storeId: info.storeId,
        connectTimeoutMs: this.connectTimeoutMs, webSocketFactory: this.socketFactory,
        randomUUID: this.randomUUID, now: this.now,
      });
      client.transferTarget = { instanceId: info.instanceId, storeId: info.storeId, epoch: info.epoch };
      client.report = this.report;
      client.subscribeConnectionState(state => {
        if (state === "disconnected" && this.transfers?.client === client && !this.transfers.queue.length)
          this.closeTransfers();
      });
      this.transfers = { client, queue: [], chars: 0, expires: new Map() };
    }
    const lane = this.transfers;
    clearTimeout(lane.idle);
    return new Promise((resolve, reject) => {
      const job: TransferRequest = { requestId, wire, transferId, resolve, reject };
      job.timeout = setTimeout(() => {
        if (this.transfers !== lane) return;
        const index = lane.queue.indexOf(job);
        if (index < 0) return;
        this.report?.("rpc.wait_failed", requestId, "timeout");
        const reason = new LauncherConnectionError("timeout", "Transfer timed out");
        if (index === 0) return this.closeTransfers(reason);
        lane.queue.splice(index, 1);
        lane.chars -= wire.length;
        reject(reason);
      }, timeoutMs);
      lane.queue.push(job);
      lane.chars += wire.length;
      if (lane.queue.length === 1) void this.drainTransfers(lane);
    });
  }

  private async drainTransfers(lane: TransferLane) {
    try {
      if (!lane.client.connected) await lane.client.connect();
      while (this.transfers === lane && lane.queue.length) {
        const job = lane.queue[0]!;
        try {
          const payload = await lane.client.sendRequest(
            lane.client.requireSocket(), job.requestId, job.wire,
          );
          if (this.transfers !== lane) return;
          // The file picker may take seconds to supply the next chunk. Even
          // with no outstanding RPC, the handle belongs to this exact socket.
          if (payload.type === "transfer") {
            const result = payload.result;
            if (result.type === "ready") lane.expires.set(result.id, this.now() + TRANSFER_INACTIVE_MS);
            else if (job.transferId) {
              if (result.type === "progress" || result.type === "chunk")
                lane.expires.set(job.transferId, this.now() + TRANSFER_INACTIVE_MS);
              else lane.expires.delete(job.transferId);
            }
          }
          job.resolve(payload);
        } catch (error) {
          if (!(error instanceof LauncherRpcError)) throw error;
          if (job.transferId) lane.expires.delete(job.transferId);
          job.reject(error);
        }
        if (this.transfers !== lane) return;
        clearTimeout(job.timeout);
        lane.queue.shift();
        lane.chars -= job.wire.length;
      }
      if (this.transfers === lane) {
        const now = this.now();
        let idleMs = TRANSFER_IDLE_MS;
        for (const [id, until] of lane.expires) {
          if (until <= now) lane.expires.delete(id);
          else idleMs = Math.max(idleMs, until - now);
        }
        lane.idle = setTimeout(() => {
          if (this.transfers === lane && !lane.queue.length) this.closeTransfers();
        }, idleMs);
      }
    } catch (error) {
      if (this.transfers === lane) this.closeTransfers(asError(error));
    }
  }

  private closeTransfers(reason: Error = new LauncherConnectionError("aborted", "Transfer connection closed")) {
    const lane = this.transfers;
    if (!lane) return;
    this.transfers = undefined;
    clearTimeout(lane.idle);
    for (const job of lane.queue.splice(0)) {
      clearTimeout(job.timeout);
      job.reject(reason);
    }
    lane.client.disconnect();
    lane.client.service.dispose();
  }

  async notify(
    command: Command,
    sessionId = NIL_UUID,
    runtimeId = NIL_UUID,
  ): Promise<void> {
    if (this.useTransfer(command)) {
      await this.request(command, sessionId, runtimeId);
      return;
    }
    const message: ClientMessage = {
      type: "request",
      // The nil request id is the protocol's fire-and-forget marker. Runtime
      // ordering is preserved, but high-frequency controls such as terminal
      // input do not create response traffic or response-cache entries.
      requestId: NIL_UUID,
      sessionId,
      runtimeId,
      command,
    };
    this.requireSocket().send(JSON.stringify(message));
  }

  subscribe(
    sessionId: string,
    runtimeId: string,
    listener: EventListener,
    onRecoveredRuntime?: RecoveryListener,
  ): () => void {
    const key = subscriptionKey(sessionId, runtimeId);
    let listeners = this.subscriptions.get(key);
    if (!listeners) {
      listeners = new Map();
      this.subscriptions.set(key, listeners);
    }
    listeners.set(listener, onRecoveredRuntime);
    const buffered = this.pendingEvents.get(key);
    if (buffered && !this.awaitingSnapshot.has(sessionId)) {
      this.pendingEvents.delete(key);
      for (const event of buffered) listener(event);
    }
    return () => {
      listeners?.delete(listener);
      if (listeners?.size === 0 && this.subscriptions.get(key) === listeners) this.subscriptions.delete(key);
    };
  }

  subscribeTaskState(listener: (revision: number, sessionIds?: string[]) => void): () => void {
    this.taskStateListeners.add(listener);
    if (this.resync.size > 0) {
      listener(0, [...this.resync]);
      this.resync.clear();
    }
    return () => this.taskStateListeners.delete(listener);
  }

  subscribeSettingsChanges(listener: (revision: number) => void): () => void {
    this.settingsListeners.add(listener);
    return () => this.settingsListeners.delete(listener);
  }

  subscribeProviderConfigChanges(listener: (provider: ProviderKind) => void): () => void {
    this.providerConfigListeners.add(listener);
    return () => this.providerConfigListeners.delete(listener);
  }

  subscribeComposerDraftChanges(listener: (revision: number) => void): () => void {
    this.composerDraftsListeners.add(listener);
    return () => this.composerDraftsListeners.delete(listener);
  }

  subscribeQuotaUpdates(listener: (provider: ProviderKind) => void): () => void {
    this.quotaListeners.add(listener);
    return () => this.quotaListeners.delete(listener);
  }

  /** Observes connection changes, including remote socket closure. */
  subscribeConnectionState(listener: ConnectionStateListener): () => void {
    this.connectionStateListeners.add(listener);
    listener(this.state);
    return () => this.connectionStateListeners.delete(listener);
  }

  replayCursors(): ReplayCursor[] {
    return [...this.sequences].filter(([key]) => !this.awaitingSnapshot.has(key.split(":")[0]!)).map(([key, cursor]) => {
      const [sessionId, runtimeId] = key.split(":", 2) as [string, string];
      return { sessionId, runtimeId, ...cursor };
    });
  }

  /** Closes only this client connection; it never stops a remotely managed daemon. */
  disconnect(): void {
    for (const timer of this.recoverTimers) clearTimeout(timer);
    this.recoverTimers.clear();
    this.rejectConnect?.(new LauncherConnectionError("aborted", "Launcher client disconnected"));
    ++this.connectionGeneration;
    const socket = this.socket;
    this.socket = undefined;
    this.markDisconnected(new LauncherConnectionError("aborted", "Launcher client disconnected"));
    socket?.close(1000, "client disconnected");
  }

  /** Explicitly requests daemon shutdown, then closes this connection. */
  shutdownDaemon(): void {
    const socket = this.requireSocket();
    socket.send(JSON.stringify({ type: "shutdown" } satisfies ClientMessage));
    this.disconnect();
  }

  private requireSocket(): WebSocketLike {
    if (this.state !== "connected" || !this.socket || this.socket.readyState !== OPEN) {
      throw new Error("launcher-daemon is disconnected");
    }
    return this.socket;
  }

  /** A rejected or unacknowledged mutation must not invent a runtime event.
   * Reconcile even if the next opportunity is after a reconnect. */
  reconcileSession(id: string) {
    this.invalidateSessions([id]);
  }

  private invalidateSessions(ids: string[]) {
    const affected = new Set(ids);
    if (!affected.size) return;
    for (const key of this.sequences.keys()) {
      if (affected.has(key.split(":")[0]!)) {
        this.sequences.delete(key);
        this.pendingEvents.delete(key);
        this.activeTurns.delete(key);
      }
    }
    if (!this.taskStateListeners.size) for (const id of affected) this.resync.add(id);
    if (this.onRecoveredSession) {
      for (const id of affected) {
        this.awaitingSnapshot.add(id);
        this.recoverQueue.add(id);
      }
      void this.recoverSessions();
    }
    for (const listener of this.taskStateListeners) listener(0, [...affected]);
  }

  /** One full snapshot at a time. Live events stay in the normal bounded
   * queue until the cache write lands, and are deduplicated by its watermark. */
  private async recoverSessions() {
    if (this.recovering || !this.onRecoveredSession || !this.connected) return;
    this.recovering = true;
    try {
      while (this.connected && this.recoverQueue.size) {
        const id = this.recoverQueue.values().next().value!;
        const generation = this.connectionGeneration;
        this.recoverQueue.delete(id);
        try {
          const stale = () => !this.connected || generation !== this.connectionGeneration || this.recoverQueue.has(id);
          // A watermark covers both controls and processExited, but the transcript
          // contains neither the pending requests nor a live runtime identity.
          // Recheck even settled sessions: an idle provider may have exited.
          let snapshot: AgentSession | null = null;
          let attached: Attachment | undefined;
          const followers = [...this.subscriptions].filter(([key, listeners]) =>
            key.startsWith(id + ":") && [...listeners.values()].some(Boolean));
          for (let attempt = 0; attempt < 2; attempt++) {
            const response = await this.request({type:"hydrateSession", sessionId:id});
            if (stale()) break;
            if (response.type !== "session" || response.session && response.session.id !== id)
              throw new Error("invalid session recovery");
            snapshot = response.session;
            if (!snapshot || !followers.length) break;
            const runtime = await this.request({ type: "attachSession" }, id);
            if (stale()) break;
            if (runtime.type !== "sessionRuntime") throw new Error("invalid runtime recovery");
            attached = runtime;
            // A replacement or exit raced hydration. Read the completed tail
            // before retiring its subscription and releasing newer frames.
            if (snapshot.turns.at(-1)?.status !== "running" ||
                runtime.runtimeId === snapshot.runtime_event_cursor?.runtime_id) break;
          }
          if (stale()) continue;
          const cursor = snapshot?.runtime_event_cursor;
          const currentEpoch = cursor && (!this.info?.epoch || this.info.epoch === cursor.epoch);
          if (snapshot?.status === "waiting" && attached?.pendingChallenges?.length === 0 &&
              currentEpoch && cursor.runtime_id === attached.runtimeId && snapshot.turns.at(-1)?.status === "running") {
            // Another client can answer between hydration and attachment
            // without advancing the transcript cursor.
            snapshot = { ...snapshot, status: "working" };
          }
          if (snapshot) {
            this.onRecoveredSession(snapshot);
            for (const [key, listeners] of followers) {
              if (!attached || this.subscriptions.get(key) !== listeners) continue;
              for (const restore of listeners.values()) restore?.(snapshot, attached);
            }
          }
          if (currentEpoch && (!attached || cursor.runtime_id === attached.runtimeId)) {
            const key = subscriptionKey(id, cursor.runtime_id);
            const latest = this.sequences.get(key);
            if (!latest || latest.epoch !== cursor.epoch || latest.sequence < cursor.sequence)
              this.sequences.set(key, {epoch: cursor.epoch, sequence: cursor.sequence});
          }
          this.awaitingSnapshot.delete(id);
          for (const [key, buffered] of this.pendingEvents) {
            if (key.split(":")[0] !== id) continue;
            const live = buffered.filter((event) => !cursor || cursor.runtime_id !== event.runtimeId ||
              cursor.epoch !== event.epoch || event.sequence > cursor.sequence);
            const listeners = this.subscriptions.get(key);
            this.pendingEvents.delete(key);
            if (listeners?.size) {
              for (const event of live) for (const listener of listeners.keys()) listener(event);
            } else if (live.length && buffered.at(-1)?.event.kind !== "processExited") {
              this.pendingEvents.set(key, live);
            }
            if (buffered.at(-1)?.event.kind === "processExited") this.sequences.delete(key);
          }
        } catch {
          if (this.connected && generation === this.connectionGeneration) {
            const timer = setTimeout(() => {
              this.recoverTimers.delete(timer);
              if (this.connected && generation === this.connectionGeneration && this.awaitingSnapshot.has(id)) {
                this.recoverQueue.add(id);
                void this.recoverSessions();
              }
            }, 3000);
            this.recoverTimers.add(timer);
          }
        }
      }
    } finally {
      this.recovering = false;
    }
  }

  private handleMessage(message: ServerMessage): void {
    if (message.type === "responseChunk") {
      this.receiveChunk(message);
      return;
    }
    if (message.type === "resyncRequired") {
      this.invalidateSessions(message.sessionIds);
      return;
    }
    if (message.type === "providerUpdateProgress") {
      this.pending.get(message.requestId)?.onUpdateProgress?.(message.requestId, message.stage);
      return;
    }
    if (message.type === "response") {
      const pending = this.pending.get(message.requestId);
      if (!pending) return;
      this.pending.delete(message.requestId);
      clearTimeout(pending.timeout);
      if (pending.chunks) {
        this.report?.("connection.invalid_response", message.requestId);
        pending.reject(new LauncherRpcError("Invalid launcher-daemon response chunks"));
        return;
      }
      const { outcome } = message;
      if (outcome?.status === "ok" && typeof outcome.payload?.type === "string") pending.resolve(outcome.payload);
      else if (outcome?.status === "error" && typeof outcome.error?.message === "string") {
        this.report?.("rpc.client_failed", message.requestId);
        pending.reject(new LauncherRpcError(outcome.error.message));
      } else {
        this.report?.("connection.invalid_response", message.requestId);
        pending.reject(new LauncherRpcError("Invalid launcher-daemon response"));
      }
      return;
    }
    if (message.type === "event") {
      if (this.info?.epoch && message.epoch !== this.info.epoch) return;
      if (message.epoch) {
        this.epoch = message.epoch;
      }
      const key = subscriptionKey(message.sessionId, message.runtimeId);
      if (message.sequence === 0 && message.event.kind === "computerUseUpdated" &&
          message.sessionId === NIL_UUID && message.runtimeId === NIL_UUID &&
          (message.event.payload as { accessRevoked?: unknown } | null)?.accessRevoked === true) {
        revokeComputerAccess(this);
        return;
      }
      // Terminal streams are opt-in and resume via attachTerminal. Their
      // envelope sequence is not a chat cursor (even on older daemons).
      // Never retain unattended PTY data or hydrate a terminal as a task.
      if (message.event.kind.startsWith("terminal") ||
          (message.event.kind === "computerUseUpdated" && message.sequence === 0)) {
        const listeners = this.subscriptions.get(key);
        if (listeners) for (const listener of listeners.keys()) listener(message);
        return;
      }
      const previous = this.sequences.get(key);
      if (
        previous?.epoch === message.epoch &&
        message.sequence <= previous.sequence
      ) {
        return;
      }
      if (this.onRecoveredSession && previous?.epoch === message.epoch &&
          message.sequence > previous.sequence + 1 && !this.awaitingSnapshot.has(message.sessionId))
        this.invalidateSessions([message.sessionId]);
      if (message.event.kind === "turnStarted") this.activeTurns.add(key);
      if (message.event.kind === "turnFinished" || message.event.kind === "processExited")
        this.activeTurns.delete(key);
      this.sequences.set(key, {
        epoch: message.epoch,
        sequence: message.sequence,
      });
      const listeners = this.subscriptions.get(key);
      if (listeners?.size && !this.awaitingSnapshot.has(message.sessionId)) {
        for (const listener of listeners.keys()) listener(message);
      } else {
        const buffered = this.pendingEvents.get(key) ?? [];
        buffered.push(message);
        if (buffered.length > MAX_BUFFERED_EVENTS_PER_RUNTIME) {
          this.report?.("replay.buffer_overflow");
          this.invalidateSessions([message.sessionId]);
          return;
        }
        this.pendingEvents.set(key, buffered);
      }
      if (message.event.kind === "processExited" && !this.awaitingSnapshot.has(message.sessionId)) {
        this.pendingEvents.delete(key);
        this.sequences.delete(key);
      }
      return;
    }
    if (message.type === "taskStateChanged") {
      for (const listener of this.taskStateListeners) {
        listener(message.revision, message.sessionIds);
      }
      return;
    }
    if (message.type === "settingsChanged") {
      for (const listener of this.settingsListeners) listener(message.revision);
      return;
    }
    if (message.type === "providerConfigChanged") {
      for (const listener of this.providerConfigListeners) listener(message.provider);
      return;
    }
    if (message.type === "composerDraftsChanged") {
      for (const listener of this.composerDraftsListeners) listener(message.revision);
      return;
    }
    if (message.type === "quotaUpdated") {
      for (const listener of this.quotaListeners) listener(message.provider);
      return;
    }
    if (message.type === "shuttingDown") {
      this.socket?.close(1000, "daemon shutting down");
    }
  }

  /** Fragments expire with the pending request on timeout or disconnect. */
  private receiveChunk(message: Extract<ServerMessage, { type: "responseChunk" }>): void {
    const { requestId, index, data, last } = message;
    const pending = this.pending.get(requestId);
    if (!pending) return;
    const invalid = () => {
      this.report?.("connection.invalid_response", requestId);
      this.pending.delete(requestId);
      clearTimeout(pending.timeout);
      pending.reject(new LauncherRpcError("Invalid launcher-daemon response chunks"));
    };
    const chunks = pending.chunks ??= { parts: [], bytes: 0 };
    if (index !== chunks.parts.length || index >= 1024 || typeof last !== "boolean" ||
        typeof data !== "string" || !data.length || data.length > MAX_CHUNK_BYTES) return invalid();
    const bytes = new TextEncoder().encode(data).length;
    if (bytes > MAX_CHUNK_BYTES || chunks.bytes + bytes > MAX_RESPONSE_BYTES) return invalid();
    let total = bytes;
    for (const entry of this.pending.values()) total += entry.chunks?.bytes ?? 0;
    if (total > MAX_RESPONSE_BYTES * 2) return invalid();
    chunks.parts.push(data);
    chunks.bytes += bytes;
    if (!last) return;
    try {
      const response = JSON.parse(chunks.parts.join(""));
      if (response?.type !== "response" || response.requestId !== requestId ||
          !(response.outcome?.status === "ok" && response.outcome.payload?.type ||
            response.outcome?.status === "error" && typeof response.outcome.error?.message === "string"))
        return invalid();
      delete pending.chunks;
      this.handleMessage(response);
    } catch {
      invalid();
    }
  }

  /** Drops the socket and settles its requests before telling listeners, so a
   * listener that reconnects on the spot works against a consistent client. */
  private markDisconnected(error: Error): void {
    this.socket = undefined;
    this.info = null;
    this.epoch = null;
    this.closeTransfers(error);
    const pending = [...this.pending.values()];
    this.pending.clear();
    for (const request of pending) {
      clearTimeout(request.timeout);
      request.reject(error);
    }
    this.setConnectionState("disconnected");
  }

  private setConnectionState(state: LauncherConnectionState): void {
    if (this.state === state) return;
    this.state = state;
    for (const listener of this.connectionStateListeners) listener(state);
  }
}

function daemonInfo(hello: Extract<ServerMessage, { type: "hello" }>): DaemonInfo {
  const { installationKind: kind } = hello;
  const text = (value: unknown) => typeof value === "string" && value.trim() ? value : null;
  // Copy only the public fields. In particular, never retain rememberedSession
  // or interpret a legacy daemonVersion (the library version) as a release.
  return {
    protocolVersion: hello.protocolVersion,
    ...("instanceId" in hello && typeof hello.instanceId === "string" ? {instanceId: hello.instanceId} : {}),
    ...("storeId" in hello && typeof hello.storeId === "string" && hello.storeId.trim() ? {storeId: hello.storeId} : {}),
    daemonVersion: hello.daemonVersion,
    releaseVersion: text(hello.releaseVersion),
    buildId: text(hello.buildId),
    epoch: text(hello.epoch),
    installationKind: kind === "desktopBundled" || kind === "standalone" || kind === "managed"
      ? kind : kind == null ? null : "unknown",
    capabilities: Array.isArray(hello.capabilities)
      ? hello.capabilities.filter((capability) => typeof capability === "string")
      : [],
  };
}

export function daemonUrl(address: string, webLogin?: WebLogin): string {
  const url = serviceEndpoint(address);
  url.pathname = webLogin ? "/web/v1" : "/v1";
  url.search = webLogin && webLogin !== "password" ? webLogin : "";
  url.hash = "";
  return url.toString();
}

function subscriptionKey(sessionId: string, runtimeId: string): string {
  return `${sessionId}:${runtimeId}`;
}

/** The daemon rejects an unsupported protocol before it can say hello, so a
 * version mismatch arrives as a rejection rather than a mismatched hello. */
function rejectionError(message: string): LauncherConnectionError {
  if (message === "instance mismatch")
    return new LauncherConnectionError("handshake", "The remote service identity has changed");
  if (message === "store mismatch")
    return new LauncherConnectionError("handshake", "The remote store identity has changed");
  if (message === "maintenance in progress")
    return new LauncherConnectionError("unreachable", "Service update in progress");
  const kind = /^protocol \d+ is unsupported/.test(message) ? "protocol" : "rejected";
  return new LauncherConnectionError(kind, `daemon rejected connection: ${message}`);
}

function asError(error: unknown): Error {
  return error instanceof Error ? error : new Error(String(error));
}
