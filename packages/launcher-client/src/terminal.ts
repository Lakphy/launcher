import type { LauncherClient } from "./client";
import type { Command, TerminalInfo, WireDriverEvent } from "./generated";

export type TerminalTarget = Pick<TerminalInfo, "terminalId" | "runtimeId" | "cwd"> & {
  /** A listed shell must never fall back to creating a new process. */
  existing?: boolean;
};

export interface TerminalStatus {
  phase: "connecting" | "replaying" | "ready" | "disconnected" | "exited" | "error";
  resumable: boolean;
  writable: boolean;
  keepAlive: boolean;
  gap: boolean;
  error?: string;
}

export interface TerminalDisplay {
  /** Output is base64. Resolve once the emulator has accepted the bytes. */
  output(data: string): void | Promise<void>;
  reset(): void | Promise<void>;
  changed(status: TerminalStatus): void;
}

export function supportsTerminalSessions(client: LauncherClient): boolean {
  return client.daemonInfo?.capabilities.includes("terminalV2") === true;
}

export async function listTerminals(client: LauncherClient, cwd: string): Promise<TerminalInfo[]> {
  if (!supportsTerminalSessions(client)) {
    if (client.daemonInfo?.capabilities.includes("hostWorkspace"))
      throw new Error("This daemon does not support terminals");
    return [];
  }
  const result = await client.request({ type: "listTerminals", cwd });
  if (result.type !== "terminalList") throw new Error("Invalid terminal list");
  return result.terminals;
}

// Bound the backlog when a native view can't accept bytes as quickly as
// they arrive. Stop this subscription rather than silently skipping output.
const MAX_PENDING_CHARS = 16 * 1024 * 1024;
const MAX_PENDING_EVENTS = 8192;
const MAX_INPUT_CHARS = 4 * Math.ceil(4 * 1024 * 1024 / 3);
const INPUT_CHUNK_CHARS = 64 * 1024; // Split base64 only between complete quartets.
const MAX_INPUT_ACTIONS = 512;
type InputAction = Extract<Command, { type: "writeTerminal" | "resizeTerminal" }>;

/** One display attached to one daemon-owned shell. Socket reconnection
 * preserves the emulator and its cursor. A new display starts at zero. */
export class TerminalSession {
  private status: TerminalStatus = {
    phase: "connecting", writable: false, resumable: false, keepAlive: false, gap: false,
  };
  private size = { cols: 80, rows: 24 };
  private client!: LauncherClient;
  private active = false;
  private attempted = false;
  private bound = false;
  private epoch?: string | null;
  private claimIfFree = true;
  private cursor = 0;
  private expectFirstAfterGap = false;
  private generation = 0;
  private unsubscribe?: () => void;
  private pending = Promise.resolve();
  private pendingChars = 0;
  private pendingEvents = 0;
  private input: InputAction[] = [];
  private inputChars = 0;

  constructor(
    private readonly target: TerminalTarget,
    private readonly display: TerminalDisplay,
  ) {}

  /** A detached v2 shell can be found again via listTerminals. Legacy
   * daemons only support close and have no attachment protocol. */
  start(client: LauncherClient): () => void {
    if (this.active) throw new Error("Terminal display is already attached");
    this.active = true;
    this.client = client;
    const stop = this.client.subscribeConnectionState((connection) => {
      if (this.status.phase === "exited") return;
      if (connection === "connected") {
        this.attach(false);
      } else {
        this.bound = false;
        this.unlisten();
        this.update({ phase: "disconnected", writable: false });
      }
    });
    let disposed = false;
    return () => {
      if (disposed) return;
      disposed = true;
      this.active = false;
      stop();
      this.release();
    };
  }

  private unlisten() {
    ++this.generation;
    this.discardInput();
    this.unsubscribe?.();
    this.unsubscribe = undefined;
  }

  private release() {
    // Takeover replaces the local listener before sending attach. The prior
    // remote attachment still needs releasing if the display closes then.
    const attached = this.bound;
    this.bound = false;
    this.unlisten();
    if (attached && this.client.connected && this.status.phase !== "exited") {
      const type = this.status.resumable ? "detachTerminal" : "closeTerminal";
      void this.client.notify({ type }, this.target.terminalId, this.runtimeId).catch(() => {});
    }
  }

  private get runtimeId() {
    return this.status.resumable ? this.target.runtimeId : this.target.terminalId;
  }

  private update(patch: Partial<TerminalStatus>) {
    this.status = { ...this.status, ...patch };
    this.display.changed(this.status);
  }

  private fail(error: unknown) {
    this.release();
    this.update({ phase: "error", writable: false, error: error instanceof Error ? error.message : String(error) });
  }

