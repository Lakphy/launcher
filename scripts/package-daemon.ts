#!/usr/bin/env bun
// Assemble the main package and one platform package from trusted native builds.
// Only the staging directories are npm packages. No workspace bin or install hook.
import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { createHash } from "node:crypto";
import {
  chmodSync,
  copyFileSync,
  mkdirSync,
  mkdtempSync,
  readFileSync,
  rmSync,
  writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { parseArgs } from "node:util";
import cargo from "../Cargo.toml";
import template from "../packages/launcher-daemon/package.json";
import targets from "../packages/launcher-daemon/targets.json";

const root = resolve(import.meta.dir, "..");
const source = join(root, "packages", "launcher-daemon");
const product = cargo.package;
export const version: string = product.version;
export const name = template.name;
export const defaultOutput = join(root, "dist", "daemon");
export const platform = `${process.platform}-${process.arch}${process.platform === "linux" ? "-gnu" : ""}`;
export const nativeName = `${name}-${platform}`;
export const target = targets[platform as keyof typeof targets];

export function tarball(pkg: string) {
  return `${pkg.slice(1).replace("/", "-")}-${version}.tgz`;
}

// Never read a developer's npm credentials or Launcher configuration for local
// packing or smoke tests. npm uses an initially empty cache in offline mode.
export function isolatedEnvironment(home: string) {
  return {
    PATH: process.env.PATH,
    HOME: home,
    TMPDIR: home,
    XDG_CONFIG_HOME: join(home, ".config"),
    XDG_CACHE_HOME: join(home, ".cache"),
    XDG_DATA_HOME: join(home, ".local", "share"),
    NPM_CONFIG_USERCONFIG: join(home, "user.npmrc"),
    NPM_CONFIG_GLOBALCONFIG: join(home, "global.npmrc"),
    NPM_CONFIG_CACHE: join(home, "npm-cache"),
    NPM_CONFIG_PREFIX: join(home, "prefix"),
    NPM_CONFIG_UPDATE_NOTIFIER: "false",
    NPM_CONFIG_OFFLINE: "true",
    NPM_CONFIG_AUDIT: "false",
    NPM_CONFIG_FUND: "false",
    NPM_CONFIG_IGNORE_SCRIPTS: "true",
  };
}

export function sha256(file: string) {
  return createHash("sha256").update(readFileSync(file)).digest("hex");
}

function writeJson(file: string, value: unknown) {
  writeFileSync(file, JSON.stringify(value, null, 2) + "\n");
}

// Native validation is intentional. A translated executable may run on the
// build host but must never be tagged with that host's architecture.
function verifyExecutable(file: string, home: string) {
  const header = readFileSync(file).subarray(0, 20);
  if (process.platform === "darwin") {
    assert.equal(
      header.readUInt32LE(0),
      0xfeedfacf,
      "Expected a 64-bit Mach-O binary",
    );
    assert.equal(
      header.readUInt32LE(4),
      0x0100000c,
      "Expected a native arm64 binary",
    );
  } else {
    assert.equal(header.readUInt32BE(0), 0x7f454c46, "Expected an ELF binary");
    assert.equal(
      header.readUInt16LE(18),
      process.arch === "arm64" ? 183 : 62,
      "Wrong ELF CPU",
    );
  }
  const metadata = execFileSync(file, ["--version", "--json"], {
    cwd: home,
    env: isolatedEnvironment(home),
    timeout: 10_000,
    encoding: "utf8",
  });
  return JSON.parse(metadata);
}

function pack(cwd: string, pkg: string, fields: object, files: string[]) {
  const home = resolve(cwd, "..");
  for (const file of ["LICENSE", "NOTICE"])
    copyFileSync(join(root, file), join(cwd, file));
  const contents = [...files, "LICENSE", "NOTICE"];
  writeJson(join(cwd, "package.json"), {
    name: pkg,
    version,
    license: product.license,
    repository: { type: "git", url: `git+${product.repository}.git` },
    homepage: `${product.repository}/tree/v${version}`,
    files: contents,
    ...fields,
  });

  const report = execFileSync(
    "npm",
    ["pack", "--json", "--offline", "--ignore-scripts"],
    {
      cwd,
      env: isolatedEnvironment(home),
      timeout: 120_000,
      encoding: "utf8",
    },
  );
  const [packed] = JSON.parse(report);
  assert.equal(packed.filename, tarball(pkg));
  assert.deepEqual(
    packed.files.map((entry: { path: string }) => entry.path).sort(),
    [...contents, "package.json"].sort(),
    "Unexpected npm package contents",
  );
  for (const file of packed.files) {
    if (file.path.startsWith("bin/"))
      assert(file.mode & 0o111, `Not executable: ${file.path}`);
  }
  return join(cwd, packed.filename);
}

function assemble(
  home: string,
  cli: string,
  worker: string,
  manager: string,
  out: string,
) {
  assert(target, `No Launcher daemon build for ${platform}`);
  const main = join(home, "main");
  const native = join(home, "native");
  for (const cwd of [main, native])
    mkdirSync(join(cwd, "bin"), { recursive: true });

  const executables = {
    "bin/launcher-daemon": cli,
    "bin/launcher-worker": worker,
    "bin/launcher-manager": manager,
  };
  for (const [path, input] of Object.entries(executables)) {
    copyFileSync(input, join(native, path));
    chmodSync(join(native, path), 0o755);
  }
  const cliInfo = verifyExecutable(join(native, "bin/launcher-daemon"), home);
  const workerInfo = verifyExecutable(
    join(native, "bin/launcher-worker"),
    home,
  );
  const managerInfo = verifyExecutable(
    join(native, "bin/launcher-manager"),
    home,
  );
  assert.equal(
    cliInfo.cliVersion,
    version,
    "CLI release differs from Cargo.toml",
  );
  assert.equal(
    workerInfo.releaseVersion,
    version,
    "Worker release differs from Cargo.toml",
  );
  assert.equal(
    managerInfo.managerVersion,
    version,
    "Manager release differs from Cargo.toml",
  );
  assert(
    typeof cliInfo.buildId === "string" && cliInfo.buildId.length > 0,
    "Missing CLI build ID",
  );
  assert.equal(
    workerInfo.buildId,
    cliInfo.buildId,
    "Cannot mix CLI and worker builds",
  );
  assert.equal(
    managerInfo.buildId,
    cliInfo.buildId,
    "Cannot mix CLI and manager builds",
  );
  assert.equal(
    managerInfo.managementProtocol,
    1,
    "Unsupported management protocol",
  );
  assert.equal(
    cliInfo.protocolVersion,
    workerInfo.protocolVersion,
    "Inconsistent daemon protocol versions",
  );
  assert(
    Number.isInteger(workerInfo.protocolVersion),
    "Missing worker protocol version",
  );
  writeJson(join(native, "build-manifest.json"), {
    schema: 1,
    version,
    target,
    buildId: cliInfo.buildId,
    protocolVersion: workerInfo.protocolVersion,
    managementProtocol: managerInfo.managementProtocol,
    sha256: Object.fromEntries(
      Object.keys(executables).map((path) => [
        path,
        sha256(join(native, path)),
      ]),
    ),
  });
  const platformPackage = pack(
    native,
    nativeName,
    {
      description: `Launcher CLI, manager and worker for ${target}`,
      cpu: [process.arch],
      os: [process.platform],
      ...(process.platform === "linux" ? { libc: ["glibc"] } : {}),
    },
    [...Object.keys(executables), "build-manifest.json"],
  );

  const entry = "bin/launcher-daemon.cjs";
  copyFileSync(join(source, entry), join(main, entry));
  chmodSync(join(main, entry), 0o755);
  copyFileSync(join(source, "README.md"), join(main, "README.md"));
  const mainPackage = pack(
    main,
    name,
    {
      description: template.description,
      engines: template.engines,
      bin: { "launcher-daemon": entry },
      optionalDependencies: Object.fromEntries(
        Object.keys(targets).map((suffix) => [`${name}-${suffix}`, version]),
      ),
    },
    [entry, "README.md"],
  );

  mkdirSync(out, { recursive: true });
  for (const [pkg, file] of [
    [nativeName, platformPackage],
    [name, mainPackage],
  ] as const) {
    const output = join(out, tarball(pkg));
    copyFileSync(file, output);
    console.log(`${sha256(output)}  ${output}`);
  }
}

if (import.meta.main) {
  const release = resolve(
    root,
    process.env.CARGO_TARGET_DIR ?? "target",
    "release",
  );
  const { values } = parseArgs({
    args: process.argv.slice(2),
    options: {
      cli: { type: "string", default: join(release, "launcher-daemon-cli") },
      worker: { type: "string", default: join(release, "launcher-daemon") },
      manager: { type: "string", default: join(release, "launcher-manager") },
      out: { type: "string", default: defaultOutput },
    },
  });
  const home = mkdtempSync(join(tmpdir(), "launcher-daemon-package-"));
  try {
    assemble(
      home,
      resolve(values.cli),
      resolve(values.worker),
      resolve(values.manager),
      resolve(values.out),
    );
  } finally {
    rmSync(home, { recursive: true, force: true });
  }
}
