import { $ } from "bun";
import { createHash } from "node:crypto";
import { cp, mkdir, mkdtemp, readFile, rename, rm } from "node:fs/promises";
import { existsSync } from "node:fs";
import { dirname, join, resolve } from "node:path";

const root = resolve(import.meta.dir, "..");
const destination = resolve(process.argv[2]);
const cache = join(root, ".launcher-cache/web-ui");
// Hash build inputs so Rust-only edits don't rebuild Vite or reinstall packages.
const inputs = [
  "apps/web/src/**/*", "apps/web/vite-plugins/**/*", "apps/web/*.{html,json,ts}", "packages/launcher-client/src/**/*",
  "packages/launcher-client/package.json", "assets/icons/**/*.svg", "resources/app-icon.png",
  "locales/*.yml", "bun.lock", "bunfig.toml", "package.json", "patches/*", "scripts/bundle-web.ts",
];
const hash = createHash("sha256");
for (const pattern of inputs) {
  const files = [...new Bun.Glob(pattern).scanSync({ cwd: root, onlyFiles: true })].sort();
  for (const file of files) hash.update(file).update("\0").update(await readFile(join(root, file)));
}
const built = join(cache, hash.digest("hex"));
if (!existsSync(join(built, "index.html"))) {
  await mkdir(cache, { recursive: true });
  const staging = await mkdtemp(join(cache, "building-"));
  try {
    await $`bun install --frozen-lockfile --filter @launcher/web`.cwd(root);
    await $`bun --filter @launcher/web build:bundled --outDir ${staging} --logLevel warn`.cwd(root);
    if (!existsSync(join(built, "index.html"))) await rename(staging, built);
  } finally {
    await rm(staging, { recursive: true, force: true });
  }
}
await mkdir(dirname(destination), { recursive: true });
await cp(built, destination, { recursive: true });
