// Serve the two actual tarballs through a private loopback registry. Only the
// main package is requested explicitly. This exercises real npm optional
// dependency selection before repeating the install with the registry stopped.
import assert from "node:assert/strict";
import { execFile, execFileSync } from "node:child_process";
import { createHash } from "node:crypto";
import { once } from "node:events";
import {
  mkdirSync,
  mkdtempSync,
  readFileSync,
  rmSync,
  writeFileSync,
} from "node:fs";
import { createServer } from "node:http";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { promisify } from "node:util";

const dir = resolve(process.argv[2] ?? "dist/daemon");
const version = readFileSync(
  new URL("../Cargo.toml", import.meta.url),
  "utf8",
).match(/^version = "([^"]+)"/m)[1];
const main = "@lakphy/launcher-daemon";
const platform =
  main +
  "-" +
  process.platform +
  "-" +
  process.arch +
  (process.platform === "linux" ? "-gnu" : "");
const packages = new Map();
for (const name of [main, platform]) {
  const filename = name.slice(1).replace("/", "-") + "-" + version + ".tgz";
  const file = join(dir, filename);
  const data = readFileSync(file);
  const meta = JSON.parse(
    execFileSync("tar", ["-xOzf", file, "package/package.json"]),
  );
  assert.equal(meta.name, name);
  assert.equal(meta.version, version);
  const integrity =
    "sha512-" + createHash("sha512").update(data).digest("base64");
  packages.set(name, { filename, data, meta, integrity });
}
const downloaded = new Set();
let endpoint;
const registry = createServer((req, res) => {
  assert.equal(req.method, "GET");
  assert(!req.headers.authorization);
  const path = decodeURIComponent(req.url.slice(1));
  for (const [name, { filename, data, meta, integrity }] of packages) {
    const tar = name + "/-/" + filename;
    if (path === tar) {
      downloaded.add(name);
      res.writeHead(200, {
        "content-type": "application/octet-stream",
        "content-length": data.length,
      });
      return res.end(data);
    }
    if (path === name) {
      const dist = { tarball: endpoint + tar, integrity };
      res.writeHead(200, {
        "content-type": "application/json",
        "cache-control": "public, max-age=3600",
      });
      return res.end(
        JSON.stringify({
          name,
          "dist-tags": { latest: version },
          versions: { [version]: { ...meta, dist } },
        }),
      );
    }
  }
  // Other platforms are optional. No fallback to the public registry.
  res.writeHead(404, { "content-type": "application/json" });
  res.end(JSON.stringify({ error: "Not found" }));
});
const home = mkdtempSync(join(tmpdir(), "Launcher local npm "));
try {
  registry.listen(0, "127.0.0.1");
  await once(registry, "listening");
  endpoint = "http://127.0.0.1:" + registry.address().port + "/";
  const env = {
    HOME: home,
    PATH: process.env.PATH,
    TMPDIR: home,
    XDG_DATA_HOME: join(home, "data"),
    NPM_CONFIG_CACHE: join(home, "cache"),
    NPM_CONFIG_REGISTRY: endpoint,
    NPM_CONFIG_USERCONFIG: join(home, "user.npmrc"),
    NPM_CONFIG_GLOBALCONFIG: join(home, "global.npmrc"),
    NPM_CONFIG_UPDATE_NOTIFIER: "false",
    NPM_CONFIG_FETCH_RETRIES: "0",
  };
  for (const mode of ["registry", "offline"]) {
    const cwd = join(home, mode);
    mkdirSync(cwd);
    writeFileSync(
      join(cwd, "package.json"),
      JSON.stringify({ name: "isolated-test", private: true }),
    );
    await promisify(execFile)(
      "npm",
      [
        "install",
        "--ignore-scripts",
        "--no-audit",
        "--no-fund",
        "--include=optional",
        "--save-exact",
        ...(mode === "offline" ? ["--offline"] : []),
        main + "@" + version,
      ],
      { cwd, env, timeout: 90000 },
    );
    const selected = JSON.parse(
      readFileSync(join(cwd, "node_modules", platform, "package.json")),
    );
    assert.equal(selected.version, version);
    const result = JSON.parse(
      execFileSync(
        join(cwd, "node_modules/.bin/launcher-daemon"),
        ["--version", "--json"],
        { cwd, env, timeout: 10000 },
      ),
    );
    assert.equal(result.cliVersion, version);
    assert.equal(result.npmPackageVersion, version);
    if (mode === "registry") {
      assert.deepEqual(downloaded, new Set([main, platform]));
      await new Promise((resolve) => registry.close(resolve));
    }
    console.log(
      "PASS",
      mode,
      "install from main package alone selected",
      platform,
      version,
    );
  }
} finally {
  if (registry.listening) registry.close();
  rmSync(home, { recursive: true, force: true });
}
