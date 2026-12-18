import { describe, expect, test } from "bun:test";

import { parseNumstat, splitReviewPatch } from "./task-surfaces";

describe("task surface presentation", () => {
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
