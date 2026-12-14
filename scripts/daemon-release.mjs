// Verify an approved set of immutable release tarballs before publishing.
// This file has no signing key. The live path is confined to the protected
// release workflow. No package scripts or executables run in the OIDC job.
import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { createHash } from "node:crypto";
import { readFileSync, lstatSync } from "node:fs";
import { join, resolve } from "node:path";
import { setTimeout as sleep } from "node:timers/promises";

const root = new URL("../", import.meta.url);
const source = (path) => readFileSync(new URL(path, root));
const targets = JSON.parse(source("packages/launcher-daemon/targets.json"));
const pkg = "@lakphy/launcher-daemon";
const version = source("Cargo.toml")
  .toString()
  .match(/^version = "(\d+\.\d+\.\d+)"$/m)?.[1];
assert(version);
const [action, directory, digest] = process.argv.slice(2);
assert(["inspect-local", "verify", "candidate"].includes(action) && directory);
const local = action === "inspect-local";
const suffixes = local
  ? [
      process.platform +
        "-" +
        process.arch +
        (process.platform === "linux" ? "-gnu" : ""),
    ]
  : Object.keys(targets);
const hash = (data, format = "hex", algorithm = "sha256") =>
  createHash(algorithm).update(data).digest(format);
const release = resolve(directory);
function inspect(platform) {
  const name = platform ? pkg + "-" + platform : pkg;
  const filename = name.slice(1).replace("/", "-") + "-" + version + ".tgz";
  const file = join(release, filename);
  const stat = lstatSync(file);
  assert(stat.isFile() && stat.size <= 128 * 1024 * 1024, filename);
  const tar = (...args) =>
    execFileSync("tar", args, { maxBuffer: 128 * 1024 * 1024, timeout: 30000 });
  const entries = tar("-tzf", file).toString().trim().split("\n");
  const files = platform
    ? [
        "bin/launcher-daemon",
        "bin/launcher-manager",
        "bin/launcher-worker",
        "build-manifest.json",
      ]
    : ["README.md", "bin/launcher-daemon.cjs"];
  assert.deepEqual(
    entries.sort(),
    [...files, "LICENSE", "NOTICE", "package.json"]
      .map((f) => "package/" + f)
      .sort(),
  );
  assert(
    tar("-tvzf", file)
      .toString()
      .trim()
      .split("\n")
      .every((row) => row.startsWith("-")),
  );
  const read = (path) => tar("-xOzf", file, "package/" + path);
  const meta = JSON.parse(read("package.json"));
  assert.equal(meta.name, name);
  assert.equal(meta.version, version);
  assert.equal(meta.license, "GPL-3.0-only");
  assert(
    !meta.private &&
      !meta.scripts &&
      !meta.dependencies &&
      !meta.bundleDependencies,
  );
  assert(!meta.publishConfig && !meta.bundledDependencies);
  for (const entry of ["LICENSE", "NOTICE"])
    assert(read(entry).equals(source(entry)));
  if (platform) {
    const manifest = JSON.parse(read("build-manifest.json"));
    assert.equal(manifest.version, version);
    assert.equal(manifest.target, targets[platform]);
    assert.equal(manifest.schema, 1);
    assert.equal(manifest.managementProtocol, 1);
    assert.equal(manifest.protocolVersion, 9);
    if (!local) {
      const sha = process.env.GITHUB_SHA;
      assert(/^[0-9a-f]{40}$/.test(sha));
      assert(
        manifest.buildId.startsWith(
          "release-" + sha + "-" + manifest.target + "-",
        ),
      );
    }
    const [os, cpu] = platform.split("-");
    assert.deepEqual(meta.os, [os]);
    assert.deepEqual(meta.cpu, [cpu]);
    if (os === "linux") assert.deepEqual(meta.libc, ["glibc"]);
    for (const binary of files.slice(0, 3))
      assert.equal(hash(read(binary)), manifest.sha256[binary]);
  } else {
    assert.deepEqual(meta.bin, {
      "launcher-daemon": "bin/launcher-daemon.cjs",
    });
    assert.deepEqual(
      meta.optionalDependencies,
      Object.fromEntries(
        Object.keys(targets).map((key) => [pkg + "-" + key, version]),
      ),
    );
    for (const path of files)
      assert(read(path).equals(source("packages/launcher-daemon/" + path)));
  }
  const data = readFileSync(file);
  return {
    name,
    file,
    filename,
    sha256: hash(data),
    integrity: "sha512-" + hash(data, "base64", "sha512"),
  };
}
const order = [...suffixes, null].map(inspect);
const sums = order
  .map((p) => p.sha256 + "  " + p.filename + "\n")
  .sort()
  .join("");
process.stdout.write(sums);
const computed = hash(sums);
console.log("Set SHA-256", computed);
if (local) process.exit(0);
assert.equal(digest, computed, "approved release digest mismatch");
if (action === "verify") process.exit(0);
assert.equal(process.env.GITHUB_ACTIONS, "true");
assert.equal(process.env.GITHUB_REF, "refs/tags/v" + version);
assert(process.env.ACTIONS_ID_TOKEN_REQUEST_URL);
const registry = "https://registry.npmjs.org";
async function published(p) {
  const res = await fetch(
    registry + "/" + encodeURIComponent(p.name) + "/" + version,
    { redirect: "error", signal: AbortSignal.timeout(15000) },
  );
  if (res.status === 404) return false;
  assert.equal(res.status, 200);
  const meta = await res.json();
  assert.equal(meta.name, p.name);
  assert.equal(meta.version, version);
  assert.equal(
    meta.dist.integrity,
    p.integrity,
    "existing version has different bytes",
  );
  return true;
}
// Verify every previously published version before adding any new one.
for (const p of order) await published(p);
for (const p of order) {
  if (await published(p)) continue;
  execFileSync(
    "npm",
    [
      "publish",
      p.file,
      "--registry",
      registry,
      "--ignore-scripts",
      "--access",
      "public",
      "--tag",
      "candidate",
      "--provenance",
    ],
    { stdio: "inherit", timeout: 120000 },
  );
  for (let attempt = 0; attempt < 10 && !(await published(p)); attempt++)
    await sleep(3000);
  assert(await published(p), "registry did not confirm " + p.name);
}
