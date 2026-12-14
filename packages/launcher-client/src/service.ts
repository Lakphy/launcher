import type { WebSocketLike } from "./client";

export interface ServiceStatus {
  instanceId: string | null;
  runningVersion: string | null;
  serverCliVersion?: string | null;
  managerVersion?: string | null;
  managerBuildId?: string | null;
  serverCliBuildId?: string | null;
  lastHealthy?: { runningVersion: string; buildId: string; checkedAt: number } | null;
  buildId?: string | null;
  epoch?: string | null;
  daemonVersion?: string | null;
  managementProtocol?: number | null;
  capabilities?: string[];
  update?: ServiceUpdate | null;
}

export interface ServiceUpdate {
  latestEligible?: string | null;
  operationId?: string;
  requestId?: string;
  mode?: "now" | "whenIdle";
  state?: string;
  error?: string;
  checkedAt?: number | string;
  targetVersion?: string;
  planId?: string;
  targetDigest?: string;
  expectedBuildId?: string;
  expiresAt?: number;
  canApplyNow?: boolean;
  canSchedule?: boolean;
  updateAvailable?: boolean;
  canCancel?: boolean;
  terminal?: boolean;
  blockers?: { kind: string; count?: number }[];
}

export interface ServiceSnapshot {
  status?: ServiceStatus;
  update?: ServiceUpdate;
  error?: string;
  busy: boolean;
  paused: boolean;
  lastSeenAt?: number;
}

type Options = {
  address: string;
  token: () => string;
  socket: (url: string) => WebSocketLike;
  uuid: () => string;
  pause: () => void;
  idle: () => boolean;
  settled: () => boolean;
  legacy: () => ServiceStatus | undefined;
  expected?: string;
  onPin?: (id: string) => void;
};

const terminal = new Set(["succeeded", "cancelled", "failed", "rolledBack", "needsRecovery"]);

export function loopbackHost(host: string): boolean {
  return host === "localhost" || host === "[::1]" || host === "::1" || /^127(?:\.\d{1,3}){3}$/.test(host);
}

/** Both channels must derive from the same authority. Bare non-local
 * addresses default to TLS and are never retried over plaintext. */
export function serviceEndpoint(address: string): URL {
  const raw = address.trim();
  const explicit = raw.includes("://");
  let url = new URL(explicit ? raw : "wss://" + raw);
  const local = loopbackHost(url.hostname);
  if (!explicit && local) url = new URL("ws://" + raw);
  if ((url.protocol !== "wss:" && !(local && url.protocol === "ws:")) ||
      !url.hostname || url.port === "0" || url.username || url.password || raw.includes("\\")) {
    throw new Error("secureAddressRequired");
  }
  return url;
}

export function serviceUrl(address: string): string {
  const url = serviceEndpoint(address);
  if (url.hash || url.search || !["/", "/v1", "/web/v1"].includes(url.pathname))
    throw new Error("invalidAddress");
  url.pathname = "/manage/v1";
  return url.toString();
}

export function activeUpdate(update?: ServiceUpdate): boolean {
  return Boolean((update?.operationId || (update?.requestId && update.state === "unknown")) &&
    update?.state && !update.terminal && !terminal.has(update.state));
}

/** One instance per profile. A management socket carries exactly one query.
 * Never put credentials in URLs, returned state, or server-supplied errors. */
export class ServiceController {
  private pin?: string;
  private epoch = 0;
  private guards = new Set<() => boolean>();
  private timer?: ReturnType<typeof setTimeout>;
  private cancels = new Set<() => void>();
  private listeners = new Set<() => void>();
  private value: ServiceSnapshot = { busy: false, paused: false };
  private readonly options: Options;
  private retry = 0;
  private disposed = false;
  private statusGeneration = 0;

  constructor(options: Options) {
    this.options = options;
    this.pin = options.expected;
  }

  /** Check debounced UI work as well as requests already on the socket. */
  registerSaveGuard(ready: () => boolean) {
    this.guards.add(ready);
    return () => { this.guards.delete(ready); };
  }

  snapshot = (): ServiceSnapshot => this.value;
  subscribe = (listener: () => void) => {
    this.listeners.add(listener);
    return () => { this.listeners.delete(listener); };
  };

  private change(patch: Partial<ServiceSnapshot>) {
    if (this.disposed) return;
    this.value = { ...this.value, ...patch };
    for (const listener of this.listeners) listener();
  }

  dispose() {
    this.disposed = true;
    this.epoch++;
    clearTimeout(this.timer);
    for (const cancel of this.cancels) cancel();
    this.guards.clear();
    this.listeners.clear();
    this.value = { busy: false, paused: false };
  }

