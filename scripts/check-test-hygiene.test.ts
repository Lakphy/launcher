import { describe, expect, test } from "bun:test";
import { checkRustSource } from "./check-test-hygiene";

describe("checkRustSource", () => {
  test("flags Instant::now() subtraction underflow hazards", () => {
    const errors = checkRustSource(
      "crates/launcher-core/src/example.rs",
      `fn bad() { let _ = Instant::now() - Duration::from_secs(60); }\n`,
    );
    expect(errors).toHaveLength(1);
    expect(errors[0]).toContain("Instant::now()");
  });

  test("allows advancing from a recorded Instant and comments", () => {
    const errors = checkRustSource(
      "crates/launcher-core/src/example.rs",
      `// Instant::now() - Duration::from_secs(60)\nfn ok() { let start = Instant::now(); let _ = start + Duration::from_secs(60) - Duration::from_millis(1); }\n`,
    );
    expect(errors).toEqual([]);
  });

  test("flags raw git init and plain_command(\"git\") in launcher-core tests", () => {
    const errors = checkRustSource(
      "crates/launcher-core/src/workspace.rs",
      `#[cfg(test)]\nmod tests {\n  fn t() {\n    run(&["init", "-b", "main"]);\n    let _ = plain_command("git");\n  }\n}\n`,
    );
    expect(errors).toHaveLength(2);
    expect(errors[0]).toContain("crate::test_git::init_repo");
    expect(errors[1]).toContain("crate::test_git::git_command");
  });

  test("allows non-git init arrays and test_git.rs itself", () => {
    expect(
      checkRustSource(
        "crates/launcher-core/src/slash_command_catalog.rs",
        `#[cfg(test)]\nmod tests { fn t() { assert_eq!(names, ["init", "review"]); } }\n`,
      ),
    ).toEqual([]);
    expect(
      checkRustSource(
        "crates/launcher-core/src/test_git.rs",
        `#[cfg(test)]\nfn init_repo() { run(&["init", "-b", "main"]); }\n`,
      ),
    ).toEqual([]);
  });
});
