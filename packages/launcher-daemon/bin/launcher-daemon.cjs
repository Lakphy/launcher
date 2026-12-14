#!/usr/bin/env node
"use strict";

const { accessSync, constants } = require("node:fs");
const { dirname, join } = require("node:path");
const { name, version, optionalDependencies } = require("../package.json");

function fail(code, message) {
  if (process.argv.includes("--json")) {
    console.log(JSON.stringify({ schema: 1, error: { code, message } }));
  } else {
    console.error(`launcher-daemon: ${message}`);
  }
  process.exitCode = 2;
}

function main() {
  const platform = `${process.platform}-${process.arch}`;
  const linux = process.platform === "linux";
  const pkg = `${name}-${platform}${linux ? "-gnu" : ""}`;
  if (!optionalDependencies?.[pkg]) {
    return fail(
      "unsupportedPlatform",
      `Unsupported platform ${platform}. Use Linux x64 or arm64 with glibc, or macOS arm64.`,
    );
  }
  if (typeof process.execve !== "function") {
    return fail(
      "unsupportedNode",
      `Node.js ${process.version} lacks process.execve. Use Node.js 22.15+ LTS or 24+.`,
    );
  }
  if (linux && !process.report.getReport().header.glibcVersionRuntime) {
    return fail(
      "unsupportedLibc",
      `${pkg} requires glibc. No glibc runtime detected on ${platform}.`,
    );
  }

  let cli;
  try {
    const manifest = require.resolve(`${pkg}/package.json`);
    const installed = require(manifest);
    if (installed.name !== pkg || installed.version !== version) {
      throw new Error("platform package version mismatch");
    }
    const bin = join(dirname(manifest), "bin");
    cli = join(bin, "launcher-daemon");
    accessSync(cli, constants.X_OK);
    accessSync(join(bin, "launcher-worker"), constants.X_OK);
    accessSync(join(bin, "launcher-manager"), constants.X_OK);
  } catch {
    return fail(
      "platformPackageUnavailable",
      `Missing or incompatible ${pkg}@${version} on ${platform}. Reinstall ${name}@${version} with --include=optional on this machine.`,
    );
  }

  // Keep the original PID, stdio, signal handling and exit status. The Rust
  // executable owns instance selection and never searches PATH for itself.
  process.execve(cli, [cli, ...process.argv.slice(2)], {
    ...process.env,
    LAUNCHER_NPM_PACKAGE_VERSION: version,
  });
}

main();
