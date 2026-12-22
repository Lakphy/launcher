import { expect, test } from "bun:test";
import { DevBuildQueue, DevCacheCheck, targetForChange, type BinaryTarget } from "./dev-build";

function harness(cache?: DevCacheCheck) {
  const calls: string[] = [];
  const missing = new Set<BinaryTarget>();
  const during = new Map<string, () => void>();
  let fail: string | undefined;
  let packaging = false;
  const step = (name: string) => {
    calls.push(name);
    const callback = during.get(name);
    during.delete(name);
    callback?.();
    return name !== fail;
  };
  const queue = new DevBuildQueue({
    cache,
    valid: (target) => !missing.has(target),
    async compile(target) {
      return step(target);
    },
    async bundle() {
      packaging = true;
      const ok = step("bundle");
      packaging = false;
      return ok;
    },
    invalidateBundle() {
      if (packaging) calls.push("invalidate");
    },
    async relaunch() {
      step("launch");
    },
  });
  return {
    calls,
    queue,
    missing,
    during,
    failAt(name?: string) {
      fail = name;
    },
    async drain(...paths: string[]) {
      calls.length = 0;
      for (const path of paths) queue.change(targetForChange(path));
      return queue.drain();
    },
  };
}

test("routes Rust dependencies, build-script inputs and bundle-only assets", () => {
  for (const [target, paths] of Object.entries({
    all: [
      "",
      "unrecognized",
      "crates/launcher-client/src/lib.rs",
      "locales/ja.yml",
      "Cargo.lock",
    ],
    desktop: [
      "src/theme.rs",
      "assets/icons/x.svg",
      "resources/Info.plist",
      "resources/terminal/LauncherTerminal.swift",
      "scripts/ghostty-apple.sh",
      "patches/usvg/src/lib.rs",
    ],
    daemon: [
      "crates/launcher-daemon/src/main.rs",
      "crates\\launcher-core\\src\\server.rs",
      "crates/launcher-manager/Cargo.toml",
      "db/migrations/0001.sql",
    ],
    bundle: [
      "apps/web/src/main.tsx",
      "apps/web/vite.config.ts",
      "packages/launcher-client/src/client.ts",
      "resources/AppIconDev.icns",
      "resources/terminal/zh-CN.lproj/Localizable.strings",
      "resources/computer-use/CuaDriver.swift",
      "bun.lock",
    ],
  })) {
    for (const path of paths) expect<string>(targetForChange(path)).toBe(target);
  }
});

test("merges changes and skips unaffected Cargo targets", async () => {
  const { drain, calls, missing } = harness();
  await drain();
  expect(calls).toEqual(["daemon", "desktop", "bundle", "launch"]);
  await drain("apps/web/index.html");
  expect(calls).toEqual(["bundle", "launch"]);
  await drain("src/theme.rs");
  expect(calls).toEqual(["desktop", "bundle", "launch"]);
  await drain("db/migrations/example.sql");
  expect(calls).toEqual(["daemon"]);
  await drain(
    "db/migrations/example.sql",
    "apps/web/vite.config.ts",
    "src/theme.rs",
  );
  expect(calls).toEqual(["daemon", "desktop", "bundle", "launch"]);
  missing.add("desktop");
  missing.add("daemon");
  await drain("apps/web/index.html");
  expect(calls).toEqual(["daemon", "desktop", "bundle", "launch"]);
});

test("an app change during daemon compilation preserves pending desktop work", async () => {
  const { drain, calls, queue, during } = harness();
  during.set("daemon", () => queue.change("bundle"));
  await drain();
  expect(calls).toEqual(["daemon"]);
  await drain();
  expect(calls).toEqual(["desktop", "bundle", "launch"]);
});

test("desktop edits supersede in-flight work before packaging or launch", async () => {
  const { drain, calls, queue, during } = harness();
  during.set("desktop", () => queue.change("desktop"));
  await drain();
  expect(calls).toEqual(["daemon", "desktop"]);
  during.set("bundle", () => queue.change("bundle"));
  await drain();
  expect(calls).toEqual(["desktop", "bundle", "invalidate"]);
  await drain();
  expect(calls).toEqual(["bundle", "launch"]);
});

test("a timer firing during initial packaging drains daemon-only changes after launch", async () => {
  const { drain, calls, queue, during } = harness();
  during.set("bundle", () => {
    queue.change("daemon");
    void queue.drain();
  });
  await drain();
  expect(calls).toEqual(["daemon", "desktop", "bundle", "launch", "daemon"]);
});

