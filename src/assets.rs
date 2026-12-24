use std::borrow::Cow;
use std::sync::LazyLock;

use anyhow::Result;
use gpui::{App, AssetSource, Font, FontFallbacks, SharedString, font};

/// Icons embedded in the binary so the app stays a single artifact.
pub struct Assets;

macro_rules! icons {
    ($($name:literal),+ $(,)?) => {
        &[$((
            concat!("icons/", $name, ".svg"),
            include_bytes!(concat!("../assets/icons/", $name, ".svg")).as_slice(),
        )),+]
    };
}

const ICONS: &[(&str, &[u8])] = icons![
    "alert",
    "appearance",
    "arrow-down",
    "arrow-left",
    "arrow-right",
    "arrow-up",
    "arrow-up-right",
    "block",
    "bot",
    "case-sensitive",
    "chart-column",
    "chart-quota",
    "check",
    "changes",
    "cloud-download",
    "cloud-upload",
    "chevron-down",
    "chevron-right",
    "chevron-up",
    "chevrons-up-down",
    "command",
    "compose",
    "copy",
    "corner-down-right",
    "cursor-spark",
    "download",
    "ellipsis",
    "eraser",
    "eye",
    "eye-off",
    "external-link",
    "file",
    "folder",
    "folder-new",
    "folder-open",
    "file-bottom-left-arrow",
    "file-diff",
    "file-types/angular",
    "file-types/audio",
    "file-types/astro",
    "file-types/babel",
    "file-types/biome",
    "file-types/bun",
    "file-types/c",
    "file-types/certificate",
    "file-types/clojure",
    "file-types/cmake",
    "file-types/coffee",
    "file-types/console",
    "file-types/cpp",
    "file-types/crystal",
    "file-types/csharp",
    "file-types/css",
    "file-types/dart",
    "file-types/database",
    "file-types/deno",
    "file-types/diff",
    "file-types/docker",
    "file-types/editorconfig",
    "file-types/elixir",
    "file-types/elm",
    "file-types/erlang",
    "file-types/eslint",
    "file-types/exe",
    "file-types/file",
    "file-types/firebase",
    "file-types/git",
    "file-types/gitlab",
    "file-types/go",
    "file-types/gradle",
    "file-types/graphql",
    "file-types/haskell",
    "file-types/haxe",
    "file-types/helm",
    "file-types/html",
    "file-types/image",
    "file-types/java",
    "file-types/javascript",
    "file-types/jinja",
    "file-types/json",
    "file-types/julia",
    "file-types/kotlin",
    "file-types/kubernetes",
    "file-types/lock",
    "file-types/lua",
    "file-types/makefile",
    "file-types/markdown",
    "file-types/nest",
    "file-types/next",
    "file-types/nginx",
    "file-types/nix",
    "file-types/nodejs",
    "file-types/npm",
    "file-types/nuxt",
    "file-types/ocaml",
    "file-types/pdf",
    "file-types/perl",
    "file-types/php",
    "file-types/pnpm",
    "file-types/powershell",
    "file-types/prettier",
    "file-types/prisma",
    "file-types/proto",
    "file-types/pug",
    "file-types/python",
    "file-types/react",
    "file-types/readme",
    "file-types/rollup",
    "file-types/ruby",
    "file-types/rust",
    "file-types/sass",
    "file-types/scala",
    "file-types/settings",
    "file-types/solidity",
    "file-types/storybook",
    "file-types/stylelint",
    "file-types/supabase",
    "file-types/svelte",
    "file-types/svg",
    "file-types/swift",
    "file-types/tailwindcss",
    "file-types/terraform",
    "file-types/tex",
    "file-types/turborepo",
    "file-types/typescript",
    "file-types/video",
    "file-types/vite",
    "file-types/vitest",
    "file-types/vue",
    "file-types/webassembly",
    "file-types/webpack",
    "file-types/xaml",
    "file-types/xml",
    "file-types/yaml",
    "file-types/yarn",
    "file-types/zig",
    "file-types/zip",
    "fork",
    "git-branch",
    "git-commit-horizontal",
    "globe",
    "github",
    "hourglass",
    "hexagon",
    "info",
    "laptop",
    "layout-grid",
    "lightbulb",
    "list",
    "list-filter",
    "loader-circle",
    "lock",
    "lock-open",
    "message-square-warning",
    "models/copilot",
    "models/gemini",
    "models/glm",
    "models/meta",
    "models/minimax",
    "models/mistral",
    "models/qwen",
    "octagon-alert",
    "panel-left",
    "panel-right",
    "paperclip",
    "pencil",
    "minus",
    "plus",
    "power",
    "provider-amp",
    "provider-antigravity",
    "provider-antigravity-color",
    "provider-claude",
    "provider-cursor",
    "provider-deepseek",
    "provider-fx",
    "provider-grok",
    "provider-kimi",
    "provider-kimi-dark",
    "provider-kimi-light",
    "provider-openai",
    "provider-ohmypi",
    "provider-opencode",
    "provider-pi",
    "pin",
    "queue",
    "regex",
    "replace",
    "replace-all",
    "rewind",
    "rotate-cw",
    "search",
    "server",
    "settings",
    "slash",
    "sparkle",
    "star",
    "star-filled",
    "stop",
    "stop-filled",
    "target",
    "terminal",
    "terminal-square",
    "trash",
    "whole-word",
    "wrench",
    "window-maximize",
    "window-minimize",
    "window-restore",
    "x",
    "zap",
];

