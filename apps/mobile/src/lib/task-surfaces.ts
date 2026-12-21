import type { BranchSnapshot, ReviewDiffSource } from "@launcher/client";

const SURFACE_MENU_COMMANDS = [
  { id: "terminal", title: "Terminal", symbol: "terminal" },
  { id: "files", title: "Files", symbol: "folder" },
  { id: "review", title: "Review", symbol: "doc.text.magnifyingglass" },
  { id: "quota", title: "Quota", symbol: "gauge.with.dots.needle.67percent" },
] as const;
const LOCAL_SURFACE_MENU_COMMANDS = SURFACE_MENU_COMMANDS.filter((item) => item.id !== "review");

const AGENTS_COMMAND = { id: "subagents", title: "Subagents", symbol: "person.2" } as const;

export function taskSurfaceCommands(
  snapshot: BranchSnapshot | null | undefined, hasSubagents = false, hasHistory = false,
) {
  const tools = snapshot ? SURFACE_MENU_COMMANDS : LOCAL_SURFACE_MENU_COMMANDS;
  return hasSubagents || hasHistory ? [AGENTS_COMMAND, ...tools] : tools;
}

export interface ReviewPatchFile {
  key: string;
  path: string;
  patch: string;
}

export function reviewDiffSourceLabel(source: ReviewDiffSource): string {
  return {
    uncommitted: "Uncommitted",
    unstaged: "Unstaged",
    staged: "Staged",
    committed: "Committed",
    branch: "Branch",
  }[source];
}

export function parseNumstat(numstat: string): {
  files: number;
  additions: number;
  deletions: number;
} {
  let files = 0;
  let additions = 0;
  let deletions = 0;
  for (const line of numstat.trim().split("\n")) {
    if (!line) continue;
    const [added, removed] = line.split("\t");
    files += 1;
    additions += Number.parseInt(added ?? "", 10) || 0;
    deletions += Number.parseInt(removed ?? "", 10) || 0;
  }
  return { files, additions, deletions };
}

/** Split one Git patch into file-sized cards. The daemon already normalizes
 * the diff; this only recovers a stable display label for the compact mobile
 * review surface. */
export function splitReviewPatch(patch: string): ReviewPatchFile[] {
  const chunks = patch
    .split(/(?=^diff --git )/m)
    .map((chunk) => chunk.trim())
    .filter(Boolean);

  return chunks.map((chunk, index) => {
    const lines = chunk.split("\n");
    const path =
      diffMarkerPath(lines, "+++") ??
      diffMarkerPath(lines, "---") ??
      diffHeaderPath(lines) ??
      `Changed file ${index + 1}`;
    return { key: `${index}:${path}`, path, patch: chunk };
  });
}

function diffMarkerPath(lines: string[], marker: "+++" | "---"): string | null {
  const prefix = `${marker} `;
  const raw = lines
    .find((line) => line.startsWith(prefix))
    ?.slice(prefix.length)
    .trim();
  if (!raw || raw === "/dev/null") return null;
  return cleanDiffPath(raw);
}

function diffHeaderPath(lines: string[]): string | null {
  const header = lines.find((line) => line.startsWith("diff --git "));
  if (!header) return null;
  const match = header.match(/ b\/(.+)$/);
  return match?.[1] ? cleanDiffPath(match[1]) : null;
}

function cleanDiffPath(path: string): string {
  let value = path;
  if (value.startsWith('"') && value.endsWith('"')) {
    try {
      value = JSON.parse(value) as string;
    } catch {
      value = value.slice(1, -1);
    }
  }
  return value.replace(/^[ab]\//, "");
}
