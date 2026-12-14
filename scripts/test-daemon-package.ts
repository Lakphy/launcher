#!/usr/bin/env bun
// Install both real archives without a registry or lifecycle scripts. Every
// process in this test uses a temporary home, data directory and npm prefix.
import assert from "node:assert/strict";
import { execFileSync, spawn, spawnSync } from "node:child_process";
import { randomUUID } from "node:crypto";
import {
  chmodSync,
  existsSync,
  mkdirSync,
  mkdtempSync,
  readFileSync,
  realpathSync,
  renameSync,
  statSync,
  rmSync,
  writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { createInterface } from "node:readline";
import { parseArgs } from "node:util";
import targets from "../packages/launcher-daemon/targets.json";
import {
  defaultOutput,
  isolatedEnvironment,
  name,
  nativeName,
  sha256,
  tarball,
  target,
  version,
} from "./package-daemon";

const { values } = parseArgs({
  args: process.argv.slice(2),
  options: { out: { type: "string", default: defaultOutput } },
});
const out = resolve(values.out);
const home = mkdtempSync(join(tmpdir(), "Launcher npm smoke "));
const env = isolatedEnvironment(home);
const bin = "node_modules/.bin/launcher-daemon";
const readJson = (file: string) => JSON.parse(readFileSync(file, "utf8"));

function install(omit: boolean) {
  const cwd = join(home, omit ? "without optional" : "with optional");
  mkdirSync(cwd);
  // Provide the exact platform package as a local optional dependency. npm
  // can deduplicate the main package's matching pinned version against it.
  writeFileSync(
    join(cwd, "package.json"),
    JSON.stringify({
      name: "isolated-launcher-smoke",
      private: true,
      dependencies: { [name]: "file:" + join(out, tarball(name)) },
      optionalDependencies: {
        [nativeName]: "file:" + join(out, tarball(nativeName)),
      },
    }),
  );
  execFileSync(
    "npm",
    [
      "install",
      "--prefix",
      cwd,
      "--offline",
      "--ignore-scripts",
      omit ? "--omit=optional" : "--include=optional",
    ],
    { cwd, env, timeout: 120_000 },
  );
  assert.equal(existsSync(join(cwd, "node_modules", nativeName)), !omit);
  return cwd;
}

function checkMissingPackage() {
  const cwd = install(true);
  const result = spawnSync(join(cwd, bin), ["--version"], {
    cwd,
    env,
    timeout: 10_000,
    encoding: "utf8",
  });
  assert.equal(result.status, 2);
  assert(result.stderr.includes(`${nativeName}@${version}`));
  assert(result.stderr.includes("--include=optional"));
  console.log(
    "PASS missing platform package is diagnosed with --omit=optional",
  );
}

type Environment = ReturnType<typeof isolatedEnvironment> & {
  LAUNCHER_DAEMON_TOKEN?: string;
};

function invoke(
  cli: string,
  environment: Environment,
  args: string[],
  expected = 0,
) {
  const result = spawnSync(cli, [...args, "--json"], {
    cwd: environment.HOME,
    env: environment,
    timeout: 15_000,
    encoding: "utf8",
  });
  if (result.error) throw result.error;
  assert.equal(
    result.status,
    expected,
    `${args[0]} exited with ${result.status}: ${result.stderr} ${result.stdout}`,
  );
  const value = JSON.parse(result.stdout);
  assert.equal(value.schema, 1);
  return value;
}

type Ready = {
  address: string;
  pid: number;
  instanceId?: string;
  workerReady?: boolean;
  tls?: boolean;
};

async function foreground(
  cli: string,
  args: string[],
  environment: Environment,
  check: (ready: Ready) => void,
) {
  const child = spawn(cli, args, {
    cwd: environment.HOME,
    env: environment,
    stdio: ["ignore", "pipe", "inherit"],
  });
  const exited = new Promise<void>((resolveExit) =>
    child.once("close", () => resolveExit()),
  );
  const lines = createInterface({ input: child.stdout });
  const timer = setTimeout(() => child.kill("SIGKILL"), 30_000);
  try {
    const line = await new Promise<string>((resolveReady, reject) => {
      lines.once("line", resolveReady);
      child.once("error", reject);
      child.once("exit", () =>
        reject(new Error("Process exited before readiness")),
      );
    });
    const ready: Ready = JSON.parse(line);
    assert.match(ready.address, /^127\.0\.0\.1:[1-9]\d{0,4}$/);
    assert.equal(
      ready.pid,
      child.pid,
      "The entry point should exec the server in place",
    );
    check(ready);
  } finally {
    lines.close();
    if (child.exitCode === null && !child.signalCode) child.kill("SIGTERM");
    await exited;
    clearTimeout(timer);
  }
  assert.equal(
    child.exitCode,
    0,
    "The server must handle SIGTERM and exit cleanly",
  );
}

async function checkStandalone(cli: string, protocol: number) {
  const auth = { ...env, LAUNCHER_DAEMON_TOKEN: randomUUID() };
  const noData = invoke(cli, auth, ["run"], 2);
  assert.match(noData.error.message, /--data-dir/);
  await foreground(
    cli,
    [
      "run",
      "--bind",
      "127.0.0.1:0",
      "--data-dir",
      join(home, "test data"),
      "--no-background-quota",
    ],
    auth,
    ({ address }) => {
      const remote = invoke(cli, auth, [
        "remote",
        "version",
        `ws://${address}`,
      ]);
      assert.equal(remote.runningVersion, version);
      assert.equal(remote.protocolVersion, protocol);
      assert.equal(remote.installationKind, "standalone");
      assert(remote.epoch);
    },
  );
  console.log("PASS standalone worker handshake, remote version and shutdown");
}

async function checkManaged(
  cwd: string,
  managementProtocol: number,
  buildId: string,
) {
  const cli = join(cwd, bin);
  const server = isolatedEnvironment(mkdtempSync(join(home, "server ")));
  const client = isolatedEnvironment(mkdtempSync(join(home, "client ")));
  const init = (name: string, bind: string) => [
    "init",
    "--instance",
    name,
    "--bind",
    bind,
    "--no-background-quota",
  ];
  // Check the configuration gate without ever running a public listener.
  const publicBind = init("public", "0.0.0.0:0");
  const unsafe = invoke(cli, server, publicBind, 2);
  assert.match(unsafe.error.message, /--remote/i);
  const noTls = invoke(cli, server, [...publicBind, "--remote"], 2);
  assert.match(noTls.error.message, /TLS|certificate/i);

  const args = init("home", "127.0.0.1:0");
  const { root, instanceId, tokenFile } = invoke(cli, server, args);
  assert(instanceId);
  assert(realpathSync(root).startsWith(realpathSync(server.HOME) + "/"));
  assert(realpathSync(tokenFile).startsWith(realpathSync(root) + "/"));
  const database = join(root, "data", "app.db");
  assert(
    existsSync(database),
    "init must create app.db before the first service run",
  );
  assert(realpathSync(database).startsWith(realpathSync(root) + "/"));
  assert.equal(
    readFileSync(database).subarray(0, 16).toString(),
    "SQLite format 3\0",
  );
  const tokenMode = statSync(tokenFile).mode & 0o777;
  assert.equal(tokenMode & 0o077, 0, "Expected an owner-only credential");
  const tokenDigest = sha256(tokenFile);
  const repeat = invoke(cli, server, args, 2);
  assert.equal(repeat.error.code, "configuration");
  assert.match(repeat.error.message, /already exists/i);
  assert.equal(
    sha256(tokenFile),
    tokenDigest,
    "Repeated init replaced the credential",
  );
  const doctor = invoke(cli, server, ["doctor", "--instance", "home"]);
  assert.equal(doctor.instanceId, instanceId);
  assert.equal(doctor.componentsVerified, true);
  assert.equal(doctor.selectedBuildId, buildId);
  assert.equal(doctor.database.state, "ok");
  assert.equal(doctor.database.schemaVersion, doctor.database.expectedSchemaVersion);
  assert.equal(doctor.database.sessions, 0);
  assert.equal(doctor.database.archivedConflicts, 0);
  assert.equal(doctor.database.needsReview, 0);
  assert.equal(doctor.credentialVerified, true);
  assert(doctor.providers.length > 0);
  assert(doctor.availableBytes > 0);
  assert(!JSON.stringify(doctor).includes(readFileSync(tokenFile, "utf8").trim()));
  const selected = invoke(cli, server, ["--version", "--instance", "home"]);
  assert.equal(selected.buildId, buildId);
  assert.equal(selected.npmPackageVersion, version);

  const run = ["service", "run", "--instance", "home"];
  const wrong = join(client.HOME, "invalid credential");
  writeFileSync(wrong, randomUUID(), { mode: 0o600 });
  const add = (address: string, token: string) => [
    "remote",
    "add",
    "home",
    "--address",
    address,
    "--token-file",
    token,
  ];
  const assertManaged = (ready: Ready) => {
    assert.equal(ready.tls, false);
    assert.equal(ready.workerReady, true);
    assert.equal(
      ready.instanceId,
      instanceId,
      "Managed instance identity changed",
    );
  };
  await foreground(cli, run, server, (ready) => {
    assertManaged(ready);
    const address = `ws://${ready.address}`;
    const rejected = invoke(
      cli,
      client,
      add(address.replace("127.0.0.1", "0.0.0.0"), wrong),
      2,
    );
    assert.equal(rejected.error.code, "invalidAddress");
    const denied = invoke(cli, client, add(address, wrong), 4);
    assert.equal(denied.error.code, "authenticationFailed");
    // Both rejected attempts must have left the alias free.
    const saved = invoke(cli, client, add(address, tokenFile));
    assert.equal(saved.instanceId, instanceId);
    const remote = invoke(cli, client, ["remote", "version", "home"]);
    assert.equal(remote.runningVersion, version);
    assert.equal(remote.serverCliVersion, version);
    assert.equal(remote.managerVersion, version);
    assert.equal(remote.buildId, buildId);
    assert.equal(remote.managerBuildId, buildId);
    assert.equal(remote.serverCliBuildId, buildId);
    assert.equal(remote.managementProtocol, managementProtocol);
    assert.equal(remote.instanceId, instanceId);
    assert.equal(remote.installationKind, "managed");
    assert(remote.epoch);
  });
  console.log(
    "PASS managed worker, saved remote, authentication and instance identity",
  );

  // Simulate losing only the database of this stopped, disposable instance.
  // The next manager uses a new ephemeral port. Query that address directly.
  const bootstrap = join(root, "launcher-bootstrap");
  const savedDatabase = join(root, "data", "app.db.saved");
  renameSync(database, savedDatabase);
  const damaged = invoke(cli, server, ["doctor", "--instance", "home"]);
  assert.equal(damaged.database.state, "missingOrUnsafe");
  assert(!existsSync(database), "doctor must not replace missing data");
  await foreground(bootstrap, run, server, (ready) => {
    assert.equal(ready.instanceId, instanceId);
    assert.equal(ready.workerReady, false);
    const status = invoke(cli, client, [
      "remote",
      "version",
      `ws://${ready.address}`,
      "--token-file",
      tokenFile,
    ]);
    assert.equal(status.instanceId, instanceId);
    assert.equal(status.managerVersion, version);
    assert.equal(status.managementProtocol, managementProtocol);
    assert.equal(status.runningVersion, null);
    assert(
      !existsSync(database),
      "Managed startup recreated a missing database",
    );
  });
  assert(!existsSync(database), "Shutdown recreated a missing database");
  renameSync(savedDatabase, database);
  console.log(
    "PASS missing database keeps management available without creating a replacement",
  );

  // Capture both streams and never attach them to assertion failures.
  // Restore the owner-only mode even if a broken manager needs a timeout.
  const credential = readFileSync(tokenFile, "utf8").trim();
  assert(credential.length > 0);
  try {
    chmodSync(tokenFile, 0o644);
    const refused = spawnSync(bootstrap, run, {
      cwd: server.HOME,
      env: server,
      timeout: 10_000,
      encoding: "utf8",
    });
    assert(
      !refused.error && refused.status !== null && refused.status !== 0,
      "A readable-by-others token must fail startup promptly",
    );
    const output = refused.stdout + refused.stderr;
    assert(!output.includes(credential), "Manager printed its credential");
    assert(
      !output.includes('"workerReady"'),
      "Manager announced readiness with an unsafe token",
    );
    assert(
      /permission|owner.only|private|0600|chmod|credential|token/i.test(output),
      "Expected a credential permission diagnostic",
    );
  } finally {
    chmodSync(tokenFile, tokenMode);
  }
  console.log(
    "PASS insecure token permissions refuse startup without disclosing the credential",
  );

  // A partially installed platform package needs the same actionable
  // diagnosis as a completely omitted optional dependency.
  renameSync(
    join(cwd, "node_modules", nativeName, "bin", "launcher-manager"),
    join(home, "moved manager"),
  );
  const missing = invoke(cli, client, ["--version"], 2);
  assert.equal(missing.error.code, "platformPackageUnavailable");
  assert(missing.error.message.includes(`${nativeName}@${version}`));

  // Remove the installation path and give the bootstrapper an empty executable
  // search directory. Starting again also proves the manager released its lock.
  renameSync(join(cwd, "node_modules"), join(home, "moved modules"));
  const empty = mkdtempSync(join(home, "empty path "));
  await foreground(bootstrap, run, { ...server, PATH: empty }, assertManaged);
  console.log(
    "PASS native service restart and shutdown without npm or Node on PATH",
  );
}

async function checkPackage() {
  const cwd = install(false);
  const cli = join(cwd, bin);
  const native = join(cwd, "node_modules", nativeName);
  const manifest = readJson(join(native, "build-manifest.json"));
  const metadata = readJson(join(cwd, "node_modules", name, "package.json"));
  assert.deepEqual(
    metadata.optionalDependencies,
    Object.fromEntries(
      Object.keys(targets).map((suffix) => [`${name}-${suffix}`, version]),
    ),
  );
  assert.equal(manifest.target, target);
  assert.equal(manifest.version, version);
  assert.equal(manifest.managementProtocol, 1);
  for (const path of [
    "bin/launcher-daemon",
    "bin/launcher-worker",
    "bin/launcher-manager",
  ]) {
    assert.equal(sha256(join(native, path)), manifest.sha256[path]);
  }
  const local = invoke(cli, env, ["--version"]);
  assert.equal(local.cliVersion, version);
  assert.equal(local.npmPackageVersion, version);
  assert.equal(local.buildId, manifest.buildId);
  console.log(`PASS offline install and CLI ${version} (${target})`);
  await checkStandalone(cli, manifest.protocolVersion);
  await checkManaged(cwd, manifest.managementProtocol, manifest.buildId);
}

try {
  checkMissingPackage();
  await checkPackage();
} finally {
  rmSync(home, { recursive: true, force: true });
}
