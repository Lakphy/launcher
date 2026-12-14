#!/usr/bin/env node
// Offline signing tool for a trusted platform tarball. Use a dedicated
// Ed25519 PEM, never a desktop signing key. Only the public key is displayed.
import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import {
  createHash,
  createPrivateKey,
  createPublicKey,
  randomUUID,
  sign,
} from "node:crypto";
import {
  mkdirSync,
  readFileSync,
  readdirSync,
  renameSync,
  statSync,
  writeFileSync,
} from "node:fs";
import { join, resolve } from "node:path";
import { parseArgs } from "node:util";

const { values: flags } = parseArgs({
  options: {
    package: { type: "string" },
    "from-cli": { type: "string" },
    key: { type: "string" },
    out: { type: "string" },
    sequence: { type: "string" },
    "expires-at": { type: "string" },
    revoke: { type: "boolean" },
  },
});
for (const key of ["package", "from-cli", "key", "out", "sequence"]) {
  assert(flags[key], "Required argument --" + key);
}
const sequence = Number(flags.sequence);
const expiresAt = Number(
  flags["expires-at"] ?? Math.floor(Date.now() / 1000) + 86400,
);
assert(Number.isSafeInteger(sequence) && sequence > 0);
assert(Number.isSafeInteger(expiresAt) && expiresAt > 0);
const keyInfo = statSync(flags.key);
assert(
  keyInfo.isFile() && !(keyInfo.mode & 0o077),
  "Signing key must be owner-only",
);
const key = createPrivateKey(readFileSync(flags.key));
assert.equal(key.asymmetricKeyType, "ed25519");
const publicKey = Buffer.from(
  createPublicKey(key).export({ format: "jwk" }).x,
  "base64url",
).toString("hex");
const file = resolve(flags.package);
const out = resolve(flags.out);
const sha256 = (bytes) => createHash("sha256").update(bytes).digest("hex");
const extract = (name) =>
  execFileSync("tar", ["-xzOf", file, "package/" + name], {
    maxBuffer: 128 * 1024 * 1024,
    timeout: 30_000,
  });
const metadata = JSON.parse(extract("package.json"));
const info = JSON.parse(extract("build-manifest.json"));
const platforms = JSON.parse(
  readFileSync(
    new URL("../packages/launcher-daemon/targets.json", import.meta.url),
  ),
);
const suffix = metadata.name.replace(/^@lakphy\/launcher-daemon-/, "");
assert(Object.hasOwn(platforms, suffix));
assert.equal(info.target, platforms[suffix]);
assert.equal(metadata.name, "@lakphy/launcher-daemon-" + suffix);
assert.equal(info.schema, 1);
assert.equal(info.version, metadata.version);
assert(/^\d+\.\d+\.\d+$/.test(info.version));
assert.equal(info.managementProtocol, 1);
const programs = ["launcher-daemon", "launcher-worker", "launcher-manager"];
const binaries = programs.map((name) => {
  const bytes = extract("bin/" + name);
  const hash = sha256(bytes);
  assert.equal(info.sha256["bin/" + name], hash);
  return { size: bytes.length, sha256: hash };
});
// Read only the bundled CLI identity, never an instance selected via HOME.
mkdirSync(out, { recursive: true });
const source = JSON.parse(
  execFileSync(resolve(flags["from-cli"]), ["--version", "--json"], {
    cwd: out,
    env: { HOME: out, XDG_DATA_HOME: out },
    timeout: 10_000,
  }),
);
assert(source.cliVersion && source.buildId && source.buildId !== info.buildId);
assert.equal(source.protocolVersion, info.protocolVersion);
const archive = readFileSync(file);
const payload = JSON.stringify({
  schema: 1,
  channel: "stable",
  product: "Launcher",
  packageName: metadata.name,
  platform: info.target,
  version: info.version,
  buildId: info.buildId,
  sourceVersion: source.cliVersion,
  sourceBuildId: source.buildId,
  sequence,
  expiresAt,
  revoked: Boolean(flags.revoke),
  bootstrapVersion: 1,
  protocolVersion: info.protocolVersion,
  managementProtocol: info.managementProtocol,
  databaseMigrations: readdirSync(
    new URL("../db/migrations/", import.meta.url),
  ).filter((f) => f.endsWith(".sql")).length,
  archiveSize: archive.length,
  archiveSha256: sha256(archive),
  binaries,
});
const signature = sign(null, Buffer.from(payload), key).toString("hex");
function store(name, bytes) {
  const temp = join(out, "." + randomUUID());
  writeFileSync(temp, bytes, { flag: "wx" });
  renameSync(temp, join(out, name));
}
store(
  "lakphy-launcher-daemon-" + suffix + "-" + info.version + ".tgz",
  archive,
);
store("stable.json", JSON.stringify({ payload, signature }) + "\n");
// The local operator independently provisions updates/trust.json (mode 0600).
// Only that local file can select a mirror or a new verification key.
console.log(JSON.stringify({ schema: 1, source: out, publicKey }));