  private async query(type: string, body: Record<string, unknown> = {}): Promise<Record<string, unknown>> {
    if (this.disposed) throw new Error("aborted");
    const socket = this.options.socket(serviceUrl(this.options.address));
    const epoch = this.epoch;
    return new Promise((resolve, reject) => {
      let finished = false;
      const end = (error?: string, result?: Record<string, unknown>) => {
        if (finished) return;
        finished = true;
        clearTimeout(timer);
        this.cancels.delete(cancel);
        try { socket.close(); } catch { /* already closed */ }
        if (error === "instanceMismatch" || error === "authenticationFailed")
          this.change({ status: undefined, update: undefined, error });
        if (error || !result) reject(new Error(error ?? "invalidResponse"));
        else resolve(result);
      };
      const cancel = () => end("aborted");
      this.cancels.add(cancel);
      const timer = setTimeout(() => end("timeout"), 30_000);
      socket.addEventListener("open", () => {
        if (epoch !== this.epoch || finished) return end("aborted");
        try {
          socket.send(JSON.stringify({
            ...body, type, managementProtocol: 1, token: this.options.token(), instanceId: this.pin,
          }));
        } catch { end("connectionFailed"); }
      });
      socket.addEventListener("message", ({ data }) => {
        if (epoch !== this.epoch || finished) return end("aborted");
        try {
          const message = JSON.parse(String(data));
          if (["authenticationFailed", "incompatible", "instanceMismatch"].includes(message.type)) {
            return end(message.type);
          }
          const result = message.result;
          // Under overload the gateway cannot authenticate the request or
          // publish an identity. Treat this envelope solely as a retry signal.
          if (message.type === "result" && result?.error?.code === "busy" && !result.instanceId)
            return end("serviceBusy");
          if (message.type !== (type === "getStatus" ? "status" : "result")
              || !result || typeof result !== "object") return end("invalidResponse");
          if (type !== "getStatus" && result.instanceId !== this.pin) return end("instanceMismatch");
          if (result.error && typeof result.error === "object") {
            const code = result.error.code;
            return end(typeof code === "string" && /^[a-zA-Z_]{1,48}$/.test(code) ? code : "updateFailed");
          }
          if (result.update?.instanceId && result.update.instanceId !== result.instanceId)
            return end("instanceMismatch");
          if (type === "getStatus") {
            if (result.managementProtocol !== 1 || typeof result.instanceId !== "string" || !result.instanceId)
              return end("incompatible");
            if (this.pin && this.pin !== result.instanceId) return end("instanceMismatch");
            if (!this.pin) this.options.onPin?.(result.instanceId);
            this.pin = result.instanceId;
          }
          if (body.operationId && result.operationId !== body.operationId) return end("operationMismatch");
          if (type === "applyUpdate" || type === "getUpdate" && body.requestId) {
            // Older managers may coalesce requests and return the ID of the
            // first requester. Only accept an alias for the exact same update.
            const expected = type === "applyUpdate" ? body : this.value.update;
            const alias = result.requestId && result.requestId !== body.requestId;
            for (const key of ["targetDigest", "targetVersion", "expectedBuildId", "mode"] as const) {
              if (alias && !result[key] || result[key] && result[key] !== expected?.[key])
                return end("operationMismatch");
            }
          }
          end(undefined, result);
        } catch { end("invalidResponse"); }
      });
      socket.addEventListener("error", () => end("connectionFailed"));
      socket.addEventListener("close", () => end("connectionFailed"));
    });
  }

  get address(): string { return this.options.address; }
  get pinned(): boolean { return Boolean(this.pin); }
  get expectedInstanceId(): string | undefined { return this.pin; }

  acceptIdentity(id: string): boolean {
    if (!id || this.disposed || this.pin && id !== this.pin) {
      this.change({ status: undefined, update: undefined, error: "instanceMismatch" });
      return false;
    }
    if (!this.pin) this.options.onPin?.(id);
    this.pin = id;
    return true;
  }

  /** Never send a business hello to a replacement for a known managed host. */
  async verifyIdentity() {
    if (!this.pin) return;
    const generation = ++this.statusGeneration;
    const status = await this.query("getStatus") as unknown as ServiceStatus;
    if (generation === this.statusGeneration) {
      const plan = this.value.update;
      if (plan?.latestEligible && status.buildId && plan.expectedBuildId !== status.buildId)
        this.change({ update: undefined });
      this.change({ status, lastSeenAt: Date.now() });
    }
    return status;
  }

