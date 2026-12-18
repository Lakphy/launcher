import { expect, test } from "bun:test";
const { modifySwiftSceneDelegate } = require("./with-paste-input.cjs");

test("paste input attaches once after Expo starts React Native for the scene", async () => {
  const template = Bun.file(require.resolve("expo/template.tgz"));
  const archive = new Bun.Archive(await template.bytes());
  const path = "package/ios/HelloWorld/SceneDelegate.swift";
  const scene = (await archive.files([path])).get(path);
  if (!scene) throw new Error("Expo's Swift scene template changed");

  const result = modifySwiftSceneDelegate(await scene.text());
  expect(result).toContain("import react_native_paste_input");
  expect(result).toMatch(/super\.scene\([\s\S]+PasteInputModule\.setup\(factory\.rootViewFactory\)/);
  expect(modifySwiftSceneDelegate(result)).toBe(result);
});

test("paste input refuses to replace another scene connection hook", () => {
  const custom = "class SceneDelegate: ExpoAppSceneDelegate { override func scene(_ scene: UIScene, willConnectTo ...";
  expect(() => modifySwiftSceneDelegate(custom)).toThrow("SceneDelegate.swift");
});