  private attach(takeControl: boolean) {
    this.unlisten();
    const generation = this.generation;
    const resumable = supportsTerminalSessions(this.client);
    if (!resumable && this.client.daemonInfo?.capabilities.includes("hostWorkspace")) {
      this.fail(new Error("This daemon does not support terminals"));
      return;
    }
    // A restarted daemon cannot own this process. Never recreate a shell
    // just because a socket became available again or a capability changed.
    if ((this.attempted && (this.epoch !== this.client.serverEpoch || !this.status.resumable)) ||
        (!resumable && (this.attempted || this.target.existing))) {
      this.update({ phase: "exited", writable: false });
      return;
    }

    this.update({ phase: "connecting", resumable, writable: false, error: undefined });
    // A native write may still be in flight when the connection drops.
    // Wait for its result before choosing the replay cursor. This also keeps
    // a transient React mount from opening and immediately closing a shell.
    void this.pending.then(async () => {
      if (generation !== this.generation) return;
      const { terminalId, cwd } = this.target;
      const resume = this.attempted || this.target.existing;
      this.attempted = true;
      this.epoch = this.client.serverEpoch;
      this.bound = true;
      this.unsubscribe = this.client.subscribe(terminalId, this.runtimeId, ({ event }) => {
        this.enqueue(event, generation);
      });
      const command: Command = resume
        ? { type: "attachTerminal", afterSequence: this.cursor, takeControl, claimIfFree: this.claimIfFree }
        : { type: resumable ? "createTerminal" : "openTerminal", cwd, ...this.size };
      const reply = await this.client.request(command, terminalId, this.runtimeId);
      if (generation !== this.generation) return;
      if (reply.type !== "ack") throw new Error("Invalid terminal response");
      if (command.type === "openTerminal") {
        this.update({ phase: "ready", writable: true });
        if (command.cols !== this.size.cols || command.rows !== this.size.rows) this.syncSize();
      }
    }).catch((error) => {
      if (generation === this.generation) this.fail(error);
    });
  }

  private enqueue(event: WireDriverEvent, generation: number) {
    const { payload } = event;
    const chars = typeof payload === "string" ? payload.length :
      payload && typeof payload === "object" && "data" in payload && typeof payload.data === "string"
        ? payload.data.length : 0;
    if (this.pendingChars + chars > MAX_PENDING_CHARS || this.pendingEvents >= MAX_PENDING_EVENTS) {
      this.fail(new Error("Terminal display fell behind. Reconnect to resume."));
      return;
    }
    this.pendingChars += chars;
    this.pendingEvents++;
    this.pending = this.pending.then(async () => {
      try {
        if (generation === this.generation) await this.receive(event);
      } catch (error) {
        if (generation === this.generation) this.fail(error);
      } finally {
        this.pendingChars -= chars;
        this.pendingEvents--;
      }
    });
  }

  private async receive({ kind, payload }: WireDriverEvent) {
    const data = payload && typeof payload === "object" && !Array.isArray(payload) ? payload : {};
    if (kind === "terminalExited") {
      // Explicit close already removed the shell and all its subscriptions.
      // A naturally exited shell still has a replayable entry to detach from.
      if (data.closed === true) this.bound = false;
      this.release();
      this.update({ phase: "exited", writable: false });
      return;
    }
    if (kind === "terminalError") {
      throw new Error(typeof payload === "string" ? payload :
        typeof data.message === "string" ? data.message : "Terminal transport failed");
    }
    if (!this.status.resumable) {
      if (kind === "terminalOutput") {
        const bytes = typeof payload === "string" ? payload : data.data;
        if (typeof bytes === "string") await this.display.output(bytes);
      }
      return;
    }
    if (kind === "terminalLagged") {
      // The daemon dropped only this stream. Keep the shared socket and
      // continue from the last write that actually reached the emulator.
      this.bound = false;
      this.attach(false);
      return;
    }
    // Old live frames may have been in transit when takeover was requested.
    // Only the new attachment's preamble can start advancing its cursor.
    if (kind === "terminalAttached") {
      this.claimIfFree = data.writable === true;
      this.expectFirstAfterGap = data.gap === true;
      this.update({
        phase: "replaying", keepAlive: data.keepAlive === true,
        gap: this.status.gap || this.expectFirstAfterGap, writable: false,
      });
      if (this.expectFirstAfterGap) {
        this.cursor = 0;
        await this.display.reset();
      }
      return;
    }
    if (this.status.phase === "connecting") return;
    if (kind === "terminalControl") {
      const gained = !this.status.writable && data.writable === true;
      this.claimIfFree = data.writable === true;
      if (!this.claimIfFree) this.discardInput();
      this.update({ writable: this.status.phase === "ready" && this.claimIfFree, keepAlive: data.keepAlive === true });
      if (gained) this.syncSize();
      return;
    }
    if (kind !== "terminalOutput" && kind !== "terminalReady") return;
    const sequence = data.sequence;
    if (typeof sequence !== "number" || !Number.isSafeInteger(sequence) || sequence < 0)
      throw new Error("Invalid terminal output cursor");
    if (kind === "terminalReady") {
      if (sequence !== this.cursor && !this.expectFirstAfterGap)
        throw new Error("Terminal replay is incomplete");
      this.cursor = sequence;
      this.expectFirstAfterGap = false;
      this.update({ phase: "ready", writable: this.claimIfFree });
      this.syncSize();
      return;
    }
    if (sequence <= this.cursor) return;
    // A replay batch may combine many PTY reads. Check both ends of
    // its range and advance only after the whole batch reaches the view.
    const first = data.firstSequence ?? sequence;
    if (typeof first !== "number" || !Number.isSafeInteger(first) || first < 1 ||
        first > sequence || (!data.replay && first !== sequence) ||
        (first !== this.cursor + 1 && !this.expectFirstAfterGap) ||
        data.replay !== (this.status.phase === "replaying") || typeof data.data !== "string")
      throw new Error("Missing terminal output. Reconnect to resume.");
    // A replay batch containing only suppressed VT queries can be empty.
    if (data.data) await this.display.output(data.data);
    this.cursor = sequence;
    this.expectFirstAfterGap = false;
  }

