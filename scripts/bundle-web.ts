import { $ } from "bun";
import { createHash } from "node:crypto";
import { cp, mkdir, mkdtemp, readFile, rename, rm } from "node:fs/promises";
import { existsSync } from "node:fs";
import { dirname, join, resolve } from "node:path";
import { packageManager, patchedDependencies } from "../package.json";
import { copyCachedWebBundle, pruneBundleCache } from "./bundle-cache";

const root = resolve(import.meta.dir, "..");
const output = process.argv[2];
if (!output) throw new Error("Usage: bun scripts/bundle-web.ts <destination>");
const destination = resolve(output);
const cache = join(root, ".launcher-cache/web-ui");
const bunVersion = packageManager.replace(/^bun@/, "");
// Hash build inputs so Rust-only edits don't rebuild Vite or reinstall packages.
const inputs = [
  "apps/web/src/**/*", "apps/web/public/**/*", "apps/web/vite-plugins/**/*", "apps/web/*.{html,json,ts}", "packages/launcher-client/src/**/*",
  "apps/mobile/package.json", "packages/*/package.json", "assets/icons/**/*.svg", "resources/app-icon.png",
  "locales/*.yml", "bun.lock", "bunfig.toml", "package.json", ...Object.values(patchedDependencies), "scripts/bundle-web.ts",
];
const development = process.argv[3] === "debug";
const hash = createHash("sha256").update(development ? "debug" : "release");
for (const pattern of inputs) {
  const files = [...new Bun.Glob(pattern).scanSync({ cwd: root, onlyFiles: true })].sort();
  for (const file of files) hash.update(file).update("\0").update(await readFile(join(root, file)));
}
const built = join(cache, hash.digest("hex"));
await mkdir(dirname(destination), { recursive: true });
if (!await copyCachedWebBundle(built, destination)) {
  // Older Bun versions can't read this lockfile and can hoist Web's React into
  // the mobile workspace. Allow a project-local toolchain for long-lived dev watchers.
  let bun = process.execPath;
  if (Bun.version !== bunVersion) {
    const executable = process.platform === "win32" ? "bun.exe" : "bun";
    bun = join(root, ".launcher-cache/bun", bunVersion, executable);
    if (!existsSync(bun) || (await $`${bun} --version`.quiet().text()).trim() !== bunVersion)
      throw new Error(`Building the Web UI requires ${packageManager} from package.json`);
  }
  await mkdir(cache, { recursive: true });
  const staging = await mkdtemp(join(cache, "building-"));
  try {
    await $`${bun} install --frozen-lockfile --filter @launcher/web`.cwd(root);
    await $`${bun} --filter @launcher/web build:bundled --outDir ${staging} --logLevel warn`.cwd(root)
      .env({ ...process.env, VITE_LAUNCHER_DEV: development ? "1" : "0" });
    // Reject the stock WTerm fallback before it can enter the bundle cache.
    const engines = [...new Bun.Glob("assets/ghostty-vt*.wasm").scanSync({ cwd: staging })];
    const expected = await readFile(join(root, "apps/web/src/lib/ghostty-vt.wasm"));
    if (engines.length !== 1 || !(await readFile(join(staging, engines[0]!))).equals(expected))
      throw new Error("The Web bundle must contain only Launcher's patched Ghostty WASM");
    await cp(staging, destination, { recursive: true });
    try {
      await rename(staging, built);
    } catch (error) {
      // Another packager may have published the same bundle first.
      if (!existsSync(join(built, "index.html"))) throw error;
    }
  } finally {
    await rm(staging, { recursive: true, force: true });
  }
}
await pruneBundleCache(built);
