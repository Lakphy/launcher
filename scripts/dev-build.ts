// A change may touch both Cargo graphs, one graph, or just bundled resources.
// Unknown inputs stay conservative. The first build always runs both graphs.
export type BinaryTarget = "desktop" | "daemon";
type Change = BinaryTarget | "bundle" | "all";

export function targetForChange(path: string): Change {
  path = path.replaceAll("\\", "/");
  if (
    /^crates\/launcher-(daemon|core|manager)(\/|$)/.test(path) ||
    path.startsWith("db/migrations/")
  ) {
    return "daemon";
  }
  if (
    path.startsWith("src/") ||
    path.startsWith("assets/") ||
    path.startsWith("patches/usvg/") ||
    path.startsWith("crates/launcher-computer-use/") ||
    path === "build.rs" ||
    path === "scripts/ghostty-apple.sh" ||
    path === "scripts/build-ghostty.sh"
  ) {
    return "desktop";
  }
  if (
    path.startsWith("apps/web/") ||
    path.startsWith("packages/launcher-client/src/") ||
    path === "apps/mobile/package.json" ||
    /^packages\/[^/]+\/package\.json$/.test(path) ||
    path === "package.json" ||
    path === "bun.lock" ||
    path === "bunfig.toml" ||
    path === "scripts/bundle-web.ts" ||
    path === "scripts/bundle.sh" ||
    path.startsWith("resources/computer-use/") ||
    (path.startsWith("resources/terminal/") && !path.endsWith(".swift")) ||
    (path.startsWith("resources/") && path.endsWith(".icns")) ||
    (path.startsWith("patches/") && path.endsWith(".patch"))
  ) {
    return "bundle";
  }
  // The app embeds Info.plist, the Linux icon and the Windows resources.
  // Its build script also compiles the macOS terminal adapters.
  if (path.startsWith("resources/")) {
    return "desktop";
  }
  return "all";
}

const clock = {
  now: () => performance.now(),
  after(delay: number, task: () => Promise<void>) {
    const timer = setTimeout(() => void task(), delay);
    timer.unref();
    return () => clearTimeout(timer);
  },
};

// Never await maintenance from the build queue. A new save cancels the timer,
// but an active pruner must finish its filesystem operations under its own locks.
export class DevCacheCheck {
  private cancelTimer?: () => void;
  private pending?: { due: number };
  private notBefore = 0;
  private running = false;

  constructor(
    private readonly check: () => Promise<number>,
    private readonly time = clock,
  ) {}

  cancel() {
    this.cancelTimer?.();
    this.cancelTimer = undefined;
    this.pending = undefined;
  }

  schedule() {
    this.cancel();
    this.pending = { due: this.time.now() + 20_000 };
    this.arm();
  }

  private arm() {
    const request = this.pending;
    if (!request || this.running) return;
    const due = Math.max(request.due, this.notBefore);
    this.cancelTimer = this.time.after(Math.max(0, due - this.time.now()), async () => {
      this.cancelTimer = undefined;
      this.running = true;
      let code;
      try {
        code = await this.check();
      } catch (error) {
        console.warn("[launcher-dev] Could not check build cache.", error);
      }
      this.running = false;
      if (code === 75) {
        // Cargo was busy. Retry only if the build is still current.
        this.notBefore = this.time.now() + 60_000;
      } else {
        if (code === 0) this.notBefore = this.time.now() + 10 * 60_000;
        // A successful build during the scan needs its own check after cooldown.
        if (this.pending === request) this.pending = undefined;
      }
      this.arm();
    });
  }
}

type BuildActions = {
  cache?: DevCacheCheck;
  valid(target: BinaryTarget): boolean;
  compile(target: BinaryTarget): Promise<boolean>;
  bundle(): Promise<boolean>;
  invalidateBundle(): void;
  relaunch(): Promise<void>;
};

export class DevBuildQueue {
  private dirty = new Set<BinaryTarget>(["daemon", "desktop"]);
  private appRequested = true;
  private revision = 0;
  private requestedAt = performance.now();
  private ready = false;
  private running = false;
  stopped = false;

  constructor(private readonly actions: BuildActions) {}

  // Mark stale immediately. Only starting the next batch is debounced.
  change(target: Change): void {
    this.actions.cache?.cancel();
    this.revision++;
    this.requestedAt = performance.now();
    this.ready = false;
    if (target === "daemon" || target === "all") this.dirty.add("daemon");
    if (target === "desktop" || target === "all") this.dirty.add("desktop");
    if (target !== "daemon") {
      this.appRequested = true;
      this.actions.invalidateBundle();
    }
  }

  stop(): void {
    this.actions.cache?.cancel();
    this.stopped = true;
    this.actions.invalidateBundle();
  }

  get stale(): boolean {
    return this.stopped || this.appRequested;
  }

  private async ensure(target: BinaryTarget): Promise<boolean> {
    // Clear before awaiting Cargo so edits during compilation remain dirty.
    try {
      if (!this.dirty.delete(target) && this.actions.valid(target)) return true;
      if (await this.actions.compile(target)) return true;
    } catch (error) {
      console.error(`[launcher-dev] Failed to build ${target}.`, error);
    }
    this.dirty.add(target);
    return false;
  }

  private async build(app: boolean): Promise<boolean> {
    this.appRequested = false;
    if (!(await this.ensure("daemon"))) return false;
    if (!app) {
      if (!this.stopped && !this.dirty.has("daemon")) {
        console.log(
          "[launcher-dev] Daemon rebuilt; Launcher will swap the process without relaunching.",
        );
      }
      return true;
    }
    if (!this.stale && !(await this.ensure("desktop"))) return false;
    if (!this.stale && !(await this.actions.bundle())) return false;
    if (!this.stale) {
      await this.actions.relaunch();
    }
    return true;
  }

  // The initial build and subsequent saves share a single consumer. A timer
  // firing during an await leaves a ready batch for that same consumer.
  async drain(): Promise<boolean> {
    this.ready = true;
    if (this.running) return true;
    this.running = true;
    try {
      let ok = true;
      while (this.ready && !this.stopped) {
        this.actions.cache?.cancel();
        this.ready = false;
        const id = this.revision;
        const start = performance.now();
        const queued = Math.round(start - this.requestedAt);
        const app = this.appRequested;
        const targets: Change[] = [...this.dirty];
        if (app) targets.push("bundle");
        ok = await this.build(app);
        // Even a daemon-only fix must unblock a failed initial app build.
        if (!ok && app) this.appRequested = true;
        const elapsed = Math.round(performance.now() - start);
        const skipped =
          this.stopped || (app ? this.appRequested : this.dirty.has("daemon"));
        const status = !ok ? "failed" : skipped ? "superseded" : "complete";
        if (ok && !skipped && id === this.revision && !this.ready)
          this.actions.cache?.schedule();
        console.log(
          `[launcher-dev] #${id} ${targets.join("+")} ${status} (queued ${queued}ms, build ${elapsed}ms)`,
        );
      }
      return ok;
    } finally {
      this.running = false;
    }
  }
}
