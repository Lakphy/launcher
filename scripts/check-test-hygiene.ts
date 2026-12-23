#!/usr/bin/env bun
// Static cross-platform test hygiene checks.
// Catches the recurring Windows/CI failure modes locally before pushing:
//   1. `Instant::now() - Duration` underflows on fresh Windows CI VMs.
//   2. Un-isolated `git init` in launcher-core tests inherits Windows
//      `core.autocrlf=true` or global `commit.gpgsign=true`.
//   3. CRLF line endings in `.patch` or `.sh` files or missing `.gitattributes` rules.

import { execFileSync } from "node:child_process";
import { readdirSync, readFileSync, statSync } from "node:fs";
import { join, relative, resolve } from "node:path";

const INSTANT_UNDERFLOW_RE = /Instant::now\(\)\s*(?:-\s*|\.sub\s*\()/g;
const RAW_GIT_INIT_RE =
  /&\s*\[\s*"init"(?:\s*,\s*"(?:-b|--bare|-q|--quiet|--initial-branch)|\s*\])/g;
const RAW_PLAIN_GIT_RE = /(?:plain_command|Command::new)\(\s*"git"\s*\)/g;

function walkRustFiles(dir: string, out: string[] = []): string[] {
  for (const entry of readdirSync(dir)) {
    if (entry === "target" || entry === "node_modules" || entry === ".git") {
      continue;
    }
    const full = join(dir, entry);
    const stat = statSync(full);
    if (stat.isDirectory()) {
      walkRustFiles(full, out);
    } else if (entry.endsWith(".rs")) {
      out.push(full);
    }
  }
  return out;
}

function lineNumberAt(text: string, index: number): number {
  let line = 1;
  for (let i = 0; i < index; i++) {
    if (text.charCodeAt(i) === 10) line++;
  }
  return line;
}

function stripLineComment(line: string): string {
  const comment = line.indexOf("//");
  return comment >= 0 ? line.slice(0, comment) : line;
}

export function checkRustSource(relPath: string, text: string): string[] {
  const errors: string[] = [];
  const lines = text.split("\n");
  const normalized = relPath.replaceAll("\\", "/");

  for (const match of text.matchAll(INSTANT_UNDERFLOW_RE)) {
    const line = lineNumberAt(text, match.index ?? 0);
    if (!stripLineComment(lines[line - 1] ?? "").match(INSTANT_UNDERFLOW_RE)) {
      continue;
    }
    errors.push(
      `${normalized}:${line}: avoid subtracting from Instant::now() (underflows on fresh Windows CI runners); inject an explicit observation Instant or advance from a recorded start time instead`,
    );
  }

  if (
    normalized.startsWith("crates/launcher-core/src/") &&
    normalized !== "crates/launcher-core/src/test_git.rs" &&
    normalized !== "crates/launcher-core/src/repo_sync.rs"
  ) {
    const testMarker = text.search(/#\[\s*cfg\(\s*test\s*\)\s*\]/);
    const testRegionStart =
      normalized.endsWith("_tests.rs") || normalized.endsWith("/tests.rs")
        ? 0
        : testMarker;
    if (testRegionStart >= 0) {
      const testSlice = text.slice(testRegionStart);
      for (const match of testSlice.matchAll(RAW_GIT_INIT_RE)) {
        const line = lineNumberAt(text, testRegionStart + (match.index ?? 0));
        if (!stripLineComment(lines[line - 1] ?? "").match(RAW_GIT_INIT_RE)) {
          continue;
        }
        errors.push(
          `${normalized}:${line}: use crate::test_git::init_repo or init_bare_repo instead of raw git init so core.autocrlf=false and commit.gpgsign=false are always configured`,
        );
      }
      for (const match of testSlice.matchAll(RAW_PLAIN_GIT_RE)) {
        const line = lineNumberAt(text, testRegionStart + (match.index ?? 0));
        if (!stripLineComment(lines[line - 1] ?? "").match(RAW_PLAIN_GIT_RE)) {
          continue;
        }
        errors.push(
          `${normalized}:${line}: use crate::test_git::git_command / run instead of spawning raw git in tests`,
        );
      }
    }
  }

  return errors;
}

if (import.meta.main) {
  const root = resolve(import.meta.dir, "..");
  const errors: string[] = [];

  const rustFiles = [
    ...walkRustFiles(join(root, "crates")),
    ...walkRustFiles(join(root, "src")),
  ];

  for (const file of rustFiles) {
    errors.push(
      ...checkRustSource(relative(root, file), readFileSync(file, "utf8")),
    );
  }

  const gitattributes = readFileSync(join(root, ".gitattributes"), "utf8");
  for (const required of [
    "* text=auto eol=lf",
    "*.patch text eol=lf",
    "*.sh text eol=lf",
  ]) {
    if (!gitattributes.split(/\r?\n/).includes(required)) {
      errors.push(`.gitattributes is missing required rule: ${required}`);
    }
  }

  const trackedFiles = execFileSync(
    "git",
    ["ls-files", "*.patch", "*.sh", ":(glob)**/*.patch", ":(glob)**/*.sh"],
    { cwd: root, encoding: "utf8" },
  )
    .split(/\r?\n/)
    .filter(Boolean);

  for (const rel of new Set(trackedFiles)) {
    const bytes = readFileSync(join(root, rel));
    for (let i = 0; i + 1 < bytes.length; i++) {
      if (bytes[i] === 0x0d && bytes[i + 1] === 0x0a) {
        errors.push(`${rel}: contains CRLF line endings; convert to LF`);
        break;
      }
    }
  }

  if (errors.length > 0) {
    console.error("Cross-platform test hygiene check failed:\n");
    for (const error of errors) {
      console.error(`  - ${error}`);
    }
    process.exit(1);
  }

  console.log(
    `Cross-platform test hygiene check passed (${rustFiles.length} Rust files, ${new Set(trackedFiles).size} patch/shell files checked).`,
  );
}
