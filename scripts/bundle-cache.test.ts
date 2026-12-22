import { afterEach, beforeEach, expect, test } from "bun:test";
import { existsSync } from "node:fs";
import {
  lstat,
  mkdir,
  mkdtemp,
  readFile,
  realpath,
  rename,
  rm,
  symlink,
  utimes,
  writeFile,
} from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { copyCachedWebBundle, pruneBundleCache } from "./bundle-cache";

let root: string;
let cache: string;
beforeEach(async () => {
  root = await realpath(await mkdtemp(join(tmpdir(), "launcher-cache-test-")));
  cache = join(root, "web-ui");
});
afterEach(async () => {
  await rm(root, { recursive: true, force: true });
});

async function web(key: string, time: number) {
  const path = join(cache, key.repeat(64));
  await mkdir(join(path, "assets"), { recursive: true });
  await writeFile(join(path, "index.html"), key);
  await utimes(path, time, time);
  return path;
}

test("an older hit becomes current and keeps the most recent alternative", async () => {
  const current = await web("a", 1);
  const stale = await web("b", 2);
  const previous = await web("c", 3);
  const output = join(root, "output");
  expect(await copyCachedWebBundle(current, output)).toBe(true);
  expect(await readFile(join(output, "index.html"), "utf8")).toBe("a");
  await pruneBundleCache(current, root);
  expect(await copyCachedWebBundle(stale, output)).toBe(false);
  expect(existsSync(previous)).toBe(true);
  const next = await web("d", 4);
  await pruneBundleCache(next, root);
  expect(existsSync(previous)).toBe(false);
  expect(existsSync(current)).toBe(true);
  expect(existsSync(next)).toBe(true);
});

test("parallel builds protect recent snapshots until a later successful use", async () => {
  const current = await web("a", 1);
  const other = await web("b", Date.now() / 1000 - 5);
  const recent = await web("c", Date.now() / 1000 - 10);
  await Promise.all([pruneBundleCache(current, root), pruneBundleCache(other, root)]);
  expect(existsSync(recent)).toBe(true);
  await utimes(recent, 1, 1);
  await pruneBundleCache(current, root);
  expect(existsSync(recent)).toBe(false);
  expect(existsSync(other)).toBe(true);
});

test("missing or incomplete builds never evict working versions", async () => {
  const a = await web("a", 1);
  const b = await web("b", 2);
  const incomplete = join(cache, "c".repeat(64));
  await pruneBundleCache(incomplete, root);
  await mkdir(incomplete);
  await pruneBundleCache(incomplete, root);
  expect(existsSync(a) && existsSync(b)).toBe(true);
});

test("a redirected cache root cannot evict entries", async () => {
  await web("a", 1);
  await web("b", 2);
  const current = await web("c", 3);
  const elsewhere = join(root, "unrelated");
  await rename(cache, elsewhere);
  await symlink(elsewhere, cache, "junction");
  await pruneBundleCache(current, root);
  expect(existsSync(join(elsewhere, "a".repeat(64)))).toBe(true);
});

test("unrecognized contents, symlinks and staging directories are not candidates", async () => {
  const a = await web("a", 1);
  const unknown = await web("b", 2);
  await writeFile(join(unknown, "notes"), "keep");
  await utimes(unknown, 2, 2);
  const link = join(cache, "c".repeat(64));
  await symlink(a, link, "junction");
  const stage = join(cache, "building-example");
  await mkdir(stage);
  const b = await web("d", 3);
  const c = await web("e", 4);
  await pruneBundleCache(link, root);
  expect(existsSync(a)).toBe(true);
  await pruneBundleCache(c, root);
  expect(existsSync(a)).toBe(false);
  expect((await lstat(link)).isSymbolicLink()).toBe(true);
  expect(existsSync(b)).toBe(true);
  expect(existsSync(unknown)).toBe(true);
  expect(existsSync(stage)).toBe(true);
});

test("helper caches are separate and the SDK checkout and target are excluded", async () => {
  const library =
    process.platform === "darwin"
      ? "libcua_driver_sdk.dylib"
      : process.platform === "win32"
        ? "cua_driver_sdk.dll"
        : "libcua_driver_sdk.so";
  for (const family of ["computer-use/debug", "computer-use/release", "cua-host"]) {
    const folder = join(root, family);
    const entries = [];
    for (const i of [1, 2, 3]) {
      const path = join(folder, String(i).repeat(64));
      await mkdir(path, { recursive: true });
      if (family === "cua-host") {
        for (const file of ["cua-host.h", "cua_driver_abi.h", library])
          await writeFile(join(path, file), "");
      } else {
        const name = family.endsWith("debug") ? "Launcher Debug" : "Launcher";
        await mkdir(join(path, name + " Computer Use.app"));
      }
      await utimes(path, i, i);
      entries.push(path);
    }
    const source = join(folder, "a".repeat(40));
    const target = join(folder, "target");
    await mkdir(source);
    await mkdir(target);
    await pruneBundleCache(entries[2]!, root);
    expect(entries.map(existsSync)).toEqual([false, true, true]);
    expect(existsSync(source) && existsSync(target)).toBe(true);
  }
});