const TEXT_FONTS: &[&[u8]] = &[
    include_bytes!("../assets/fonts/GoogleSans-Regular.ttf"),
    include_bytes!("../assets/fonts/GoogleSans-Medium.ttf"),
    include_bytes!("../assets/fonts/GoogleSans-SemiBold.ttf"),
    include_bytes!("../assets/fonts/GoogleSans-Bold.ttf"),
    include_bytes!("../assets/fonts/GoogleSans-Italic.ttf"),
    include_bytes!("../assets/fonts/GoogleSans-SemiBoldItalic.ttf"),
    include_bytes!("../assets/fonts/GoogleSans-BoldItalic.ttf"),
    include_bytes!("../assets/fonts/GoogleSansCode-Regular.ttf"),
    include_bytes!("../assets/fonts/GoogleSansCode-Medium.ttf"),
    include_bytes!("../assets/fonts/GoogleSansCode-SemiBold.ttf"),
    include_bytes!("../assets/fonts/GoogleSansCode-Bold.ttf"),
    include_bytes!("../assets/fonts/GoogleSansCode-Italic.ttf"),
    include_bytes!("../assets/fonts/GoogleSansCode-BoldItalic.ttf"),
];

/// Embedded CJK sans faces for uniform cross-platform Chinese rendering behind
/// Google Sans and Google Sans Code. Registered with CoreText on macOS so
/// cascade matching (`FontFallbacks`) resolves them without duplicating them in
/// GPUI's memory source, and registered via `add_fonts` on other platforms.
const CJK_FALLBACK_FONTS: &[&[u8]] = &[
    include_bytes!("../assets/fonts/NotoSansSC-Regular.ttf"),
    include_bytes!("../assets/fonts/NotoSansSC-SemiBold.ttf"),
];

/// Symbols-only icon face resolved via CoreText cascade (`FontFallbacks`),
/// never as a primary GPUI family; see `register_fonts_with_coretext`.
const SYMBOLS_FONT: &[u8] = include_bytes!("../assets/fonts/SymbolsNerdFontMono-Regular.ttf");

/// Primary UI & prose family (bundled static weights).
pub const SANS_FONT_FAMILY: &str = "Google Sans";
/// Primary monospace family for code, diffs, and terminal (bundled static weights).
pub const MONO_FONT_FAMILY: &str = "Google Sans Code";
/// Bundled CJK fallback family paired with [`SANS_FONT_FAMILY`] and [`MONO_FONT_FAMILY`].
pub const CJK_FONT_FAMILY: &str = "Noto Sans SC";
/// Family name of [`SYMBOLS_FONT`] for `FontFallbacks` lists.
#[cfg(not(launcher_ghostty))]
pub const SYMBOLS_FONT_FAMILY: &str = "Symbols Nerd Font Mono";

