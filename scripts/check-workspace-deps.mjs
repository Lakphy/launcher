// A frozen install can leave an obsolete nested package ahead of a hoisted
// dependency. Check resolution from the consumers, not just the lockfile.
import { createRequire } from "node:module";

const root = createRequire(import.meta.url);
const { overrides } = root("../package.json");
const mismatches = [];

function check(consumer, name, actual, expected) {
  if (actual !== expected)
    mismatches.push(`${consumer} loads ${name}@${actual}, expected ${expected}`);
}

for (const [selector, dependencies] of Object.entries(overrides)) {
  const parent = selector.slice(0, selector.lastIndexOf("@"));
  const fromParent = createRequire(root.resolve(parent));
  for (const [name, expected] of Object.entries(dependencies))
    check(parent, name, fromParent(`${name}/package.json`).version, expected);
}

for (const app of ["web", "mobile"]) {
  const fromApp = createRequire(new URL(`../apps/${app}/package.json`, import.meta.url));
  const react = fromApp("react/package.json").version;
  check(app, "react-dom", fromApp("react-dom/package.json").version, react);
  if (app === "mobile")
    check(app, "react", react, fromApp("./package.json").dependencies.react);
  for (const name of ["@tanstack/react-query", "@types/bun"]) {
    const manifest = `${name}/package.json`;
    check(app, name, fromApp(manifest).version, root(manifest).version);
  }
}

if (mismatches.length) {
  throw new Error([
    ...mismatches,
    "Move aside node_modules, apps/web/node_modules and apps/mobile/node_modules.",
    "Reinstall with the pinned Bun and --frozen-lockfile.",
  ].join("\n"));
}
