import { expect, test } from "bun:test";
// Use Router's pure parser. Its public barrel also loads native views.
import { getStateFromPath } from "expo-router/build/fork/getStateFromPath";

test("deep links decode query values once even alongside malformed escapes", () => {
  const state = getStateFromPath(
    "/new-task?title=Docs+%2B+%E5%90%8D&tag=a&tag=b&path=%252F.%2F.%zz",
  );
  expect(state?.routes[0]?.params).toEqual({
    title: "Docs + 名",
    tag: ["a", "b"],
    path: "%2F./.%zz",
  });
});
