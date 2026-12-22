import { existsSync } from "node:fs";
import { cp, lstat, readdir, realpath, rename, rm, utimes } from "node:fs/promises";
import { basename, dirname, join, relative, resolve } from "node:path";

const cacheRoot = resolve(import.meta.dir, "../.launcher-cache");
const hash = /^[0-9a-f]{64}$/;
const graceMs = 2 * 60 * 1000;
const sdk =
  process.platform === "darwin"
    ? "libcua_driver_sdk.dylib"
    : process.platform === "win32"
      ? "cua_driver_sdk.dll"
      : "libcua_driver_sdk.so";
const layouts = new Map([
  ["web-ui", ["assets/", "index.html"]],
  ["cua-host", ["cua-host.h", "cua_driver_abi.h", sdk]],
  [join("computer-use", "debug"), ["Launcher Debug Computer Use.app/"]],
  [join("computer-use", "release"), ["Launcher Computer Use.app/"]],
]);

// Don't count staging areas, the pinned Git checkout, or unfamiliar contents.
async function snapshot(path: string, layout: string[]) {
  const stat = await lstat(path);
  if (!stat.isDirectory()) return;
  const expected = new Set(layout);
  for (const file of await readdir(path, { withFileTypes: true })) {
    if (
      file.isFile() &&
      file.name === "terminal-licenses.txt" &&
      layout.includes("index.html")
    ) continue;
    if (!file.isFile() && !file.isDirectory()) return;
    if (!expected.delete(file.name + (file.isDirectory() ? "/" : ""))) return;
  }
  if (!expected.size) return { path, stat };
}

// A concurrent eviction removes the whole snapshot from view in one rename.
// If it wins a race with cp, treat the read as a miss and build from source.
export async function copyCachedWebBundle(source: string, destination: string) {
  if (!existsSync(join(source, "index.html"))) return false;
  try {
    const before = await lstat(source);
    if (!before.isDirectory()) return false;
    // Protect a branch switch back to an old snapshot before copying assets.
    // A read-only cache can still serve hits.
    const now = new Date();
    await utimes(source, now, now).catch(() => {});
    await cp(source, destination, { recursive: true });
    return (await lstat(source)).ino === before.ino;
  } catch (error) {
    if ((error as NodeJS.ErrnoException).code === "ENOENT" || !existsSync(source))
      return false;
    throw error;
  }
}

// Run only after successfully consuming a snapshot. Keep it and the most
// recently used alternative, with a short grace period for concurrent builds.
export async function pruneBundleCache(current: string, root = cacheRoot) {
  try {
    current = resolve(current);
    const cache = dirname(current);
    const layout = layouts.get(relative(root, cache));
    if (!layout || !hash.test(basename(current))) return;
    if ((await realpath(cache)) !== cache || !(await snapshot(current, layout))) return;
    const now = new Date();
    await utimes(current, now, now);
    const others = [];
    for (const name of await readdir(cache)) {
      if (!hash.test(name) || name === basename(current)) continue;
      const entry = await snapshot(join(cache, name), layout);
      if (entry) others.push(entry);
    }
    others.sort((a, b) => b.stat.mtimeMs - a.stat.mtimeMs);
    for (const { path, stat } of others.slice(1)) {
      if (stat.mtimeMs > now.getTime() - graceMs) continue;
      const latest = await lstat(path);
      if (stat.ino !== latest.ino || stat.mtimeMs !== latest.mtimeMs) continue;
      const retired = join(cache, `.retired-${crypto.randomUUID()}`);
      await rename(path, retired);
      await rm(retired, { recursive: true, force: true });
    }
  } catch (error) {
    if ((error as NodeJS.ErrnoException).code !== "ENOENT")
      console.warn("Could not prune bundle cache", error);
  }
}

if (import.meta.main) {
  for (const path of process.argv.slice(2)) await pruneBundleCache(path);
}