  private async run(action: () => Promise<void>) {
    if (this.disposed || this.value.busy) return;
    clearTimeout(this.timer);
    const epoch = this.epoch;
    this.change({ busy: true, error: undefined });
    try {
      await action();
      if (epoch === this.epoch) this.change({ lastSeenAt: Date.now() });
    }
    catch (error) {
      if (epoch !== this.epoch) return;
      const message = error instanceof Error ? error.message : "";
      if (["unknownOperation", "instanceMismatch", "authenticationFailed", "operationMismatch",
        "stalePlan", "updateConflict", "targetChanged", "incompatible"].includes(message)) this.change({ update: undefined });
      this.change({ error: /^[a-zA-Z_]{1,48}$/.test(message) ? message : "connectionFailed" });
    } finally {
      if (epoch === this.epoch) {
        const active = activeUpdate(this.value.update);
        const transient = this.value.error === "connectionFailed" || this.value.error === "timeout" ||
          this.value.error === "serviceBusy";
        this.retry = transient ? Math.min(this.retry + 1, 5) : 0;
        this.change({ busy: false, paused: active && (!this.value.error || transient && this.retry < 4) && this.value.paused });
        if (active && (!this.value.error || transient)) {
          const delay = Math.min(30_000, 3000 * 2 ** this.retry);
          this.timer = setTimeout(() => void this.progress(), delay);
        }
      }
    }
  }

  refresh = () => this.run(async () => {
    const generation = ++this.statusGeneration;
    const fallback = this.options.legacy();
    if (fallback && !this.pin) this.change({ status: fallback });
    if (!activeUpdate(this.value.update)) this.change({ update: undefined });
    const status = await this.query("getStatus") as unknown as ServiceStatus;
    if (generation === this.statusGeneration) this.change({ status });
    const update = activeUpdate(this.value.update) ? await this.readOperation()
      : status.update ?? await this.query("getUpdate") as ServiceUpdate;
    this.change({ update });
  });

  check = () => this.run(async () => {
    if (!this.pin) throw new Error("notManaged");
    if (activeUpdate(this.value.update)) return;
    this.change({ update: undefined });
    const plan = await this.query("checkUpdate") as ServiceUpdate & {update?: ServiceUpdate};
    this.change({ update: activeUpdate(plan.update) ? plan.update : plan });
  });

  apply = (mode: "now" | "whenIdle", confirmedPlan = this.value.update) => this.run(async () => {
    const plan = this.value.update;
    if (plan !== confirmedPlan || !this.pin || !plan?.planId || !plan.latestEligible || !plan.targetDigest ||
        !plan.expectedBuildId || (plan.expiresAt != null && plan.expiresAt * 1000 <= Date.now()) ||
        (mode === "whenIdle" ? !plan.canSchedule :
          !plan.canApplyNow)) throw new Error("checkRequired");
    if (!this.options.settled() || [...this.guards].some((ready) => !ready()))
      throw new Error("clientBusy");
    if (mode === "now") {
      if (!this.options.idle()) throw new Error("clientBusy");
      this.change({ paused: true });
      this.options.pause();
      const epoch = this.epoch;
      await new Promise((resolve) => setTimeout(resolve, 200));
      if (epoch !== this.epoch) return;
    }
    const requestId = this.options.uuid();
    const action = { requestId, planId: plan.planId, targetVersion: plan.latestEligible,
      targetDigest: plan.targetDigest, expectedBuildId: plan.expectedBuildId, mode };
    try {
      this.change({ update: await this.query("applyUpdate", action) as ServiceUpdate });
    } catch (error) {
      if (error instanceof Error && ["connectionFailed", "timeout"].includes(error.message)) {
        // Resolve an ambiguous submission by its original id. Never resubmit it.
        this.change({ update: { state: "unknown", requestId, targetVersion: plan.latestEligible,
          expectedBuildId: plan.expectedBuildId, targetDigest: plan.targetDigest, mode, canCancel: false } });
        this.change({ update: await this.query("getUpdate", { requestId }) as ServiceUpdate });
      } else throw error;
    }
  });

  private async readOperation() {
    const previous = this.value.update;
    const selector = previous?.operationId ? { operationId: previous.operationId }
      : { requestId: previous?.requestId };
    return await this.query("getUpdate", selector) as ServiceUpdate;
  }

  progress = () => this.run(async () => {
    const update = await this.readOperation();
    this.change({ update });
  });

  cancel = (expected = this.value.update?.operationId) => this.run(async () => {
    const operationId = this.value.update?.operationId;
    if (!this.pin || !operationId || operationId !== expected || !activeUpdate(this.value.update) || this.value.update?.canCancel === false)
      throw new Error("noUpdate");
    try {
      this.change({ update: await this.query("cancelUpdate", { operationId, requestId: this.options.uuid() }) as ServiceUpdate });
    } catch (error) {
      if (error instanceof Error && ["connectionFailed", "timeout", "tooLate"].includes(error.message))
        this.change({update: await this.readOperation()});
      else throw error;
    }
  });
}
