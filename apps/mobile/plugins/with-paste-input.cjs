const { readFile, writeFile } = require('node:fs/promises');
const { join } = require('node:path');
const { IOSConfig, withDangerousMod } = require('expo/config-plugins');

// SDK 58 starts React Native in ExpoAppSceneDelegate. PasteInput reads the
// live reactHost during setup, so the call must follow super.scene(...).
const connect = `  override func scene(
    _ scene: UIScene,
    willConnectTo session: UISceneSession,
    options connectionOptions: UIScene.ConnectionOptions
  ) {
    super.scene(scene, willConnectTo: session, options: connectionOptions)
    if let factory = (UIApplication.shared.delegate as? ExpoReactNativeFactoryProvider)?.reactNativeFactory {
      PasteInputModule.setup(factory.rootViewFactory)
    }
  }`;

function modifySwiftSceneDelegate(contents) {
  if (contents.includes(connect)) return contents;
  const declaration = 'class SceneDelegate: ExpoAppSceneDelegate {';
  if (!contents.includes(declaration) || contents.includes('willConnectTo')) {
    throw new Error('Expected the Expo SDK 58 SceneDelegate.swift template for paste input');
  }
  return `import UIKit
import React
import react_native_paste_input
${contents.replace(declaration, `${declaration}\n${connect}`)}`;
}

module.exports = function withPasteInput(config) {
  return withDangerousMod(config, ['ios', async (mod) => {
    const sourceRoot = IOSConfig.Paths.getSourceRoot(mod.modRequest.projectRoot);
    const file = join(sourceRoot, 'SceneDelegate.swift');
    const contents = await readFile(file, 'utf8');
    const next = modifySwiftSceneDelegate(contents);
    if (next !== contents) await writeFile(file, next);
    return mod;
  }]);
};

module.exports.modifySwiftSceneDelegate = modifySwiftSceneDelegate;