static TEXT_FONT_FALLBACKS: LazyLock<FontFallbacks> =
    LazyLock::new(|| FontFallbacks::from_fonts(vec![CJK_FONT_FAMILY.to_owned()]));

/// Shared fallback chain (`Noto Sans SC` → platform locale cascade) for all
/// bundled sans and monospace faces.
pub fn text_font_fallbacks() -> FontFallbacks {
    TEXT_FONT_FALLBACKS.clone()
}

/// Primary UI & prose font with CJK fallback cascade attached.
pub fn sans_font() -> Font {
    let mut face = font(SANS_FONT_FAMILY);
    face.fallbacks = Some(text_font_fallbacks());
    face
}

/// Primary monospace font with CJK fallback cascade attached.
pub fn mono_font() -> Font {
    let mut face = font(MONO_FONT_FAMILY);
    face.fallbacks = Some(text_font_fallbacks());
    face
}

/// Embedded faces for background renderers with a private font database.
pub(crate) fn bundled_text_fonts() -> impl Iterator<Item = &'static [u8]> {
    TEXT_FONTS.iter().chain(CJK_FALLBACK_FONTS).copied()
}

pub fn register_fonts(cx: &App) -> Result<()> {
    register_fonts_with(cx.text_system())
}

pub(crate) fn register_fonts_with(text_system: &gpui::TextSystem) -> Result<()> {
    text_system.add_fonts(
        TEXT_FONTS
            .iter()
            .map(|font| Cow::Borrowed(*font))
            .collect::<Vec<_>>(),
    )?;
    #[cfg(not(target_os = "macos"))]
    text_system.add_fonts(
        CJK_FALLBACK_FONTS
            .iter()
            .map(|font| Cow::Borrowed(*font))
            .collect::<Vec<_>>(),
    )?;
    let mut coretext_fonts = Vec::with_capacity(CJK_FALLBACK_FONTS.len() + 1);
    coretext_fonts.extend_from_slice(CJK_FALLBACK_FONTS);
    coretext_fonts.push(SYMBOLS_FONT);
    crate::platform::register_fonts_with_coretext(&coretext_fonts)
}

impl AssetSource for Assets {
    fn load(&self, path: &str) -> Result<Option<Cow<'static, [u8]>>> {
        Ok(ICONS
            .iter()
            .find(|(name, _)| *name == path)
            .map(|(_, bytes)| Cow::Borrowed(*bytes)))
    }

    fn list(&self, path: &str) -> Result<Vec<SharedString>> {
        Ok(ICONS
            .iter()
            .filter(|(name, _)| name.starts_with(path))
            .map(|(name, _)| SharedString::from(*name))
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;
    use std::path::Path;

    fn collect_rs_files(dir: &Path, out: &mut Vec<std::path::PathBuf>) {
        for entry in std::fs::read_dir(dir).expect("read src directory") {
            let path = entry.expect("dir entry").path();
            if path.is_dir() {
                collect_rs_files(&path, out);
            } else if path.extension().and_then(|ext| ext.to_str()) == Some("rs") {
                out.push(path);
            }
        }
    }

    #[test]
    fn every_referenced_icon_asset_is_embedded() {
        let src_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut files = Vec::new();
        collect_rs_files(&src_dir, &mut files);

        let mut referenced = BTreeSet::new();
        for file in files {
            let content = std::fs::read_to_string(&file).expect("read rust source");
            let mut rest = content.as_str();
            while let Some(start) = rest.find("\"icons/") {
                let after = &rest[start + 1..];
                let Some(end) = after.find('"') else {
                    break;
                };
                let literal = &after[..end];
                if literal.ends_with(".svg") && !literal.contains('\\') {
                    referenced.insert(literal.to_owned());
                }
                rest = &after[end + 1..];
            }
        }

        assert!(
            !referenced.is_empty(),
            "expected icon references across src/"
        );

        let missing: Vec<_> = referenced
            .into_iter()
            .filter(|path| !matches!(Assets.load(path), Ok(Some(bytes)) if !bytes.is_empty()))
            .collect();

        assert!(
            missing.is_empty(),
            "icons referenced in src/ are missing from src/assets.rs ICONS: {missing:?}"
        );
    }
}