  private get canWrite() {
    return !!this.unsubscribe && this.client.connected && this.status.phase === "ready" && this.status.writable;
  }

  write(data: string) {
    if (!data || !this.canWrite) return;
    if (this.inputChars + data.length > MAX_INPUT_CHARS ||
        this.input.length + Math.ceil(data.length / INPUT_CHUNK_CHARS) > MAX_INPUT_ACTIONS) {
      this.fail(new Error("Terminal input queue full. Check the command line before continuing."));
      return;
    }
    const idle = !this.input.length;
    this.inputChars += data.length;
    for (let i = 0; i < data.length; i += INPUT_CHUNK_CHARS)
      this.input.push({ type: "writeTerminal", data: data.slice(i, i + INPUT_CHUNK_CHARS) });
    if (idle) void this.drainInput(this.input);
  }

  private discardInput() {
    this.input.length = 0;
    this.input = [];
    this.inputChars = 0;
  }

  // Keep output flowing while waiting for one input ACK. A failed command
  // may have reached the PTY in part. Never send its queued suffix or Enter
  // after an error, writer handoff or socket replacement.
  private async drainInput(queue: InputAction[]) {
    try {
      while (queue === this.input && queue.length && this.canWrite) {
        const action = queue[0]!;
        if (action.type === "resizeTerminal") {
          this.send(action);
        } else {
          const reply = await this.client.request(action, this.target.terminalId, this.runtimeId);
          if (queue !== this.input) return;
          if (reply.type !== "ack") throw new Error("Invalid terminal input acknowledgement");
          this.inputChars -= action.data.length;
        }
        queue.shift();
      }
    } catch (error) {
      if (queue === this.input) this.fail(error);
    }
  }

  resize(cols: number, rows: number) {
    if (!Number.isFinite(cols) || !Number.isFinite(rows) || cols <= 0 || rows <= 0) return;
    const clamp = (n: number) => Math.max(1, Math.min(65535, Math.round(n)));
    this.size = { cols: clamp(cols), rows: clamp(rows) };
    this.syncSize();
  }

  private syncSize() {
    if (!this.canWrite) return;
    const action = { type: "resizeTerminal" as const, ...this.size };
    if (!this.input.length) this.send(action);
    else if (this.input.at(-1)?.type === "resizeTerminal") this.input[this.input.length - 1] = action;
    else this.input.push(action);
  }

  private send(command: Command) {
    const generation = this.generation;
    void this.client.notify(command, this.target.terminalId, this.runtimeId).catch((error) => {
      if (generation === this.generation) this.fail(error);
    });
  }

  takeControl() {
    if (this.active && this.status.phase === "ready" && !this.status.writable) this.attach(true);
  }

  retry() {
    if (this.active && this.status.phase === "error" && this.status.resumable && this.client.connected) this.attach(false);
  }

  async setKeepAlive(keepAlive: boolean) {
    if (!this.canWrite || !this.status.resumable) return;
    await this.client.request({ type: "setTerminalKeepAlive", keepAlive }, this.target.terminalId, this.runtimeId);
  }

  async terminate() {
    if (!this.canWrite) return;
    await this.client.request({ type: "closeTerminal" }, this.target.terminalId, this.runtimeId);
  }
}