test("a failed Rust build must succeed before a later Web-only request can publish", async () => {
  const { drain, calls, failAt } = harness();
  await drain();
  failAt("desktop");
  expect(await drain("src/theme.rs")).toBe(false);
  expect(calls).toEqual(["desktop"]);
  failAt();
  await drain("apps/web/index.html");
  expect(calls).toEqual(["desktop", "bundle", "launch"]);
  failAt("daemon");
  expect(await drain("Cargo.toml")).toBe(false);
  expect(calls).toEqual(["daemon"]);
  failAt();
  await drain("crates/launcher-core/src/lib.rs");
  expect(calls).toEqual(["daemon", "desktop", "bundle", "launch"]);
});

test("failed packaging leaves the running app alone and shutdown invalidates the retry", async () => {
  const { drain, calls, queue, during, failAt } = harness();
  await drain();
  failAt("bundle");
  expect(await drain("apps/web/index.html")).toBe(false);
  expect(calls).toEqual(["bundle"]);
  failAt();
  during.set("bundle", () => queue.stop());
  await drain("apps/web/index.html");
  expect(calls).toEqual(["bundle", "invalidate"]);
});

test("Web saves during compilation reuse the finished binary only once", async () => {
  const { drain, calls, queue, during } = harness();
  during.set("desktop", () => {
    queue.change("bundle");
    queue.change("bundle");
    void queue.drain();
  });
  await drain();
  expect(calls).toEqual(["daemon", "desktop", "bundle", "launch"]);
});

test("a failed first build resumes on the next batch", async () => {
  const { drain, calls, failAt } = harness();
  failAt("desktop");
  expect(await drain()).toBe(false);
  failAt();
  await drain("crates/launcher-core/src/server.rs");
  expect(calls).toEqual(["daemon", "desktop", "bundle", "launch"]);
});

function cacheHarness(check = async () => 0) {
  let now = 0;
  let runs = 0;
  let timer: { due: number; task: () => Promise<void> } | undefined;
  const cache = new DevCacheCheck(() => {
    runs++;
    return check();
  }, {
    now: () => now,
    after(delay, task) {
      expect(timer).toBeUndefined();
      timer = { due: now + delay, task };
      return () => { timer = undefined; };
    },
  });
  return {
    ...harness(cache),
    runs: () => runs,
    async advance(ms: number) {
      now += ms;
      if (!timer || timer.due > now) return;
      const { task } = timer;
      timer = undefined;
      await task();
    },
  };
}

test("cache checks wait for idle and coalesce daemon and bundle saves during cooldown", async () => {
  const { drain, runs, advance } = cacheHarness();
  await drain();
  await advance(19_999);
  expect(runs()).toBe(0);
  await advance(1);
  expect(runs()).toBe(1);
  await drain("apps/web/index.html");
  await advance(300_000);
  await drain("crates/launcher-core/src/server.rs");
  await advance(299_999);
  expect(runs()).toBe(1);
  await advance(1);
  expect(runs()).toBe(2);
  await advance(600_000);
  expect(runs()).toBe(2);
  await drain("apps/web/index.html");
  await advance(20_000);
  expect(runs()).toBe(3);
});

test("changes immediately cancel checks, and stale or failed builds cannot reschedule", async () => {
  const { drain, during, queue, failAt, runs, advance } = cacheHarness();
  await drain();
  queue.change("daemon");
  await advance(60_000);
  expect(runs()).toBe(0);
  during.set("daemon", () => queue.change("bundle"));
  await drain();
  await advance(60_000);
  expect(runs()).toBe(0);
  failAt("bundle");
  expect(await drain()).toBe(false);
  await advance(60_000);
  expect(runs()).toBe(0);
  failAt();
  await drain();
  queue.stop();
  await advance(60_000);
  expect(runs()).toBe(0);
});

test("a busy Cargo lock retries after a minute, other errors wait for a new build", async () => {
  const codes = [75, 1, 0];
  const { drain, runs, advance } = cacheHarness(async () => codes.shift()!);
  await drain();
  await advance(20_000);
  await advance(59_999);
  expect(runs()).toBe(1);
  await advance(1);
  expect(runs()).toBe(2);
  await advance(600_000);
  expect(runs()).toBe(2);
  expect(await drain("src/theme.rs")).toBe(true);
  await advance(20_000);
  expect(runs()).toBe(3);
});

test("an in-flight scan does not block a build or lose its follow-up check", async () => {
  let finish!: (code: number) => void;
  const scanning = new Promise<number>((resolve) => { finish = resolve; });
  const { drain, runs, advance } = cacheHarness(() => scanning);
  await drain();
  const first = advance(20_000);
  expect(await drain("src/theme.rs")).toBe(true);
  await advance(60_000);
  expect(runs()).toBe(1);
  finish(0);
  await first;
  await advance(599_999);
  expect(runs()).toBe(1);
  await advance(1);
  expect(runs()).toBe(2);
});
