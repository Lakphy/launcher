import { describe, expect, test } from "bun:test";

import { parseNumstat, splitReviewPatch, taskSurfaceCommands } from "./task-surfaces";

describe("task surface presentation", () => {
  test("only offers Review for a confirmed repository and keeps other tools available", () => {
    expect(taskSurfaceCommands(null, true).map((item) => item.id)).toEqual(["subagents", "terminal", "files", "quota"]);
    for (const snapshot of [undefined, null]) {
      expect(taskSurfaceCommands(snapshot).map((item) => item.id)).toEqual(["terminal", "files", "quota"]);
    }
    const commands = taskSurfaceCommands({
      repository: "/repo", current: null, default_branch: null, detached_head: "21ad8fb",
      branches: [], additions: 0, deletions: 0,
    });
    expect(commands.map((item) => item.id)).toEqual(["terminal", "files", "review", "quota"]);
  });

  test("history remains reachable without a runtime, workspace or current subagents", () => {
    expect(taskSurfaceCommands(undefined, false, true).map((item) => item.id))
      .toEqual(["subagents", "terminal", "files", "quota"]);
    expect(taskSurfaceCommands(null, true, true).filter((item) => item.id === "subagents")).toHaveLength(1);
  });

  test("splits a multi-file review patch and keeps deleted file names", () => {
    const files = splitReviewPatch(`diff --git a/src/a.ts b/src/a.ts
--- a/src/a.ts
+++ b/src/a.ts
@@ -1 +1 @@
-old
+new
diff --git a/src/gone.ts b/src/gone.ts
--- a/src/gone.ts
+++ /dev/null
@@ -1 +0,0 @@
-gone`);

    expect(files.map((file) => file.path)).toEqual(["src/a.ts", "src/gone.ts"]);
    expect(files[0]!.patch).toContain("+new");
  });

  test("counts text numstat while treating binary markers as zero", () => {
    expect(parseNumstat("3\t1\tsrc/a.ts\n-\t-\timage.png")).toEqual({
      files: 2,
      additions: 3,
      deletions: 1,
    });
  });
});
