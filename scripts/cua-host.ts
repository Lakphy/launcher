// Build the pinned Cua SDK with its native host/cursor entrypoints exposed.
// Keep its dependency graph and lockfile isolated from Launcher's GPUI workspace.
import { $ } from "bun";
import { createHash } from "node:crypto";
import { existsSync } from "node:fs";
import {
  cp,
  mkdir,
  mkdtemp,
  readFile,
  rename,
  rm,
  writeFile,
} from "node:fs/promises";
import { join, resolve } from "node:path";

const root = resolve(import.meta.dir, "..");
const revision = "1b50c02e2d34734f64d2d22f54eb76cc97b4a663";
const version = "0.28.0";
const dependencyPatch = join(root, `patches/cua-driver-${version}.patch`);

export async function prepareCuaHost(): Promise<string> {
  const extension = await readFile(
    join(root, "resources/computer-use/cua-host.rs"),
    "utf8",
  );
  const header = await readFile(
    join(root, "resources/computer-use/cua-host.h"),
    "utf8",
  );
  const cache = join(root, ".launcher-cache/cua-host");
  await mkdir(cache, { recursive: true });
  const source = join(cache, revision);
  if (!existsSync(join(source, "libs/cua-driver/rust/Cargo.lock"))) {
    const staging = await mkdtemp(join(cache, ".source-"));
    try {
      await $`git clone --depth 1 --branch ${`cua-driver-rs-v${version}`} --filter=blob:none --sparse https://github.com/trycua/cua.git ${staging}`.quiet();
      if (
        (await $`git -C ${staging} rev-parse HEAD`.quiet().text()).trim() !==
        revision
      )
        throw new Error("Cua source revision mismatch");
      await $`git -C ${staging} sparse-checkout set libs/cua-driver/rust libs/cua-driver/contract`.quiet();
      await rename(staging, source);
    } finally {
      await rm(staging, { recursive: true, force: true });
    }
  }
  const sdk = join(source, "libs/cua-driver/rust");
  // The SDK has its own rust-toolchain.toml. Xcode 27 can produce a misaligned
  // LINKEDIT string pool when stripping dylibs targeting macOS 13, including
  // proc macros loaded by rustc during this build.
  const compiler = await $`rustc -vV`.cwd(sdk).quiet().text();
  const config =
    process.platform === "darwin"
      ? ["--config", 'profile.release.strip="none"']
      : [];
  const key = createHash("sha256")
    .update(revision + extension + header + compiler)
    .update(JSON.stringify(config))
    .update(await readFile(dependencyPatch))
    .digest("hex");
  const destination = join(cache, key);
  const library =
    process.platform === "darwin"
      ? "libcua_driver_sdk.dylib"
      : process.platform === "win32"
        ? "cua_driver_sdk.dll"
        : "libcua_driver_sdk.so";
  if (existsSync(join(destination, library))) return destination;
  // Always reapply to pristine manifests, even when reusing an older cache.
  const patchedFiles = [
    "libs/cua-driver/rust/Cargo.toml",
    "libs/cua-driver/rust/Cargo.lock",
    "libs/cua-driver/rust/crates/cursor-theme-cli/Cargo.toml",
  ];
  await $`git -C ${source} restore --source=${revision} --worktree -- ${patchedFiles}`;
  // The two checkouts may use different line endings on Windows.
  await $`git -C ${source} apply --ignore-space-change ${dependencyPatch}`;
  const abi = join(
    source,
    "libs/cua-driver/rust/crates/cua-driver-sdk/src/abi.rs",
  );
  const upstream =
    await $`git -C ${source} show ${`${revision}:libs/cua-driver/rust/crates/cua-driver-sdk/src/abi.rs`}`
      .quiet()
      .text();
  const extended = `${upstream}\n${extension}`;
  if ((await readFile(abi, "utf8")) !== extended)
    await writeFile(abi, extended);
  const target = join(cache, "target");
  console.error("Building Cua SDK native cursor host...");
  await $`cargo ${config} build --locked --release --target-dir ${target} --package cua-driver-sdk`.cwd(sdk);
  if (existsSync(join(destination, library))) return destination;
  const staging = await mkdtemp(join(cache, ".host-"));
  try {
    await cp(join(target, "release", library), join(staging, library));
    await cp(
      join(source, "libs/cua-driver/rust/include/cua_driver_abi.h"),
      join(staging, "cua_driver_abi.h"),
    );
    await writeFile(join(staging, "cua-host.h"), header);
    try {
      await rename(staging, destination);
    } catch (error) {
      if (!existsSync(join(destination, library))) throw error;
    }
  } finally {
    await rm(staging, { recursive: true, force: true });
  }
  return destination;
}

if (import.meta.main) console.log(await prepareCuaHost());
