use std::collections::HashSet;
use std::path::{Path, PathBuf};

pub(super) use super::registry::SessionKey as PanelSession;
use super::*;
use launcher_client::profiles::ServerKey;

mod review_actions;
mod terminals;
use review_actions::FileActionSite;

const TAB_SCROLL_FADE_WIDTH: f32 = 24.0;
const REVIEW_DIFF_FILE_HEADER_HEIGHT: f32 = 36.0;

/// The tab strips have custom middle-click, drag and focus-only navigation.
/// Keep those on the tab, and let a separate Kit control handle closing it.
pub(super) fn tab_close_button(
    id: impl Into<gpui::ElementId>,
    focus: &FocusHandle,
    title: String,
    theme: Theme,
) -> gpui_component::button::Button {
    button(id, ButtonVariant::Ghost, ButtonSize::Sm, false, &theme)
        .compact()
        .track_focus(focus)
        .min_w_0()
        .p_0()
        .flex_none()
        .size(tokens::size::control_xs())
        .rounded(tokens::radius::xs())
        .tooltip(title)
        .child(icon(
            "icons/x.svg",
            tokens::size::ICON_XS,
            theme.text_tertiary,
        ))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
}

/// Skip directly to the first intersecting logical line, even when the
/// viewport starts deep inside a wrapped line.
fn visible_gutter_lines(offsets: &[Pixels], top: Pixels, bottom: Pixels) -> std::ops::Range<usize> {
    let count = offsets.len() - 1;
    let start = offsets[1..].partition_point(|&end| end <= top);
    let end = offsets[..count].partition_point(|&start| start < bottom);
    start..end
}

// GPUI translates unmodified Enter/Space into clicks on key-up. Shift is
// specific to diff gaps and is deliberately excluded from that translation.
fn expand_all_key(event: &KeyDownEvent) -> bool {
    let modifiers = event.keystroke.modifiers;
    matches!(event.keystroke.key.as_str(), "enter" | "space")
        && modifiers.shift
        && !(modifiers.alt || modifiers.control || modifiers.platform || modifiers.function)
}

/// Paths come from the host. Two servers can serve the same checkout name.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(super) struct PanelWorkspace {
    server: ServerKey,
    root: PathBuf,
}

/// A review belongs to a particular checkout inside a task.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(super) struct ReviewTarget {
    server: Option<ServerKey>,
    workspace: PathBuf,
    repository: Option<PathBuf>,
    source: ReviewDiffSource,
}

impl ReviewTarget {
    fn new(
        server: ServerKey,
        workspace: PathBuf,
        repository: Option<PathBuf>,
        source: ReviewDiffSource,
    ) -> Self {
        Self {
            server: Some(server),
            workspace,
            repository,
            source,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct WorkingTreeEntry {
    relative_path: String,
    absolute_path: PathBuf,
    name: String,
    is_dir: bool,
    file_icon: Option<&'static str>,
    expanded: bool,
    depth: usize,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum TreeNavigation {
    Move(usize),
    Activate(usize),
}

fn working_tree_navigation(
    entries: &[WorkingTreeEntry],
    index: usize,
    key: &str,
) -> Option<TreeNavigation> {
    use TreeNavigation::*;
    let row = entries.get(index)?;
    Some(match key {
        "up" => Move(index.saturating_sub(1)),
        "down" => Move((index + 1).min(entries.len() - 1)),
        "home" => Move(0),
        "end" => Move(entries.len() - 1),
        "left" if row.expanded => Activate(index),
        "left" => Move(
            entries[..index]
                .iter()
                .rposition(|parent| parent.depth < row.depth)?,
        ),
        "right" if row.is_dir && !row.expanded => Activate(index),
        "right"
            if entries
                .get(index + 1)
                .is_some_and(|child| child.depth > row.depth) =>
        {
            Move(index + 1)
        }
        "enter" | "space" => Activate(index),
        _ => return None,
    })
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum ReviewDiffTreeRow {
    Directory {
        path: String,
        name: String,
        depth: usize,
        expanded: bool,
    },
    File {
        file_index: usize,
        depth: usize,
    },
}

/// Select from a compact, embedded subset of Material Icon Theme rather than
/// shipping its entire icon catalog. The SVG path is resolved once per entry
/// during the directory scan, not on every row paint.
pub(super) fn file_icon_for_path(path: &str) -> &'static str {
    let name = Path::new(path)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(path);
    file_icon_for_name(name)
}

fn review_diff_gap_icon_path(direction: crate::review_diff::ExpansionDirection) -> &'static str {
    match direction {
        // Pierre's direction attributes and rendered chevrons are inverted by
        // CSS. Launcher names the data operation directly, so encode the resulting
        // visual here: reveal-from-start points down; reveal-from-end points up.
        crate::review_diff::ExpansionDirection::Start => "icons/chevron-down.svg",
        crate::review_diff::ExpansionDirection::End => "icons/chevron-up.svg",
        crate::review_diff::ExpansionDirection::Both
        | crate::review_diff::ExpansionDirection::All => "icons/chevrons-up-down.svg",
    }
}

fn review_diff_gap_tooltip(direction: crate::review_diff::ExpansionDirection) -> String {
    match direction {
        crate::review_diff::ExpansionDirection::Start => tr!("diff.expand_context_below"),
        crate::review_diff::ExpansionDirection::End => tr!("diff.expand_context_above"),
        crate::review_diff::ExpansionDirection::Both => tr!("diff.expand_context"),
        crate::review_diff::ExpansionDirection::All => tr!("diff.expand_all_context"),
    }
}

fn review_diff_gap_directions(
    position: crate::review_diff::GapPosition,
    chunked: bool,
) -> &'static [crate::review_diff::ExpansionDirection] {
    use crate::review_diff::{ExpansionDirection, GapPosition};

    match (position, chunked) {
        (GapPosition::Leading, _) => &[ExpansionDirection::End],
        (GapPosition::Trailing, _) => &[ExpansionDirection::Start],
        (GapPosition::Between, false) => &[ExpansionDirection::Both],
        (GapPosition::Between, true) => &[ExpansionDirection::Start, ExpansionDirection::End],
    }
}

fn review_diff_directory_paths(files: &[crate::review_diff::File]) -> HashSet<String> {
    let mut paths = HashSet::new();
    for file in files {
        let parts = file.path.split('/').collect::<Vec<_>>();
        let mut path = String::new();
        for part in parts.iter().take(parts.len().saturating_sub(1)) {
            if !path.is_empty() {
                path.push('/');
            }
            path.push_str(part);
            paths.insert(path.clone());
        }
    }
    paths
}

fn review_diff_tree_rows(
    files: &[crate::review_diff::File],
    expanded_paths: &HashSet<String>,
    filter: &str,
) -> Vec<ReviewDiffTreeRow> {
    let filter = filter.trim().to_ascii_lowercase();
    let filtering = !filter.is_empty();
    let mut indexes = files
        .iter()
        .enumerate()
        .filter(|(_, file)| {
            filtering
                .then(|| file.path.to_ascii_lowercase().contains(&filter))
                .unwrap_or(true)
        })
        .map(|(index, _)| index)
        .collect::<Vec<_>>();
    indexes.sort_by_key(|index| files[*index].path.to_ascii_lowercase());

    let mut rows = Vec::new();
    let mut emitted_directories = HashSet::new();
    for file_index in indexes {
        let parts = files[file_index].path.split('/').collect::<Vec<_>>();
        let mut directory = String::new();
        let mut visible = true;
        for (depth, part) in parts.iter().take(parts.len().saturating_sub(1)).enumerate() {
            if !directory.is_empty() {
                directory.push('/');
            }
            directory.push_str(part);
            let expanded = filtering || expanded_paths.contains(&directory);
            if emitted_directories.insert(directory.clone()) && visible {
                rows.push(ReviewDiffTreeRow::Directory {
                    path: directory.clone(),
                    name: (*part).to_owned(),
                    depth,
                    expanded,
                });
            }
            if !expanded {
                visible = false;
                break;
            }
        }
        if visible {
            rows.push(ReviewDiffTreeRow::File {
                file_index,
                depth: parts.len().saturating_sub(1),
            });
        }
    }
    rows
}

/// How wide and tall a diff row is drawn. The Review panel is a reading
/// surface; the copy embedded in a transcript activity is a summary and gives
/// its space back to the code.
#[derive(Clone, Copy)]
pub(super) struct DiffRowStyle {
    gutter_width: f32,
    row_height: f32,
    text_size: f32,
    /// What to put in the gutter of a row that has no line number. Git always
    /// reports positions, so this only comes up on a diff synthesized from a
    /// provider's before/after text: there the `+`/`-` marker stands in, which
    /// keeps the gutter from going blank and the meaning off color alone.
    marker_fallback: bool,
}

impl DiffRowStyle {
    /// Review-tab rows at the user's code font size. The gutter holds a
    /// right-aligned line number: ~0.6em per mono digit, five digits, plus
    /// its padding and border.
    pub(super) fn review(text_size: f32) -> Self {
        Self {
            gutter_width: (text_size * 3.0 + 14.0).round(),
            row_height: (text_size * 1.5).round(),
            text_size,
            marker_fallback: false,
        }
    }

    /// The same rows the Review tab draws, so an edit reads the same wherever
    /// it is opened.
    pub(super) fn activity(text_size: f32) -> Self {
        Self {
            marker_fallback: true,
            ..Self::review(text_size)
        }
    }

    pub(super) fn gutter_width(&self) -> f32 {
        self.gutter_width
    }
}

/// Selection identity for one diff code row. Selection resolves a drag by
/// looking rows up by key, so every row must have its own.
///
/// Rows with line numbers key on them: they survive Review's gap expansion,
/// where a revealed gap shifts every later row's index. Rows without them — a
/// diff synthesized from a provider's before/after text — key on the row index
/// instead, which is stable there because an activity diff is only ever
/// rebuilt whole. Keying those on their (absent) numbers gave every added row
/// the same key, and a drag resolved against whichever duplicate registered
/// first: selections jumped rows, skipped wrapped lines, and collapsed when
/// the head crossed into context.
fn diff_row_selection_key(
    key_prefix: &str,
    line: &crate::review_diff::Line,
    index: usize,
) -> String {
    let kind = match &line.kind {
        crate::review_diff::LineKind::Context => "context",
        crate::review_diff::LineKind::Addition => "addition",
        crate::review_diff::LineKind::Deletion => "deletion",
        _ => "other",
    };
    match (line.old_line, line.new_line) {
        (None, None) => format!("{key_prefix}-line-{}-{kind}-i{index}", line.file_index),
        (old, new) => format!(
            "{key_prefix}-line-{}-{kind}-{}-{}",
            line.file_index,
            old.unwrap_or(0),
            new.unwrap_or(0),
        ),
    }
}

/// One context, addition, or deletion row, shared by the Review panel and the
/// diff inside an expanded file-change activity so the two never drift.
pub(super) fn render_diff_code_row(
    line: &crate::review_diff::Line,
    index: usize,
    key_prefix: &str,
    selection: &TranscriptSelection,
    style: DiffRowStyle,
    theme: &Theme,
) -> AnyElement {
    let semantic_body_opacity = if theme.is_dark { 0.14 } else { 0.09 };
    let semantic_gutter_opacity = if theme.is_dark { 0.10 } else { 0.06 };
    let (marker, body_background, gutter_background, edge, number_color) = match &line.kind {
        crate::review_diff::LineKind::Addition => (
            "+",
            Some(theme.success.opacity(semantic_body_opacity)),
            Some(theme.success.opacity(semantic_gutter_opacity)),
            Some(theme.success),
            theme.success,
        ),
        crate::review_diff::LineKind::Deletion => (
            "-",
            Some(theme.danger.opacity(semantic_body_opacity)),
            Some(theme.danger.opacity(semantic_gutter_opacity)),
            Some(theme.danger),
            theme.danger,
        ),
        _ => (" ", None, None, None, theme.text_tertiary),
    };
    let shown_line = line.new_line.or(line.old_line);
    let flat = review_diff_flat_text(line, theme);
    let selectable = md::render::selectable_flat_text(
        &flat,
        crate::md::selection::TextKey::new(diff_row_selection_key(key_prefix, line, index), 0),
        selection.clone(),
        theme.code_wash,
        theme.selection,
        false,
    );
    let gutter = div()
        .w(px(style.gutter_width))
        .min_h(px(style.row_height))
        .self_stretch()
        .flex_none()
        .pr(px(9.0))
        .flex()
        .items_start()
        .justify_end()
        .border_r_1()
        .border_color(theme.border)
        .text_color(number_color)
        .when_some(gutter_background, |gutter, background| {
            gutter.bg(background)
        })
        .child(
            shown_line
                .map(|line| line.to_string())
                .or_else(|| style.marker_fallback.then(|| marker.to_owned()))
                .unwrap_or_default(),
        );
    let body = div()
        .min_h(px(style.row_height))
        .self_stretch()
        .min_w_0()
        .flex_1()
        .pl(px(12.0))
        .flex()
        .items_start()
        .when_some(body_background, |body, background| body.bg(background))
        .child(
            div()
                .id(SharedString::from(format!(
                    "{key_prefix}-line-content-{index}"
                )))
                .min_h(px(style.row_height))
                .min_w_0()
                .flex_1()
                .pr(px(10.0))
                .flex()
                .items_start()
                .overflow_hidden()
                .whitespace_normal()
                .child(selectable),
        );
    div()
        .id(SharedString::from(format!("{key_prefix}-row-{index}")))
        .w_full()
        .min_w_0()
        .min_h(px(style.row_height))
        // A wrapped line makes the row taller than one line. Stacked in a
        // scrolling column, a shrinkable row would be squeezed back to one
        // and paint its overflow over the row beneath it.
        .flex_none()
        .flex()
        .items_stretch()
        .font_family(md::render::MONO_FAMILY)
        .text_size(px(style.text_size))
        .line_height(px(style.row_height))
        .when_some(edge, |row, edge| row.border_l_2().border_color(edge))
        .child(gutter)
        .child(body)
        .into_any_element()
}

fn review_diff_flat_text(line: &crate::review_diff::Line, theme: &Theme) -> md::render::FlatText {
    let text = line.content.clone();
    let palette = MarkdownPalette::from_theme(theme);
    let code_font = crate::assets::mono_font();
    let mut runs = Vec::with_capacity(line.tokens.len() * 2 + 1);
    let mut offset = 0;
    let mut push = |len: usize, color: Hsla| {
        if len > 0 {
            runs.push(TextRun {
                len,
                font: code_font.clone(),
                color,
                background_color: None,
                underline: None,
                strikethrough: None,
            });
        }
    };
    for token in &line.tokens {
        if token.range.start > offset {
            push(token.range.start - offset, theme.text_secondary);
        }
        push(token.range.len(), palette.token(token.class));
        offset = token.range.end;
    }
    if offset < text.len() {
        push(text.len() - offset, theme.text_secondary);
    }
    md::render::FlatText {
        text: text.into(),
        runs,
        links: Vec::new(),
        code_ranges: Vec::new(),
        kbd_ranges: Vec::new(),
        mark_ranges: Vec::new(),
        sup_ranges: Vec::new(),
        sub_ranges: Vec::new(),
        math: None,
        prose_flow: None,
        wrapped_cache: Default::default(),
    }
}

pub(crate) fn file_icon_for_name(name: &str) -> &'static str {
    let name = name.to_ascii_lowercase();
    let named_icon = if name.starts_with("readme") {
        Some("icons/file-types/readme.svg")
    } else if name.starts_with("license")
        || name.starts_with("licence")
        || name.starts_with("copying")
    {
        Some("icons/file-types/certificate.svg")
    } else if name.starts_with("dockerfile") || name.starts_with("compose.") {
        Some("icons/file-types/docker.svg")
    } else if name == "cmakelists.txt" || name.starts_with("cmake.") {
        Some("icons/file-types/cmake.svg")
    } else if name == "makefile" || name.starts_with("makefile.") || name == "justfile" {
        Some("icons/file-types/makefile.svg")
    } else if matches!(
        name.as_str(),
        "cargo.toml" | "cargo.lock" | "rust-toolchain.toml"
    ) {
        Some("icons/file-types/rust.svg")
    } else if matches!(name.as_str(), "go.mod" | "go.sum" | "go.work") {
        Some("icons/file-types/go.svg")
    } else if name == "pyproject.toml" || name == "pipfile" || name.starts_with("requirements") {
        Some("icons/file-types/python.svg")
    } else if matches!(name.as_str(), "bun.lock" | "bun.lockb" | "bunfig.toml") {
        Some("icons/file-types/bun.svg")
    } else if name.starts_with("pnpm-") || name == ".pnpmfile.cjs" {
        Some("icons/file-types/pnpm.svg")
    } else if name == "yarn.lock" || name.starts_with(".yarnrc") {
        Some("icons/file-types/yarn.svg")
    } else if name == "package.json" {
        Some("icons/file-types/nodejs.svg")
    } else if name == "package-lock.json" {
        Some("icons/file-types/npm.svg")
    } else if name.starts_with("tsconfig.") || name == "tsconfig.json" {
        Some("icons/file-types/typescript.svg")
    } else if name.starts_with("jsconfig.") || name == "jsconfig.json" {
        Some("icons/file-types/javascript.svg")
    } else if name == ".gitignore"
        || name == ".gitattributes"
        || name == ".gitmodules"
        || name == ".gitconfig"
    {
        Some("icons/file-types/git.svg")
    } else if name == ".editorconfig" {
        Some("icons/file-types/editorconfig.svg")
    } else if name.starts_with(".env") {
        Some("icons/file-types/settings.svg")
    } else if name.starts_with(".prettier") || name.starts_with("prettier.config.") {
        Some("icons/file-types/prettier.svg")
    } else if name.starts_with(".eslint") || name.starts_with("eslint.config.") {
        Some("icons/file-types/eslint.svg")
    } else if name.starts_with("biome.json") {
        Some("icons/file-types/biome.svg")
    } else if name.starts_with(".babel") || name.starts_with("babel.config.") {
        Some("icons/file-types/babel.svg")
    } else if name.starts_with(".stylelint") || name.starts_with("stylelint.config.") {
        Some("icons/file-types/stylelint.svg")
    } else if name.starts_with("vite.config.") {
        Some("icons/file-types/vite.svg")
    } else if name.starts_with("vitest.config.") || name.starts_with("vitest.workspace.") {
        Some("icons/file-types/vitest.svg")
    } else if name.starts_with("webpack.") {
        Some("icons/file-types/webpack.svg")
    } else if name.starts_with("rollup.config.") {
        Some("icons/file-types/rollup.svg")
    } else if name.starts_with("next.config.") {
        Some("icons/file-types/next.svg")
    } else if name == "next-env.d.ts" {
        Some("icons/file-types/next.svg")
    } else if name.starts_with("nuxt.config.") || name == ".nuxtrc" {
        Some("icons/file-types/nuxt.svg")
    } else if name.starts_with("astro.config.") {
        Some("icons/file-types/astro.svg")
    } else if name == "angular.json" || name.ends_with(".component.ts") {
        Some("icons/file-types/angular.svg")
    } else if name == "nest-cli.json" {
        Some("icons/file-types/nest.svg")
    } else if name.starts_with("tailwind.config.") {
        Some("icons/file-types/tailwindcss.svg")
    } else if name.starts_with("svelte.config.") {
        Some("icons/file-types/svelte.svg")
    } else if name.starts_with("vue.config.") {
        Some("icons/file-types/vue.svg")
    } else if name == "firebase.json" || name == ".firebaserc" {
        Some("icons/file-types/firebase.svg")
    } else if name == "supabase.toml" {
        Some("icons/file-types/supabase.svg")
    } else if name.starts_with("prisma.config.") {
        Some("icons/file-types/prisma.svg")
    } else if name == "turbo.json" {
        Some("icons/file-types/turborepo.svg")
    } else if name.starts_with("deno.json") || name == "deno.lock" {
        Some("icons/file-types/deno.svg")
    } else if name == ".gitlab-ci.yml" || name == ".gitlab-ci.yaml" {
        Some("icons/file-types/gitlab.svg")
    } else if name == "kustomization.yaml" || name == "kustomization.yml" {
        Some("icons/file-types/kubernetes.svg")
    } else if name == "chart.yaml" || name == "values.yaml" {
        Some("icons/file-types/helm.svg")
    } else if name == "nginx.conf" {
        Some("icons/file-types/nginx.svg")
    } else if name == ".nvmrc" || name == ".node-version" {
        Some("icons/file-types/nodejs.svg")
    } else if name == "build.gradle"
        || name == "settings.gradle"
        || name == "gradlew"
        || name == "gradlew.bat"
    {
        Some("icons/file-types/gradle.svg")
    } else if name.contains(".stories.") || name.contains(".story.") {
        Some("icons/file-types/storybook.svg")
    } else if name == "gemfile" || name == "gemfile.lock" {
        Some("icons/file-types/ruby.svg")
    } else if name == "pom.xml" {
        Some("icons/file-types/java.svg")
    } else {
        None
    };
    if let Some(icon) = named_icon {
        return icon;
    }

    let extension = Path::new(&name)
        .extension()
        .and_then(|extension| extension.to_str())
        .unwrap_or("");
    match extension {
        "rs" => "icons/file-types/rust.svg",
        "js" | "mjs" | "cjs" => "icons/file-types/javascript.svg",
        "ts" | "mts" | "cts" => "icons/file-types/typescript.svg",
        "jsx" | "tsx" => "icons/file-types/react.svg",
        "py" | "pyi" | "pyw" => "icons/file-types/python.svg",
        "go" => "icons/file-types/go.svg",
        "c" | "h" | "m" => "icons/file-types/c.svg",
        "cc" | "cpp" | "cxx" | "hh" | "hpp" | "hxx" | "mm" => "icons/file-types/cpp.svg",
        "cs" => "icons/file-types/csharp.svg",
        "swift" => "icons/file-types/swift.svg",
        "kt" | "kts" => "icons/file-types/kotlin.svg",
        "java" | "class" => "icons/file-types/java.svg",
        "rb" => "icons/file-types/ruby.svg",
        "php" => "icons/file-types/php.svg",
        "html" | "htm" => "icons/file-types/html.svg",
        "css" | "less" => "icons/file-types/css.svg",
        "scss" | "sass" => "icons/file-types/sass.svg",
        "json" | "jsonc" | "jsonl" => "icons/file-types/json.svg",
        "yaml" | "yml" => "icons/file-types/yaml.svg",
        "toml" | "ini" | "cfg" | "conf" | "config" => "icons/file-types/settings.svg",
        "xml" | "xsl" | "plist" => "icons/file-types/xml.svg",
        "md" | "mdx" | "markdown" => "icons/file-types/markdown.svg",
        "sh" | "bash" | "zsh" | "fish" => "icons/file-types/console.svg",
        "ps1" | "psm1" => "icons/file-types/powershell.svg",
        "sql" | "db" | "sqlite" | "sqlite3" | "csv" | "xls" | "xlsx" => {
            "icons/file-types/database.svg"
        }
        "png" | "jpg" | "jpeg" | "gif" | "webp" | "avif" | "ico" | "tiff" => {
            "icons/file-types/image.svg"
        }
        "svg" => "icons/file-types/svg.svg",
        "pdf" => "icons/file-types/pdf.svg",
        "mp3" | "wav" | "flac" | "ogg" | "m4a" => "icons/file-types/audio.svg",
        "mp4" | "mov" | "avi" | "webm" | "mkv" => "icons/file-types/video.svg",
        "zip" | "gz" | "tgz" | "bz2" | "xz" | "7z" | "rar" | "tar" | "jar" => {
            "icons/file-types/zip.svg"
        }
        "wasm" | "wat" => "icons/file-types/webassembly.svg",
        "svelte" => "icons/file-types/svelte.svg",
        "vue" => "icons/file-types/vue.svg",
        "tf" | "tfvars" => "icons/file-types/terraform.svg",
        "graphql" | "gql" => "icons/file-types/graphql.svg",
        "lua" => "icons/file-types/lua.svg",
        "dart" => "icons/file-types/dart.svg",
        "astro" => "icons/file-types/astro.svg",
        "coffee" | "cson" => "icons/file-types/coffee.svg",
        "cr" => "icons/file-types/crystal.svg",
        "ex" | "exs" => "icons/file-types/elixir.svg",
        "elm" => "icons/file-types/elm.svg",
        "erl" | "hrl" => "icons/file-types/erlang.svg",
        "clj" | "cljs" | "cljc" | "edn" => "icons/file-types/clojure.svg",
        "hs" | "lhs" => "icons/file-types/haskell.svg",
        "hx" | "hxml" => "icons/file-types/haxe.svg",
        "jinja" | "jinja2" | "j2" => "icons/file-types/jinja.svg",
        "jl" => "icons/file-types/julia.svg",
        "ml" | "mli" => "icons/file-types/ocaml.svg",
        "pl" | "pm" => "icons/file-types/perl.svg",
        "prisma" => "icons/file-types/prisma.svg",
        "pug" | "jade" => "icons/file-types/pug.svg",
        "scala" | "sbt" | "sc" => "icons/file-types/scala.svg",
        "sol" => "icons/file-types/solidity.svg",
        "tex" | "sty" | "cls" => "icons/file-types/tex.svg",
        "xaml" => "icons/file-types/xaml.svg",
        "zig" => "icons/file-types/zig.svg",
        "nix" => "icons/file-types/nix.svg",
        "proto" => "icons/file-types/proto.svg",
        "diff" | "patch" => "icons/file-types/diff.svg",
        "exe" | "dll" | "so" | "dylib" => "icons/file-types/exe.svg",
        "lock" => "icons/file-types/lock.svg",
        _ => "icons/file-types/file.svg",
    }
}

#[cfg(test)]
fn visible_working_tree_entries(
    root: &Path,
    expanded_paths: &HashSet<PathBuf>,
) -> Vec<WorkingTreeEntry> {
    fn visit(
        directory: &Path,
        relative_directory: &Path,
        depth: usize,
        expanded_paths: &HashSet<PathBuf>,
        entries: &mut Vec<WorkingTreeEntry>,
    ) {
        let Ok(read_dir) = std::fs::read_dir(directory) else {
            return;
        };
        let mut children = read_dir
            .filter_map(Result::ok)
            .filter_map(|entry| {
                let name = entry.file_name().to_string_lossy().into_owned();
                if name == ".git" {
                    return None;
                }
                let is_dir = entry.file_type().ok()?.is_dir();
                Some((entry.path(), name, is_dir))
            })
            .collect::<Vec<_>>();
        children.sort_by_key(|(_, name, is_dir)| (!*is_dir, name.to_lowercase()));

        for (absolute_path, name, is_dir) in children {
            let relative_path = relative_directory.join(&name);
            let expanded = is_dir && expanded_paths.contains(&absolute_path);
            let file_icon = (!is_dir).then(|| file_icon_for_name(&name));
            entries.push(WorkingTreeEntry {
                relative_path: relative_path.to_string_lossy().into_owned(),
                absolute_path: absolute_path.clone(),
                name,
                is_dir,
                file_icon,
                expanded,
                depth,
            });
            if expanded {
                visit(
                    &absolute_path,
                    &relative_path,
                    depth + 1,
                    expanded_paths,
                    entries,
                );
            }
        }
    }

    let mut entries = Vec::new();
    visit(root, Path::new(""), 0, expanded_paths, &mut entries);
    entries
}

/// Git emits slash-separated names on Windows too. Interpret separators
/// using the host's absolute root, independent of the desktop OS. This is
/// used only by the unsaved-edit guard when invoking a repository action.
fn host_file_matches(workspace: &Path, path: &str, root: &Path, file: Option<&str>) -> bool {
    let workspace = workspace.to_string_lossy();
    let root = root.to_string_lossy();
    let windows = workspace.starts_with(r"\\") || workspace.as_bytes().get(1) == Some(&b':');
    let split = |ch| ch == '/' || (windows && ch == '\\');
    let component = |part: &&str| !part.is_empty() && *part != ".";
    let mut actual = workspace
        .split(split)
        .chain(path.split(split))
        .filter(component);
    let expected = root
        .split(split)
        .chain(file.unwrap_or_default().split(split))
        .filter(component);
    for part in expected {
        let Some(next) = actual.next() else {
            return false;
        };
        if next != part && !(windows && next.eq_ignore_ascii_case(part)) {
            return false;
        }
    }
    file.is_none() || actual.next().is_none()
}

/// The language name for a file, as understood by [`crate::md::highlight`].
/// Names the lexer does not know simply render unhighlighted.
fn file_highlighter_language(relative_path: &str) -> &'static str {
    let path = Path::new(relative_path);
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("");
    let normalized_file_name = file_name.to_ascii_lowercase();

    // Lockfiles often have a generic `.lock` suffix (or no useful extension),
    // so resolve their actual serialization format before extension fallback.
    let lockfile_language = match normalized_file_name.as_str() {
        "bun.lock"
        | "composer.lock"
        | "conan.lock"
        | "deno.lock"
        | "flake.lock"
        | "npm-shrinkwrap.json"
        | "package-lock.json"
        | "package.resolved"
        | "packages.lock.json"
        | "pipfile.lock" => Some("json"),
        "cargo.lock" | "pdm.lock" | "poetry.lock" | "uv.lock" => Some("toml"),
        "chart.lock" | "gemfile.lock" | "pnpm-lock.yaml" | "podfile.lock" | "pubspec.lock"
        | "yarn.lock" => Some("yaml"),
        "mix.lock" => Some("elixir"),
        _ => None,
    };
    if let Some(language) = lockfile_language {
        return language;
    }

    if file_name == "Makefile" || file_name.starts_with("Makefile.") {
        return "make";
    }
    if normalized_file_name == "dockerfile" || normalized_file_name.starts_with("dockerfile.") {
        return "dockerfile";
    }

    match path
        .extension()
        .and_then(|extension| extension.to_str())
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("rs") => "rust",
        Some("ts" | "mts" | "cts") => "typescript",
        Some("tsx") => "tsx",
        Some("js" | "jsx" | "mjs" | "cjs") => "javascript",
        Some("py" | "pyi") => "python",
        Some("go") => "go",
        Some("c") => "c",
        Some("h" | "hpp" | "hh" | "hxx" | "cc" | "cpp" | "cxx") => "cpp",
        Some("m" | "mm") => "objc",
        Some("java" | "kt" | "kts") => "java",
        Some("cs") => "csharp",
        Some("scala" | "sc") => "scala",
        Some("rb" | "rake" | "gemspec") => "ruby",
        Some("swift") => "swift",
        Some("json" | "jsonc" | "json5") => "json",
        Some("yaml" | "yml") => "yaml",
        Some("toml") => "toml",
        Some("ini" | "cfg" | "conf") => "ini",
        Some("sh" | "bash" | "zsh" | "fish") => "bash",
        Some("css" | "scss" | "sass" | "less") => "css",
        Some("html" | "htm" | "xml" | "svg" | "vue" | "svelte") => "html",
        Some("sql") => "sql",
        Some("diff" | "patch") => "diff",
        Some("md" | "markdown" | "mdx") => "markdown",
        _ => "text",
    }
}

const MAX_CACHED_EDITORS: usize = 8;

fn last_file_tab_path<'a>(
    surfaces: &'a [RightPanelSurface],
    selected: Option<&'a str>,
    index: usize,
) -> Option<&'a str> {
    let path = surfaces.get(index)?.editor_path(selected)?;
    // Files and a pinned tab can point at one shared editor.
    (!surfaces
        .iter()
        .enumerate()
        .any(|(i, surface)| i != index && surface.editor_path(selected) == Some(path)))
    .then_some(path)
}

fn cached_editor_paths<'a>(
    surfaces: &'a [RightPanelSurface],
    selected: Option<&'a str>,
    active: Option<&'a str>,
) -> HashSet<&'a str> {
    let mut paths = HashSet::from_iter(active);
    for surface in surfaces.iter().rev() {
        paths.extend(surface.editor_path(selected));
        if paths.len() == MAX_CACHED_EDITORS {
            break;
        }
    }
    paths
}

/// A single writer per editor. Save captures the requested snapshot, never
/// later typing. A burst retains only the latest additional explicit save.
#[derive(Default)]
pub(super) struct EditorSaves {
    active: bool,
    queued: Option<String>,
    // Without an acknowledgement, the old contents are not a reliable
    // baseline. Keep even an undo to those contents until a guarded save
    // succeeds or the user explicitly discards the buffer.
    unconfirmed: bool,
}

impl EditorSaves {
    fn dirty(&self, content: &str, disk: &str) -> bool {
        self.active || self.unconfirmed || content != disk
    }

    fn request(&mut self, content: &str, disk: &str) -> Option<String> {
        if self.active {
            // Even undoing to the old baseline is a real save while the first
            // request is replacing that baseline.
            self.queued = Some(content.to_owned());
            return None;
        }
        if !self.dirty(content, disk) {
            return None;
        }
        self.active = true;
        Some(content.to_owned())
    }

    pub(super) fn disconnect(&mut self) {
        if self.active {
            self.finish(None);
        }
    }

    fn finish(&mut self, saved: Option<&str>) -> Option<String> {
        self.unconfirmed = saved.is_none();
        let next = self
            .queued
            .take()
            .filter(|text| saved.is_some_and(|s| s != text));
        self.active = next.is_some();
        next
    }
}

/// Text is editable only when the daemon can validate its baseline.
pub(super) fn read_right_panel_file(
    workspace: &launcher_client::WorkspaceClient,
    project_path: &Path,
    relative_path: &str,
) -> (String, Option<String>) {
    match workspace.request(launcher_client::WorkspaceOperation::ReadTextFile {
        root: project_path.to_path_buf(),
        relative_path: PathBuf::from(relative_path),
    }) {
        Ok(launcher_client::WorkspaceResult::TextFile { content, version }) => (content, version),
        Ok(_) => (
            tr!(
                "files.unable_to_edit",
                error = "the daemon returned an invalid file response"
            ),
            None,
        ),
        Err(error) => (tr!("files.unable_to_edit", error = error.to_string()), None),
    }
}

pub(super) fn write_right_panel_file(
    workspace: &launcher_client::WorkspaceClient,
    root: PathBuf,
    relative_path: PathBuf,
    version: String,
    content: String,
) -> anyhow::Result<String> {
    match workspace.request(launcher_client::WorkspaceOperation::WriteTextFile {
        root,
        relative_path,
        content,
        expected_version: Some(version),
    })? {
        launcher_client::WorkspaceResult::TextFileWritten { version } => Ok(version),
        _ => anyhow::bail!("the daemon returned an invalid file response"),
    }
}

/// Keep the workspace launcher and the tab bar's + menu in the same order.
#[derive(Clone, Copy)]
enum PanelTool {
    Files,
    Review,
    Terminal,
    Browser,
}

impl PanelTool {
    fn available(can_review: bool) -> impl Iterator<Item = (usize, Self)> {
        // Keep keyboard focus on the same tool when discovery adds Review.
        [Self::Files, Self::Review, Self::Terminal, Self::Browser]
            .into_iter()
            .enumerate()
            .filter(move |(_, tool)| can_review || !matches!(tool, Self::Review))
    }

    fn presentation(self) -> (&'static str, SharedString, SharedString) {
        match self {
            Self::Files => (
                "icons/folder.svg",
                tr_cow!("right_panel.files").into(),
                tr_cow!("right_panel.files_description").into(),
            ),
            Self::Review => (
                "icons/file-diff.svg",
                tr_cow!("right_panel.diff").into(),
                tr_cow!("right_panel.diff_description").into(),
            ),
            Self::Terminal => (
                "icons/terminal-square.svg",
                tr_cow!("right_panel.terminal").into(),
                tr_cow!("right_panel.terminal_description").into(),
            ),
            Self::Browser => (
                "icons/globe.svg",
                tr_cow!("right_panel.browser").into(),
                tr_cow!("right_panel.browser_description").into(),
            ),
        }
    }

    fn open(self) -> RightPanelSurface {
        match self {
            Self::Files => RightPanelSurface::Files,
            Self::Review => RightPanelSurface::Diff,
            Self::Terminal => RightPanelSurface::new_terminal(),
            Self::Browser => RightPanelSurface::new_browser(),
        }
    }
}

fn active_tab_after_close(
    active: Option<usize>,
    removed: usize,
    remaining: usize,
) -> Option<usize> {
    // The overview is independent of open tabs. The last tool closes back to it.
    let last = remaining.checked_sub(1)?;
    let active = active?;
    let next = if active >= removed {
        active.saturating_sub(1)
    } else {
        active
    };
    Some(next.min(last))
}

impl RightPanelSurface {
    fn editor_path<'a>(&'a self, selected: Option<&'a str>) -> Option<&'a str> {
        match self {
            Self::Files => selected,
            Self::File(path) => Some(path),
            _ => None,
        }
    }

    fn new_browser() -> Self {
        Self::Browser(Uuid::new_v4())
    }

    pub(super) fn new_terminal() -> Self {
        Self::Terminal(Uuid::new_v4())
    }

    fn terminal_id(&self) -> Option<Uuid> {
        match self {
            Self::Terminal(id) => Some(*id),
            _ => None,
        }
    }

    fn browser_id(&self) -> Option<Uuid> {
        match self {
            Self::Browser(id) => Some(*id),
            _ => None,
        }
    }

    fn label(&self) -> String {
        match self {
            Self::Browser(_) => tr!("right_panel.browser"),
            Self::Terminal(_) => tr!("right_panel.terminal"),
            Self::SubagentHistory => tr!("background.history"),
            Self::BackgroundWork { key, title } => {
                if title.is_empty() {
                    match key.kind {
                        BackgroundWorkKind::Process => tr!("background.process"),
                        BackgroundWorkKind::Monitor => tr!("background.monitor"),
                        BackgroundWorkKind::Subagent => tr!("background.subagent"),
                    }
                } else {
                    title.clone()
                }
            }
            Self::Files => tr!("right_panel.files"),
            Self::Diff => tr!("right_panel.diff"),
            Self::File(path) => path.rsplit('/').next().unwrap_or(path).to_owned(),
        }
    }

    fn icon_path(&self) -> &'static str {
        match self {
            Self::Browser(_) => "icons/globe.svg",
            Self::Terminal(_) => "icons/terminal.svg",
            Self::BackgroundWork { key, .. } => work_kind_icon(key.kind),
            Self::SubagentHistory => "icons/bot.svg",
            Self::Files => "icons/folder.svg",
            Self::Diff => "icons/file-diff.svg",
            Self::File(path) => file_icon_for_path(path),
        }
    }
}

fn right_panel_tab_label(surface: &RightPanelSurface, files_selected_path: Option<&str>) -> String {
    let label = match surface {
        RightPanelSurface::Files => files_selected_path
            .and_then(|path| Path::new(path).file_name())
            .and_then(|name| name.to_str())
            .filter(|name| !name.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| tr!("right_panel.files")),
        _ => surface.label(),
    };
    single_line_label(&label)
}

fn right_panel_tab_icon(
    surface: &RightPanelSurface,
    files_selected_path: Option<&str>,
) -> &'static str {
    match surface {
        RightPanelSurface::Files => files_selected_path
            .map(file_icon_for_path)
            .unwrap_or_else(|| surface.icon_path()),
        _ => surface.icon_path(),
    }
}

/// Cap how many browser tabs keep a live WKWebView / WebView2 host across all
/// tabs and sessions. The active tab plus the most recently used background tab
/// stay instant; older background tabs suspend their native webview and reload
/// their URL on demand when revisited.
const MAX_LIVE_BROWSER_HOSTS: usize = 2;

/// Pick the least-recently-used inactive live browsers to suspend so at most
/// `max_live` native webview hosts stay resident at once.
fn select_browser_eviction_victims(
    live_browsers: &[(Uuid, u64)],
    active_browser: Option<Uuid>,
    max_live: usize,
) -> Vec<Uuid> {
    if live_browsers.len() <= max_live {
        return Vec::new();
    }
    let excess = live_browsers.len() - max_live;
    let mut candidates = live_browsers
        .iter()
        .copied()
        .filter(|(id, _)| Some(*id) != active_browser)
        .collect::<Vec<_>>();
    candidates.sort_by_key(|(id, last_used)| (*last_used, *id));
    candidates
        .into_iter()
        .take(excess)
        .map(|(id, _)| id)
        .collect()
}

fn reusable_surface_index(
    surfaces: &[RightPanelSurface],
    requested: &RightPanelSurface,
) -> Option<usize> {
    match requested {
        RightPanelSurface::Browser(_) | RightPanelSurface::Terminal(_) => None,
        RightPanelSurface::BackgroundWork { key, .. } => surfaces.iter().position(|surface| {
            matches!(surface, RightPanelSurface::BackgroundWork { key: candidate, .. } if candidate == key)
        }),
        RightPanelSurface::SubagentHistory | RightPanelSurface::Files | RightPanelSurface::Diff | RightPanelSurface::File(_) => {
            surfaces.iter().position(|surface| surface == requested)
        }
    }
}

fn fade_safe_tab_offset(
    current_offset: Pixels,
    max_offset: Pixels,
    item_left: Pixels,
    item_right: Pixels,
    viewport_left: Pixels,
    viewport_right: Pixels,
) -> Pixels {
    let inset = px(TAB_SCROLL_FADE_WIDTH);
    let mut offset = current_offset;
    let visible_left = item_left + offset;
    let visible_right = item_right + offset;
    if visible_left < viewport_left + inset {
        offset += viewport_left + inset - visible_left;
    } else if visible_right > viewport_right - inset {
        offset -= visible_right - (viewport_right - inset);
    }
    offset.clamp(-max_offset, px(0.0))
}

fn tab_scroll_reveal_guard(
    scroll_handle: ScrollHandle,
    tab_index: usize,
    launcher: WeakEntity<Launcher>,
) -> impl IntoElement {
    canvas(
        move |_, window, _| {
            if let Some(item) = scroll_handle.bounds_for_item(tab_index) {
                let viewport = scroll_handle.bounds();
                let offset = scroll_handle.offset();
                let safe_offset = fade_safe_tab_offset(
                    offset.x,
                    scroll_handle.max_offset().x,
                    item.left(),
                    item.right(),
                    viewport.left(),
                    viewport.right(),
                );
                if safe_offset != offset.x {
                    scroll_handle.set_offset(point(safe_offset, offset.y));
                }
            }

            window.on_next_frame(move |_, cx| {
                let _ = launcher.update(cx, |this, cx| {
                    if this.right_panel_pending_tab_reveal == Some(tab_index) {
                        this.right_panel_pending_tab_reveal = None;
                        cx.notify();
                    }
                });
            });
        },
        |_, _, _, _| {},
    )
    .absolute()
    .size_full()
}

#[allow(clippy::items_after_test_module)]
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gutter_skips_offscreen_rows_and_keeps_a_partly_visible_wrap() {
        let offsets = [px(0.), px(10.), px(80.), px(90.)];
        assert_eq!(visible_gutter_lines(&offsets, px(20.), px(80.)), 1..2);
        assert_eq!(visible_gutter_lines(&offsets, px(80.), px(180.)), 2..3);
        assert_eq!(visible_gutter_lines(&offsets, px(90.), px(180.)), 3..3);
        let long = (0..=100_000)
            .map(|i| px(i as f32 * 20.))
            .collect::<Vec<_>>();
        assert_eq!(
            visible_gutter_lines(&long, px(1_999_600.), px(2_000_000.)),
            99_980..100_000
        );
    }

    #[test]
    fn diff_gaps_reserve_only_shift_activation_for_expand_all() {
        let expand = |key| {
            expand_all_key(&KeyDownEvent {
                keystroke: gpui::Keystroke::parse(key).unwrap(),
                is_held: false,
                prefer_character_input: false,
            })
        };
        assert!(expand("shift-enter"));
        assert!(expand("shift-space"));
        assert!(!expand("enter"));
        assert!(!expand("space"));
        assert!(!expand("ctrl-shift-enter"));
        assert!(!expand("shift-right"));
    }

    #[gpui::test]
    fn tab_close_is_named_and_activates_once_without_selecting_tab(cx: &mut gpui::TestAppContext) {
        use gpui::{Modifiers, Render};
        struct Tab {
            focus: FocusHandle,
            close: FocusHandle,
            selected: usize,
            closed: usize,
        }
        impl Render for Tab {
            fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                div()
                    .id("tab")
                    .role(gpui::Role::Tab)
                    .aria_label("README")
                    .track_focus(&self.focus)
                    .on_activation(cx, |this, _, _| this.selected += 1)
                    .child(
                        tab_close_button(
                            "close",
                            &self.close,
                            "Close README".into(),
                            Theme::current(cx),
                        )
                        .debug_selector(|| "close".into())
                        .on_activation(cx, |this, _, _| this.closed += 1),
                    )
            }
        }
        cx.update(gpui_component::init);
        let (view, cx) = cx.add_window_view(|_, cx| Tab {
            focus: cx.focus_handle().tab_stop(true),
            close: cx.focus_handle(),
            selected: 0,
            closed: 0,
        });
        cx.simulate_accessibility_activation();
        cx.update(|window, cx| {
            window.draw(cx).clear(cx);
            #[cfg(debug_assertions)]
            assert!(
                window
                    .debug_a11y_tree_json()
                    .unwrap()
                    .contains("Close README")
            );
            window.focus(&view.read(cx).focus.clone(), cx);
            window.draw(cx).clear(cx);
            window.focus_next(cx);
            window.draw(cx).clear(cx);
            assert!(view.read(cx).close.is_focused(window));
        });
        for key in ["enter", "space", "shift-space"] {
            cx.simulate_keystrokes(key);
            cx.simulate_event(gpui::KeyUpEvent {
                keystroke: gpui::Keystroke::parse(key).unwrap(),
            });
        }
        view.read_with(cx, |tab, _| assert_eq!((tab.selected, tab.closed), (0, 2)));
        let close = cx.debug_bounds("close").unwrap();
        cx.simulate_click(close.center(), Modifiers::none());
        view.read_with(cx, |tab, _| assert_eq!((tab.selected, tab.closed), (0, 3)));
    }

    /// Selection resolves rows by key, so a repeated key makes a drag jump
    /// between the duplicates. Numbered rows keep their number-derived keys
    /// (stable across Review's gap expansion); rows a provider never
    /// positioned fall back to the row index.
    #[test]
    fn diff_row_selection_keys_are_unique_even_without_line_numbers() {
        let positionless =
            crate::review_diff::from_file_changes(&[crate::model::ActivityFileChange {
                path: "a.md".into(),
                additions: Some(2),
                deletions: Some(0),
                status: None,
                diff: Some("@@\n+one\n+two\n \n+three\n".into()),
            }]);
        let keys = positionless
            .lines
            .iter()
            .enumerate()
            .filter(|(_, line)| {
                matches!(
                    line.kind,
                    crate::review_diff::LineKind::Context
                        | crate::review_diff::LineKind::Addition
                        | crate::review_diff::LineKind::Deletion
                )
            })
            .map(|(index, line)| diff_row_selection_key("activity", line, index))
            .collect::<Vec<_>>();
        let unique = keys.iter().collect::<HashSet<_>>();
        assert_eq!(unique.len(), keys.len(), "{keys:?}");

        let numbered = crate::review_diff::Line {
            file_index: 0,
            old_line: Some(4),
            new_line: Some(6),
            kind: crate::review_diff::LineKind::Context,
            content: "kept".into(),
            tokens: Vec::new(),
        };
        assert_eq!(
            diff_row_selection_key("review-diff", &numbered, 9),
            "review-diff-line-0-context-4-6",
        );
    }

    fn review_file(path: &str) -> crate::review_diff::File {
        crate::review_diff::File {
            staging: Default::default(),
            path: path.into(),
            additions: 1,
            deletions: 0,
            status: crate::review_diff::FileStatus::Modified,
            diff_line: None,
        }
    }

    fn review_files() -> Vec<crate::review_diff::File> {
        [
            "README.md",
            "src/app/runtime.rs",
            "src/app/view.rs",
            "src/lib.rs",
            "tests/review.rs",
        ]
        .into_iter()
        .map(review_file)
        .collect()
    }

    #[test]
    fn review_gap_expansion_icons_match_pierre_visual_directions() {
        use crate::review_diff::{ExpansionDirection, GapPosition};

        assert_eq!(
            review_diff_gap_directions(GapPosition::Leading, true),
            &[ExpansionDirection::End]
        );
        assert_eq!(
            review_diff_gap_directions(GapPosition::Trailing, true),
            &[ExpansionDirection::Start]
        );
        assert_eq!(
            review_diff_gap_directions(GapPosition::Between, false),
            &[ExpansionDirection::Both]
        );
        assert_eq!(
            review_diff_gap_directions(GapPosition::Between, true),
            &[ExpansionDirection::Start, ExpansionDirection::End]
        );

        assert_eq!(
            review_diff_gap_icon_path(ExpansionDirection::Start),
            "icons/chevron-down.svg"
        );
        assert_eq!(
            review_diff_gap_icon_path(ExpansionDirection::End),
            "icons/chevron-up.svg"
        );
        assert_eq!(
            review_diff_gap_icon_path(ExpansionDirection::Both),
            "icons/chevrons-up-down.svg"
        );
    }

    #[test]
    fn review_tree_builds_shared_directories_once() {
        let files = review_files();
        let expanded = review_diff_directory_paths(&files);
        assert_eq!(
            review_diff_tree_rows(&files, &expanded, ""),
            vec![
                ReviewDiffTreeRow::File {
                    file_index: 0,
                    depth: 0,
                },
                ReviewDiffTreeRow::Directory {
                    path: "src".into(),
                    name: "src".into(),
                    depth: 0,
                    expanded: true,
                },
                ReviewDiffTreeRow::Directory {
                    path: "src/app".into(),
                    name: "app".into(),
                    depth: 1,
                    expanded: true,
                },
                ReviewDiffTreeRow::File {
                    file_index: 1,
                    depth: 2,
                },
                ReviewDiffTreeRow::File {
                    file_index: 2,
                    depth: 2,
                },
                ReviewDiffTreeRow::File {
                    file_index: 3,
                    depth: 1,
                },
                ReviewDiffTreeRow::Directory {
                    path: "tests".into(),
                    name: "tests".into(),
                    depth: 0,
                    expanded: true,
                },
                ReviewDiffTreeRow::File {
                    file_index: 4,
                    depth: 1,
                },
            ]
        );
    }

    #[test]
    fn review_tree_collapse_hides_only_descendants() {
        let files = review_files();
        let expanded = HashSet::from(["src".to_owned()]);
        let rows = review_diff_tree_rows(&files, &expanded, "");

        assert!(rows.contains(&ReviewDiffTreeRow::Directory {
            path: "src/app".into(),
            name: "app".into(),
            depth: 1,
            expanded: false,
        }));
        assert!(rows.contains(&ReviewDiffTreeRow::File {
            file_index: 3,
            depth: 1,
        }));
        assert!(!rows.iter().any(|row| {
            matches!(
                row,
                ReviewDiffTreeRow::File { file_index, .. } if *file_index == 1 || *file_index == 2
            )
        }));
    }

    #[test]
    fn review_tree_filter_reveals_matching_path_and_ancestors() {
        let rows = review_diff_tree_rows(&review_files(), &HashSet::new(), "RUNTIME");
        assert_eq!(
            rows,
            vec![
                ReviewDiffTreeRow::Directory {
                    path: "src".into(),
                    name: "src".into(),
                    depth: 0,
                    expanded: true,
                },
                ReviewDiffTreeRow::Directory {
                    path: "src/app".into(),
                    name: "app".into(),
                    depth: 1,
                    expanded: true,
                },
                ReviewDiffTreeRow::File {
                    file_index: 1,
                    depth: 2,
                },
            ]
        );
    }

    #[test]
    fn review_render_path_only_reads_the_in_memory_snapshot() {
        let source = include_str!("right_panel.rs");
        let start = source
            .find("\n    fn render_right_panel_diff(")
            .expect("review render fn");
        let body = &source[start + 1..];
        let end = body
            .find("\n    fn render_right_panel_empty_message(")
            .expect("review render end");
        let body = &body[..end];

        for forbidden in [
            "Command::new",
            "std::fs::",
            "review_diff::collect",
            "capture_worktree_commit",
        ] {
            assert!(
                !body.contains(forbidden),
                "Review rendering must not call `{forbidden}`; prepare it in refresh_right_panel_diff"
            );
        }
    }

    /// A wrapped diff line must grow its row rather than be clipped by it.
    /// Both the panel's own rows and the shared code row have to hold this,
    /// and the shared one is also what the transcript's diff paints with.
    #[test]
    fn diff_text_rows_soft_wrap() {
        let source = include_str!("right_panel.rs");
        let panel = source
            .split_once("\n    fn render_right_panel_diff_line(")
            .expect("review diff line renderer")
            .1
            .split_once("\n    #[allow(clippy::too_many_arguments)]")
            .expect("review diff line renderer end")
            .0;
        let shared = source
            .split_once("\npub(super) fn render_diff_code_row(")
            .expect("shared diff code row")
            .1
            .split_once("\nfn review_diff_flat_text(")
            .expect("shared diff code row end")
            .0;

        for body in [panel, shared] {
            assert!(!body.contains(".whitespace_nowrap()"));
        }
        assert!(panel.matches(".whitespace_normal()").count() >= 2);
        assert!(shared.contains(".whitespace_normal()"));
        assert!(shared.contains(".min_h(px(style.row_height))"));
        assert!(!shared.contains(".h(px(style.row_height))"));
    }

    /// The render path must never reach the filesystem. This reads the source
    /// rather than the behaviour, because the cost of a regression here is a
    /// syscall per directory entry on every frame — invisible until a project
    /// is large or its volume is slow.
    #[test]
    fn the_working_tree_render_path_does_no_filesystem_work() {
        let source = include_str!("right_panel.rs");
        // Anchored on the definition's indentation so this test does not match
        // its own string literals.
        let start = source
            .find("\n    fn render_right_panel_working_tree(")
            .expect("render fn");
        let body = &source[start + 1..];
        let end = body.find("\n    fn ").unwrap_or(body.len());
        let body = &body[..end];

        for forbidden in [
            "visible_working_tree_entries",
            "read_dir",
            "std::fs::",
            "metadata(",
        ] {
            assert!(
                !body.contains(forbidden),
                "render_right_panel_working_tree must not call `{forbidden}`; \
                 walk the tree in refresh_right_panel_working_tree instead"
            );
        }
    }

    /// Same guard for the file editor, which `render_right_panel_file` reaches
    /// on every frame that draws a file tab. Opening a large file used to read
    /// it inline, so the frame that revealed the tab paid for the whole file.
    #[test]
    fn the_file_editor_render_path_does_no_filesystem_work() {
        let source = include_str!("right_panel.rs");
        let start = source
            .find("\n    fn ensure_right_panel_file_editor(")
            .expect("ensure fn");
        let body = &source[start + 1..];
        let end = body
            .find("\n    /// Reads a file into its editor")
            .unwrap_or(body.len());
        let body = &body[..end];

        for forbidden in ["read_right_panel_file(", "std::fs::", "metadata("] {
            assert!(
                !body.contains(forbidden),
                "ensure_right_panel_file_editor must not call `{forbidden}`; \
                 read the file in read_right_panel_file_into_editor instead"
            );
        }
    }

    #[test]
    fn save_skips_clean_text_and_serializes_only_requested_snapshots() {
        let mut saves = EditorSaves::default();
        assert_eq!(saves.request("a", "a"), None);
        assert!(!saves.active);
        assert_eq!(saves.request("b", "a").as_deref(), Some("b"));
        assert_eq!(saves.request("c", "a"), None);
        assert_eq!(saves.request("a", "a"), None);
        assert_eq!(saves.finish(Some("b")).as_deref(), Some("a"));
        assert!(saves.active);
        assert_eq!(saves.request("a", "b"), None);
        assert_eq!(saves.finish(Some("a")), None);
        assert!(!saves.active);
    }

    #[test]
    fn failed_save_never_retries_a_queued_edit_against_an_unknown_baseline() {
        let mut saves = EditorSaves::default();
        assert!(saves.request("b", "a").is_some());
        assert_eq!(saves.request("c", "a"), None);
        assert_eq!(saves.finish(None), None);
        assert!(!saves.active);
        assert_eq!(saves.request("d", "a").as_deref(), Some("d"));
        assert_eq!(saves.finish(Some("d")), None);
    }

    #[test]
    fn undo_survives_a_missing_save_reply_and_a_later_guarded_retry() {
        let mut saves = EditorSaves::default();
        assert!(saves.request("b", "a").is_some());
        assert_eq!(saves.request("a", "a"), None);
        assert!(saves.dirty("a", "a"));
        // The daemon might have replaced a with b before disconnecting.
        // Parking the editor must not evict the user's undo as clean text.
        assert_eq!(saves.finish(None), None);
        assert!(saves.dirty("a", "a"));
        assert_eq!(saves.request("a", "a").as_deref(), Some("a"));
        assert_eq!(saves.finish(Some("a")), None);
        assert!(!saves.dirty("a", "a"));
    }

    #[test]
    fn reconnect_drops_the_queue_but_preserves_an_unconfirmed_undo() {
        let mut saves = EditorSaves::default();
        assert!(saves.request("changed", "disk").is_some());
        assert!(saves.request("queued", "disk").is_none());
        saves.disconnect();
        assert!(saves.dirty("disk", "disk"));
        assert_eq!(saves.request("disk", "disk").as_deref(), Some("disk"));
        assert_eq!(saves.finish(Some("disk")), None);
        saves.disconnect();
        assert!(!saves.dirty("disk", "disk"));
    }

    #[test]
    fn clean_editor_cache_excludes_closed_files_and_keeps_the_active_file() {
        let mut tabs = (0..50)
            .map(|i| RightPanelSurface::File(format!("file-{i}")))
            .collect::<Vec<_>>();
        tabs.push(RightPanelSurface::Files);
        let keep = cached_editor_paths(&tabs, Some("selected"), Some("file-0"));
        assert_eq!(keep.len(), MAX_CACHED_EDITORS);
        assert!(keep.contains("file-0"));
        assert!(keep.contains("selected"));
        let keep = cached_editor_paths(&tabs[..2], Some("selected"), Some("file-1"));
        assert_eq!(keep, HashSet::from(["file-0", "file-1"]));
        assert!(cached_editor_paths(&[], Some("selected"), None).is_empty());
    }

    #[test]
    fn closing_one_of_two_views_must_not_discard_a_shared_editor() {
        let tabs = [
            RightPanelSurface::Files,
            RightPanelSurface::File("a".into()),
        ];
        assert_eq!(last_file_tab_path(&tabs, Some("a"), 0), None);
        assert_eq!(last_file_tab_path(&tabs, Some("a"), 1), None);
        assert_eq!(last_file_tab_path(&tabs, Some("b"), 0), Some("b"));
        assert_eq!(last_file_tab_path(&tabs, Some("b"), 1), Some("a"));
        assert_eq!(last_file_tab_path(&tabs, None, 0), None);
        assert_eq!(last_file_tab_path(&tabs, None, 2), None);
    }

    #[test]
    fn working_tree_only_descends_into_expanded_directories() {
        let root = std::env::temp_dir().join(format!("launcher-working-tree-{}", Uuid::new_v4()));
        std::fs::create_dir_all(root.join("src/nested")).unwrap();
        std::fs::create_dir_all(root.join(".git")).unwrap();
        std::fs::write(root.join("src/main.rs"), "fn main() {}\n").unwrap();
        std::fs::write(root.join("README.md"), "# Launcher\n").unwrap();

        let collapsed = visible_working_tree_entries(&root, &HashSet::new());
        assert_eq!(
            collapsed
                .iter()
                .map(|entry| entry.relative_path.clone())
                .collect::<Vec<_>>(),
            vec!["src".to_owned(), "README.md".to_owned()]
        );

        let expanded = HashSet::from([root.join("src")]);
        let visible = visible_working_tree_entries(&root, &expanded);
        use TreeNavigation::{Activate, Move};
        assert_eq!(
            working_tree_navigation(&collapsed, 0, "right"),
            Some(Activate(0))
        );
        assert_eq!(working_tree_navigation(&visible, 0, "right"), Some(Move(1)));
        assert_eq!(working_tree_navigation(&visible, 2, "left"), Some(Move(0)));
        assert_eq!(
            working_tree_navigation(&visible, 0, "left"),
            Some(Activate(0))
        );
        assert_eq!(working_tree_navigation(&visible, 2, "right"), None);
        assert_eq!(
            working_tree_navigation(&visible, 2, "enter"),
            Some(Activate(2))
        );
        assert_eq!(working_tree_navigation(&[], 0, "down"), None);
        let nested = Path::new("src")
            .join("nested")
            .to_string_lossy()
            .into_owned();
        let main_rs = Path::new("src")
            .join("main.rs")
            .to_string_lossy()
            .into_owned();
        assert_eq!(
            visible
                .iter()
                .map(|entry| (entry.relative_path.clone(), entry.depth))
                .collect::<Vec<_>>(),
            vec![
                ("src".to_owned(), 0),
                (nested, 1),
                (main_rs, 1),
                ("README.md".to_owned(), 0)
            ]
        );

        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn file_highlighter_language_follows_file_name_and_extension() {
        assert_eq!(file_highlighter_language("src/app.rs"), "rust");
        assert_eq!(file_highlighter_language("ui/panel.tsx"), "tsx");
        assert_eq!(file_highlighter_language("Sources/App.swift"), "swift");
        assert_eq!(file_highlighter_language("Makefile"), "make");
        assert_eq!(file_highlighter_language("src/native.hpp"), "cpp");
        assert_eq!(file_highlighter_language("LICENSE"), "text");

        for (path, expected_language) in [
            ("bun.lock", "json"),
            ("package-lock.json", "json"),
            ("deno.lock", "json"),
            ("composer.lock", "json"),
            ("Pipfile.lock", "json"),
            ("Package.resolved", "json"),
            ("Cargo.lock", "toml"),
            ("uv.lock", "toml"),
            ("poetry.lock", "toml"),
            ("pnpm-lock.yaml", "yaml"),
            ("yarn.lock", "yaml"),
            ("Podfile.lock", "yaml"),
            ("Gemfile.lock", "yaml"),
            ("mix.lock", "elixir"),
        ] {
            assert_eq!(file_highlighter_language(path), expected_language, "{path}");
        }
    }

    /// The editor colours code with the in-house lexer, so what matters is that
    /// the names `file_highlighter_language` produces are ones the lexer knows.
    /// The few it does not are listed here deliberately: they render as plain
    /// monospace rather than silently looking broken.
    #[test]
    fn mapped_languages_resolve_in_the_in_house_lexer() {
        use crate::md::highlight::{Lang, lang_for_tag};

        for (language, expected) in [
            ("rust", Some(Lang::Rust)),
            ("tsx", Some(Lang::Script)),
            ("swift", Some(Lang::Swift)),
            ("json", Some(Lang::Json)),
            ("toml", Some(Lang::Toml)),
            ("yaml", Some(Lang::Yaml)),
            ("make", Some(Lang::Shell)),
            ("cpp", Some(Lang::C)),
            ("markdown", Some(Lang::Markdown)),
            ("elixir", Some(Lang::Elixir)),
            // Plain text falls back to unhighlighted monospace.
            ("text", None),
        ] {
            assert_eq!(lang_for_tag(language), expected, "{language}");
        }
    }

    #[test]
    fn the_editor_lexer_colours_code_it_recognises() {
        use crate::md::highlight::{Carry, Lang, TokenClass, tokenize_line};

        let line = r#"export function Card({ title }: { title: string }) {"#;
        let spans = tokenize_line(Lang::Script, line, Carry::None)
            .0
            .into_iter()
            .map(|token| (&line[token.range], token.class))
            .collect::<Vec<_>>();

        assert!(spans.contains(&("export", TokenClass::Keyword)));
        assert!(spans.contains(&("function", TokenClass::Keyword)));
        assert!(spans.contains(&("Card", TokenClass::Function)));
    }

    #[test]
    fn working_tree_file_icons_follow_names_and_extensions() {
        assert_eq!(file_icon_for_name("main.rs"), "icons/file-types/rust.svg");
        assert_eq!(
            file_icon_for_name("Panel.tsx"),
            "icons/file-types/react.svg"
        );
        assert_eq!(
            file_icon_for_name("README.md"),
            "icons/file-types/readme.svg"
        );
        assert_eq!(
            file_icon_for_name("Dockerfile.dev"),
            "icons/file-types/docker.svg"
        );
        assert_eq!(file_icon_for_name("bun.lock"), "icons/file-types/bun.svg");
        assert_eq!(
            file_icon_for_name("pnpm-lock.yaml"),
            "icons/file-types/pnpm.svg"
        );
        assert_eq!(
            file_icon_for_name("vite.config.ts"),
            "icons/file-types/vite.svg"
        );
        assert_eq!(
            file_icon_for_name("unknown.data"),
            "icons/file-types/file.svg"
        );
    }

    #[test]
    fn files_tab_uses_the_selected_file_name_and_icon() {
        let files = RightPanelSurface::Files;
        assert_eq!(right_panel_tab_label(&files, None), "Files");
        assert_eq!(
            right_panel_tab_label(&files, Some("packages/desktop/bun.lock")),
            "bun.lock"
        );
        assert_eq!(
            right_panel_tab_icon(&files, Some("packages/desktop/bun.lock")),
            "icons/file-types/bun.svg"
        );

        let file = RightPanelSurface::File("src/main.rs".into());
        assert_eq!(right_panel_tab_label(&file, None), "main.rs");
        assert_eq!(
            right_panel_tab_icon(&file, None),
            "icons/file-types/rust.svg"
        );
    }

    #[test]
    fn right_panel_tab_titles_stay_on_one_line() {
        let source = include_str!("right_panel.rs");
        let header = source
            .split_once("\n    fn render_right_panel_header(")
            .expect("right panel header renderer")
            .1
            .split_once("\n    fn render_right_panel_chooser(")
            .expect("right panel header renderer end")
            .0;

        assert!(header.contains(".truncate()"));
        assert!(!header.contains(".line_clamp(1)"));

        let background = RightPanelSurface::BackgroundWork {
            key: BackgroundWorkKey::new(BackgroundWorkKind::Process, "process-1"),
            title: "node -e '\n  const value = 1'".into(),
        };
        assert_eq!(
            right_panel_tab_label(&background, None),
            "node -e ' const value = 1'"
        );
    }

    #[test]
    fn plain_folders_keep_non_git_tools_and_their_focus_slots() {
        use PanelTool::*;
        assert!(matches!(
            PanelTool::available(false).collect::<Vec<_>>().as_slice(),
            [(0, Files), (2, Terminal), (3, Browser)]
        ));
        assert!(matches!(
            PanelTool::available(true).collect::<Vec<_>>().as_slice(),
            [(0, Files), (1, Review), (2, Terminal), (3, Browser)]
        ));
    }

    #[test]
    fn only_reuses_single_instance_surface_tabs() {
        let browser = RightPanelSurface::new_browser();
        let terminal = RightPanelSurface::new_terminal();
        let background = RightPanelSurface::BackgroundWork {
            key: BackgroundWorkKey::new(BackgroundWorkKind::Process, "process-1"),
            title: "Process one".into(),
        };
        let surfaces = vec![
            browser,
            terminal,
            background,
            RightPanelSurface::Files,
            RightPanelSurface::Diff,
        ];

        assert_eq!(
            reusable_surface_index(&surfaces, &RightPanelSurface::new_browser()),
            None
        );
        assert_eq!(
            reusable_surface_index(&surfaces, &RightPanelSurface::new_terminal()),
            None
        );
        assert_eq!(
            reusable_surface_index(
                &surfaces,
                &RightPanelSurface::BackgroundWork {
                    key: BackgroundWorkKey::new(BackgroundWorkKind::Process, "process-1"),
                    title: "Renamed process".into(),
                },
            ),
            Some(2)
        );
        assert_eq!(
            reusable_surface_index(&surfaces, &RightPanelSurface::Files),
            Some(3)
        );
        assert_eq!(
            reusable_surface_index(&surfaces, &RightPanelSurface::Diff),
            Some(4)
        );
    }

    #[test]
    fn unsaved_files_match_nested_repositories_with_the_host_separator() {
        let workspace = Path::new(r"C:\work");
        let repo = Path::new(r"C:\work\repo");
        assert!(host_file_matches(workspace, r"repo\src\file", repo, None));
        assert!(host_file_matches(
            workspace,
            r"repo\src\file",
            repo,
            Some("src/file")
        ));
        assert!(!host_file_matches(workspace, r"repo2\src\file", repo, None));
        assert!(!host_file_matches(
            workspace,
            r"repo\src\file",
            repo,
            Some("src")
        ));
        let unix = Path::new("/work");
        assert!(!host_file_matches(
            unix,
            r"repo\file",
            Path::new("/work/repo"),
            None
        ));
    }

    #[test]
    fn tree_and_review_discovery_do_not_coalesce_identical_roots_across_servers() {
        let a = PanelWorkspace {
            server: ServerKey::new(),
            root: "checkout".into(),
        };
        let b = PanelWorkspace {
            server: ServerKey::new(),
            root: a.root.clone(),
        };
        let mut requests = DiscoveryRequests::new();
        let mut trees = QueryCache::new(4);
        let Query::Missing(first) = requests.read(&mut trees, &a) else {
            panic!()
        };
        let Query::Missing(second) = requests.read(&mut trees, &b) else {
            panic!()
        };
        assert!(trees.fulfill(second, "server B"));
        assert!(trees.fulfill(first, "server A"));
        assert_eq!(trees.peek(&a).as_deref(), Some(&"server A"));
        assert_eq!(trees.peek(&b).as_deref(), Some(&"server B"));
        assert_ne!(
            ReviewTarget::new(a.server, a.root, None, ReviewDiffSource::Staged),
            ReviewTarget::new(b.server, b.root, None, ReviewDiffSource::Staged)
        );
    }

    #[test]
    fn review_targets_separate_checkouts() {
        let staged = ReviewTarget::new(
            ServerKey::LOCAL,
            "project".into(),
            Some("project/child".into()),
            ReviewDiffSource::Staged,
        );
        assert_eq!(
            staged.repository.as_deref(),
            Some(Path::new("project/child"))
        );
        assert_ne!(
            staged,
            ReviewTarget::new(
                ServerKey::LOCAL,
                "project".into(),
                Some("project".into()),
                ReviewDiffSource::Staged
            )
        );
    }

    #[test]
    fn closing_a_tab_preserves_overview_or_selects_a_neighbor() {
        assert_eq!(active_tab_after_close(None, 0, 2), None);
        assert_eq!(active_tab_after_close(Some(0), 0, 0), None);
        assert_eq!(active_tab_after_close(Some(0), 0, 2), Some(0));
        assert_eq!(active_tab_after_close(Some(1), 1, 2), Some(0));
        assert_eq!(active_tab_after_close(Some(2), 0, 2), Some(1));
        assert_eq!(active_tab_after_close(Some(0), 1, 2), Some(0));
    }

    #[test]
    fn right_panel_state_isolated_by_session() {
        let session_with_terminal = PanelSession {
            server: ServerKey::LOCAL,
            session_id: Uuid::new_v4(),
        };
        let other_session = PanelSession {
            server: ServerKey::LOCAL,
            session_id: Uuid::new_v4(),
        };
        let terminal_id = Uuid::new_v4();
        let mut states = HashMap::new();
        let mut terminal_state = RightPanelSessionState::empty(true);
        terminal_state.surfaces = vec![RightPanelSurface::Terminal(terminal_id)];
        terminal_state.active_surface = Some(0);
        terminal_state.review_width = Some(612.0);
        let target = ReviewTarget::new(
            ServerKey::LOCAL,
            "app".into(),
            Some("app/child".into()),
            ReviewDiffSource::Staged,
        );
        terminal_state.diff_target = target.clone();
        terminal_state.file_tree_width = 248.0;
        states.insert(session_with_terminal, terminal_state);

        // Cloned stores may contain the exact same task and paths.
        let other_server = PanelSession {
            server: ServerKey::new(),
            ..session_with_terminal
        };
        let isolated = RightPanelSessionState::take_or_closed(&mut states, other_server);
        assert!(!isolated.visible && isolated.surfaces.is_empty());
        assert_eq!(isolated.diff_target, ReviewTarget::default());
        let other_state = RightPanelSessionState::take_or_closed(&mut states, other_session);
        assert!(!other_state.visible);
        assert_eq!(other_state.review_width, None);
        assert_eq!(other_state.diff_target, ReviewTarget::default());
        assert!(other_state.surfaces.is_empty());
        assert_eq!(other_state.active_surface, None);
        assert_eq!(other_state.file_tree_width, DEFAULT_FILE_TREE_WIDTH);

        let restored = RightPanelSessionState::take_or_closed(&mut states, session_with_terminal);
        assert!(restored.visible);
        assert_eq!(restored.review_width, Some(612.0));
        assert_eq!(restored.diff_target, target);
        assert_eq!(
            restored.surfaces,
            vec![RightPanelSurface::Terminal(terminal_id)]
        );
        assert_eq!(restored.active_surface, Some(0));
        assert_eq!(restored.file_tree_width, 248.0);
    }

    #[test]
    fn browser_eviction_suspends_least_recently_used_inactive_tabs() {
        let a = Uuid::from_u128(1);
        let b = Uuid::from_u128(2);
        let c = Uuid::from_u128(3);
        let d = Uuid::from_u128(4);

        // At or below the cap nothing is evicted.
        assert!(select_browser_eviction_victims(&[(a, 1), (b, 2)], Some(b), 2).is_empty());

        // Above the cap, only the oldest inactive tabs are evicted.
        assert_eq!(
            select_browser_eviction_victims(&[(a, 1), (b, 2), (c, 3)], Some(c), 2),
            vec![a]
        );
        assert_eq!(
            select_browser_eviction_victims(&[(a, 1), (b, 5), (c, 2), (d, 4)], Some(b), 2),
            vec![a, c]
        );

        // The active browser is never evicted even if its recorded timestamp is oldest.
        assert_eq!(
            select_browser_eviction_victims(&[(a, 1), (b, 2), (c, 3)], Some(a), 2),
            vec![b]
        );
    }

    #[test]
    fn selected_tab_offset_clears_fade_overlays() {
        assert_eq!(
            fade_safe_tab_offset(
                px(-100.0),
                px(300.0),
                px(90.0),
                px(190.0),
                px(0.0),
                px(300.0),
            ),
            px(-66.0)
        );
        assert_eq!(
            fade_safe_tab_offset(
                px(-100.0),
                px(324.0),
                px(300.0),
                px(400.0),
                px(0.0),
                px(300.0),
            ),
            px(-124.0)
        );
        assert_eq!(
            fade_safe_tab_offset(px(0.0), px(0.0), px(0.0), px(100.0), px(0.0), px(300.0),),
            px(0.0)
        );
    }
}

impl Launcher {
    pub(super) fn open_transcript_link(&mut self, target: &str, cx: &mut Context<Self>) -> bool {
        self.open_host_link_from(self.server.applied_connection(), target, None, cx)
    }

    pub(super) fn open_host_link_from(
        &mut self,
        source: server::Connection,
        target: &str,
        base: Option<PathBuf>,
        cx: &mut Context<Self>,
    ) -> bool {
        if md::host::external(target) {
            return false;
        }
        if self.open_host_preview(&source, target, cx) {
            return true;
        }
        if let Some(url) = md::host::bare_preview(target) {
            return self.open_host_preview(&source, url.as_str(), cx);
        }
        let Some(target) = md::host::file_target(target) else {
            self.show_warning_toast(tr!("files.link_unsupported"));
            cx.notify();
            return true;
        };
        self.resolve_host_target(source, target, base, false, cx);
        true
    }

    pub(super) fn open_activity_file(&mut self, path: &str, cx: &mut Context<Self>) {
        // A tool result contains a filesystem name, not a Markdown URL.
        // Keep literal percent escapes and line-looking suffixes unchanged.
        self.resolve_host_target(
            self.server.applied_connection(),
            md::host::FileTarget {
                path: path.into(),
                location: None,
            },
            None,
            false,
            cx,
        );
    }

    pub(super) fn browse_host_files(&mut self, path: Option<PathBuf>, cx: &mut Context<Self>) {
        self.pick_host_path(HostPickerMode::File, path, cx, |this, path, cx| {
            this.resolve_host_target(
                this.server.applied_connection(),
                md::host::FileTarget {
                    path,
                    location: None,
                },
                None,
                false,
                cx,
            );
        });
    }

    /// Resolve once on the same daemon as the active task. Never send host
    /// paths to the OS, including missing, disallowed and out-of-root paths.
    fn resolve_host_target(
        &mut self,
        source: server::Connection,
        target: md::host::FileTarget,
        base: Option<PathBuf>,
        download: bool,
        cx: &mut Context<Self>,
    ) {
        use launcher_client::{WorkspaceClient, WorkspaceOperation, WorkspaceResult};
        let (Some(root), Some(session)) = (
            self.selected_workspace_path().map(Path::to_owned),
            self.selected_panel_session(),
        ) else {
            self.show_warning_toast(tr!("files.no_project_is_open"));
            cx.notify();
            return;
        };
        if !self.server.accepts(&source) {
            return;
        }
        if !source
            .client
            .daemon_info()
            .capabilities
            .iter()
            .any(|c| c == "hostWorkspace")
        {
            self.show_warning_toast(tr!("file_picker.unsupported"));
            cx.notify();
            return;
        }
        self.host_navigation = self.host_navigation.wrapping_add(1);
        let request = self.host_navigation;
        let op = WorkspaceOperation::ResolveResource {
            root: root.clone(),
            base,
            path: target.path,
            image: false,
        };
        let workspace = WorkspaceClient::new(source.client.clone());
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { workspace.request(op) })
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.host_navigation != request
                    || this.selected_panel_session() != Some(session)
                    || this.selected_workspace_path() != Some(root.as_path())
                    || !this.server.accepts(&source)
                {
                    return;
                }
                match result {
                    Ok(WorkspaceResult::Resource {
                        path,
                        relative_path,
                        is_dir,
                        ..
                    }) => {
                        if download {
                            this.download_host_path(path, cx);
                        } else if is_dir {
                            this.browse_host_files(Some(path), cx);
                        } else {
                            let relative_path = relative_path.to_string_lossy().into_owned();
                            this.host_location = target.location.map(|(line, column)| {
                                (session, relative_path.clone(), line, column)
                            });
                            // A line reference requests source for this file only.
                            this.host_source =
                                target.location.map(|_| (session, relative_path.clone()));
                            this.active_page = None;
                            this.open_right_panel_surface(RightPanelSurface::Files, cx);
                            this.open_right_panel_file(relative_path, cx);
                        }
                    }
                    Err(error) => this
                        .show_warning_toast(tr!("files.unable_to_edit", error = error.to_string())),
                    _ => this.show_warning_toast(tr!("file_picker.unsupported")),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn panel_session(&self, session_id: Uuid) -> PanelSession {
        PanelSession {
            server: self.server.key(),
            session_id,
        }
    }

    pub(super) fn selected_panel_session(&self) -> Option<PanelSession> {
        self.server
            .state
            .selected_session
            .map(|id| self.panel_session(id))
    }

    pub(super) fn store_selected_right_panel_state(&mut self) {
        let Some(session_id) = self.selected_panel_session() else {
            return;
        };
        // Park only unsaved text. Tabs still remember their paths, so a clean
        // editor is recreated from the current workspace when next shown.
        self.right_panel_file_editors
            .retain(|_, editor| editor.dirty);
        let state = self.take_active_right_panel_state();
        self.right_panel_session_states.insert(session_id, state);
    }

    pub(super) fn restore_right_panel_state(&mut self, session_id: Uuid, cx: &mut Context<Self>) {
        let session = self.panel_session(session_id);
        let state =
            RightPanelSessionState::take_or_closed(&mut self.right_panel_session_states, session);
        self.replace_active_right_panel_state(state);
        self.right_panel_diff_filter
            .update(cx, |input, cx| input.clear(cx));
        self.sync_right_panel_diff_tree_rows(cx);
        // The find bar pointed into the editors that were just swapped out;
        // its match list means nothing here, and restored editors may carry
        // washes stored mid-search.
        self.reset_file_search_for_session(cx);
        self.device.edit().right_panel_visible = self.right_panel_visible;
        self.refresh_workspace_surfaces(cx);
        self.ensure_right_panel_terminals(cx);
        self.retain_right_panel_browsers();
        if self.right_panel_visible {
            self.request_active_terminal_focus();
            self.request_active_browser_focus();
        }
    }

    pub(super) fn remove_right_panel_session_state(&mut self, session_id: Uuid) {
        let state = if self.server.state.selected_session == Some(session_id) {
            self.dismiss_commit_dialog();
            let state = self.take_active_right_panel_state();
            self.replace_active_right_panel_state(RightPanelSessionState::empty(false));
            Some(state)
        } else {
            let session = self.panel_session(session_id);
            self.right_panel_session_states.remove(&session)
        };
        if let Some(state) = state {
            for surface in &state.surfaces {
                if let Some(terminal_id) = surface.terminal_id() {
                    self.server.directory_terminals.clear();
                    self.right_panel_terminals.remove(&terminal_id);
                }
                if let Some(browser_id) = surface.browser_id() {
                    self.remove_right_panel_browser(browser_id);
                }
            }
        }
    }

    fn take_active_right_panel_state(&mut self) -> RightPanelSessionState {
        RightPanelSessionState {
            visible: self.right_panel_visible,
            surfaces: std::mem::take(&mut self.right_panel_surfaces),
            active_surface: self.right_panel_active_surface.take(),
            review_width: self.right_panel_review_width.take(),
            tabs_scroll_handle: std::mem::replace(
                &mut self.right_panel_tabs_scroll_handle,
                ScrollHandle::new(),
            ),
            pending_tab_reveal: self.right_panel_pending_tab_reveal.take(),
            expanded_paths: std::mem::take(&mut self.right_panel_expanded_paths),
            files_selected_path: self.right_panel_files_selected_path.take(),
            file_tree_width: self.right_panel_file_tree_width,
            file_editors: std::mem::take(&mut self.right_panel_file_editors),
            diff_target: std::mem::take(&mut self.right_panel_diff_target),
            diff_snapshot: self.right_panel_diff_snapshot.take(),
            diff_selected_file: self.right_panel_diff_selected_file.take(),
            diff_expanded_paths: std::mem::take(&mut self.right_panel_diff_expanded_paths),
        }
    }

    fn replace_active_right_panel_state(&mut self, state: RightPanelSessionState) {
        self.right_panel_visible = state.visible;
        self.right_panel_surfaces = state.surfaces;
        self.right_panel_active_surface = state.active_surface;
        self.right_panel_review_width = state.review_width;
        self.right_panel_tabs_scroll_handle = state.tabs_scroll_handle;
        self.right_panel_pending_tab_reveal = state.pending_tab_reveal;
        self.right_panel_expanded_paths = state.expanded_paths;
        self.clear_file_preview();
        self.right_panel_tree_workspace = None;
        self.right_panel_working_tree = Arc::default();
        self.right_panel_files_list.reset(0);
        self.right_panel_files_cursor = 0;
        self.right_panel_files_selected_path = state.files_selected_path;
        self.right_panel_file_tree_width = state.file_tree_width;
        self.right_panel_file_editors = state.file_editors;
        self.right_panel_diff_generation = self.right_panel_diff_generation.wrapping_add(1);
        self.right_panel_diff_selection.clear();
        self.right_panel_diff_target = state.diff_target;
        self.right_panel_diff_snapshot = state.diff_snapshot;
        self.right_panel_diff_loading = false;
        self.right_panel_diff_error = None;
        self.right_panel_diff_selected_file = state.diff_selected_file;
        self.right_panel_diff_expanded_paths = state.diff_expanded_paths;
        self.right_panel_diff_tree_cursor = None;
        self.right_panel_diff_tree_rows.borrow_mut().clear();
        self.right_panel_diff_tree_list_state.reset(0);
        let line_count = self
            .right_panel_diff_snapshot
            .as_ref()
            .map_or(0, |snapshot| snapshot.lines.len());
        self.right_panel_diff_list_state.reset(line_count);
    }

    fn reveal_right_panel_tab(&mut self, index: usize) {
        self.right_panel_pending_tab_reveal = Some(index);
        self.right_panel_tabs_scroll_handle.scroll_to_item(index);
    }

    pub(super) fn active_right_panel_surface(&self) -> Option<&RightPanelSurface> {
        self.right_panel_active_surface
            .and_then(|index| self.right_panel_surfaces.get(index))
    }

    pub(super) fn request_active_terminal_focus(&mut self) {
        self.right_panel_pending_terminal_focus = self
            .active_right_panel_surface()
            .and_then(RightPanelSurface::terminal_id);
    }

    pub(super) fn request_active_browser_focus(&mut self) {
        self.right_panel_pending_browser_focus = self
            .active_right_panel_surface()
            .and_then(RightPanelSurface::browser_id);
    }

    /// The file the active editor surface is showing, whether via a File tab
    /// or the Files browser's selection. Callers check panel visibility.
    pub(super) fn visible_right_panel_file_path(&self) -> Option<String> {
        self.active_right_panel_surface()?
            .editor_path(self.right_panel_files_selected_path.as_deref())
            .map(str::to_owned)
    }

    fn right_panel_file_is_dirty(&self, relative_path: &str) -> bool {
        self.right_panel_file_editors
            .get(relative_path)
            .is_some_and(|editor| editor.dirty)
    }

    /// Retain dirty editors even if their tab was closed. Keep a bounded set
    /// of open clean editors, reserving a slot for the active file before its
    /// first render creates it.
    fn prune_right_panel_file_editors(&mut self) {
        let active = self.visible_right_panel_file_path();
        let keep = cached_editor_paths(
            &self.right_panel_surfaces,
            self.right_panel_files_selected_path.as_deref(),
            active.as_deref(),
        );
        self.right_panel_file_editors
            .retain(|path, editor| editor.dirty || keep.contains(path.as_str()));
    }

    /// A checkout may also be open in another task, or be a nested repository
    /// in this task. Check editors at activation time, not in each painted row.
    fn unsaved_workspace_files(&self) -> impl Iterator<Item = (&Path, &str)> {
        let source = self.server.applied_connection();
        let key = source.key();
        self.right_panel_file_editors
            .iter()
            .chain(
                self.right_panel_session_states
                    .iter()
                    .filter(move |(session, _)| session.server == key)
                    .flat_map(|(_, panel)| &panel.file_editors),
            )
            .filter(move |(_, editor)| editor.dirty && editor.on_connection(&source))
            .filter_map(|(path, editor)| Some((editor.workspace.as_deref()?, path.as_str())))
    }

    pub(super) fn repository_has_unsaved_files(&self, root: &Path) -> bool {
        self.unsaved_workspace_files().any(|(workspace, path)| {
            self.repository_root(workspace) == root
                || host_file_matches(workspace, path, root, None)
        })
    }

    pub(super) fn repository_file_has_unsaved_edits(
        &self,
        root: &Path,
        relative_path: &str,
    ) -> bool {
        self.unsaved_workspace_files()
            .any(|(workspace, path)| host_file_matches(workspace, path, root, Some(relative_path)))
    }

    fn right_panel_surface_is_dirty(&self, surface: &RightPanelSurface) -> bool {
        match surface {
            RightPanelSurface::Files => self
                .right_panel_files_selected_path
                .as_deref()
                .is_some_and(|path| self.right_panel_file_is_dirty(path)),
            RightPanelSurface::File(path) => self.right_panel_file_is_dirty(path),
            _ => false,
        }
    }

    fn ensure_initial_right_panel_file_editor_width(&mut self) {
        if self.right_panel_file_editors.is_empty() {
            self.right_panel_width = widened_panel_width_for_file_editor(
                self.right_panel_width,
                self.right_panel_file_tree_width,
            );
        }
    }

    pub(super) fn open_right_panel_surface(
        &mut self,
        surface: RightPanelSurface,
        cx: &mut Context<Self>,
    ) {
        if surface == RightPanelSurface::Diff && !self.can_review_workspace() {
            return;
        }
        let reusable_index = reusable_surface_index(&self.right_panel_surfaces, &surface);
        if matches!(&surface, RightPanelSurface::File(_)) {
            self.ensure_initial_right_panel_file_editor_width();
        }
        if let Some(terminal_id) = surface.terminal_id() {
            self.ensure_right_panel_terminal(terminal_id, cx);
        }
        // Browser views are created on the surface's first render, which has
        // the `Window` their webview must attach to.
        let index = match reusable_index {
            Some(index) => index,
            None => {
                self.right_panel_surfaces.push(surface);
                self.right_panel_surfaces.len() - 1
            }
        };
        self.right_panel_active_surface = Some(index);
        self.prune_right_panel_file_editors();
        // A newly revealed panel refreshes in set_right_panel_visible.
        if self.right_panel_visible {
            self.refresh_workspace_surfaces(cx);
        }
        self.reveal_right_panel_tab(index);
        self.request_active_terminal_focus();
        self.request_active_browser_focus();
        self.set_right_panel_visible(true, cx);
        cx.notify();
    }

    pub(super) fn open_or_focus_right_panel_terminal(&mut self, cx: &mut Context<Self>) {
        if let Some(active) = self.right_panel_active_surface
            && let Some(terminal_id) = self
                .right_panel_surfaces
                .get(active)
                .and_then(RightPanelSurface::terminal_id)
        {
            self.ensure_right_panel_terminal(terminal_id, cx);
            self.reveal_right_panel_tab(active);
            self.request_active_terminal_focus();
            self.request_active_browser_focus();
            self.set_right_panel_visible(true, cx);
            cx.notify();
            return;
        }
        if let Some(index) = self
            .right_panel_surfaces
            .iter()
            .position(|surface| surface.terminal_id().is_some())
        {
            if let Some(terminal_id) = self.right_panel_surfaces[index].terminal_id() {
                self.ensure_right_panel_terminal(terminal_id, cx);
            }
            self.right_panel_active_surface = Some(index);
            self.reveal_right_panel_tab(index);
            self.request_active_terminal_focus();
            self.request_active_browser_focus();
            self.set_right_panel_visible(true, cx);
            cx.notify();
        } else {
            self.open_right_panel_surface(RightPanelSurface::new_terminal(), cx);
        }
    }

    fn open_right_panel_file(&mut self, relative_path: String, cx: &mut Context<Self>) {
        self.ensure_initial_right_panel_file_editor_width();
        let Some(active) = self.right_panel_active_surface else {
            self.open_right_panel_surface(RightPanelSurface::File(relative_path), cx);
            return;
        };
        match self.right_panel_surfaces.get(active).cloned() {
            Some(RightPanelSurface::Files) => {
                let dirty_file_would_be_replaced = self
                    .right_panel_files_selected_path
                    .as_deref()
                    .is_some_and(|current_path| {
                        current_path != relative_path
                            && self.right_panel_file_is_dirty(current_path)
                    });
                if dirty_file_would_be_replaced {
                    self.open_right_panel_surface(RightPanelSurface::File(relative_path), cx);
                    return;
                }

                self.right_panel_files_selected_path = Some(relative_path);
                self.prune_right_panel_file_editors();
                self.reload_clean_right_panel_file_editors(cx);
                self.set_right_panel_visible(true, cx);
                cx.notify();
            }
            Some(RightPanelSurface::File(current_path)) => {
                if current_path == relative_path {
                    return;
                }
                if self.right_panel_file_is_dirty(&current_path) {
                    self.open_right_panel_surface(RightPanelSurface::File(relative_path), cx);
                    return;
                }

                let requested = RightPanelSurface::File(relative_path);
                if let Some(existing) =
                    reusable_surface_index(&self.right_panel_surfaces, &requested)
                {
                    self.right_panel_surfaces.remove(active);
                    let existing = if existing > active {
                        existing - 1
                    } else {
                        existing
                    };
                    self.right_panel_active_surface = Some(existing);
                    self.reveal_right_panel_tab(existing);
                } else {
                    self.right_panel_surfaces[active] = requested;
                    self.reveal_right_panel_tab(active);
                }
                self.prune_right_panel_file_editors();
                self.reload_clean_right_panel_file_editors(cx);
                self.set_right_panel_visible(true, cx);
                cx.notify();
            }
            _ => self.open_right_panel_surface(RightPanelSurface::File(relative_path), cx),
        }
    }

    fn request_close_right_panel_surface(
        &mut self,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(path) = last_file_tab_path(
            &self.right_panel_surfaces,
            self.right_panel_files_selected_path.as_deref(),
            index,
        )
        .filter(|path| self.right_panel_file_is_dirty(path)) else {
            self.close_right_panel_surface(index, cx);
            return;
        };
        let editor = &self.right_panel_file_editors[path];
        if editor.saves.active {
            self.show_toast(tr!("common.saving"));
            cx.notify();
            return;
        }
        let path = path.to_owned();
        let session = self.selected_panel_session();
        let id = editor.state.entity_id();
        let epoch = editor.read_epoch;
        let decision = window.prompt(
            gpui::PromptLevel::Warning,
            &tr!("files.confirm_discard", path = &path),
            None,
            &[
                gpui::PromptButton::cancel(tr!("common.cancel")),
                gpui::PromptButton::new(tr!("files.discard_and_close")),
            ],
            cx,
        );
        cx.spawn(async move |launcher, cx| {
            if decision.await != Ok(1) {
                return;
            }
            let _ = launcher.update(cx, |launcher, cx| {
                // A delayed confirmation cannot authorize deleting a new edit,
                // another session's file or the replacement tab at this index.
                if launcher.selected_panel_session() == session
                    && last_file_tab_path(
                        &launcher.right_panel_surfaces,
                        launcher.right_panel_files_selected_path.as_deref(),
                        index,
                    ) == Some(path.as_str())
                    && let Some(editor) = launcher.right_panel_file_editors.get(&path)
                    && editor.state.entity_id() == id
                    && editor.read_epoch == epoch
                    && editor.dirty
                    && !editor.saves.active
                {
                    launcher.editor_activity.changed();
                    editor.discard_local_draft(cx);
                    launcher.right_panel_file_editors.remove(&path);
                    launcher.close_right_panel_surface(index, cx);
                }
            });
        })
        .detach();
    }

    fn close_right_panel_surface(&mut self, index: usize, cx: &mut Context<Self>) {
        if index >= self.right_panel_surfaces.len() {
            return;
        }
        if let Some(terminal_id) = self.right_panel_surfaces[index].terminal_id() {
            if let Some(view) = self.right_panel_terminals.get(&terminal_id) {
                self.server.directory_terminals.invalidate(view.read(cx));
            }
            self.right_panel_terminals.remove(&terminal_id);
        }
        if let Some(browser_id) = self.right_panel_surfaces[index].browser_id() {
            self.remove_right_panel_browser(browser_id);
        }
        if self.right_panel_surfaces[index] == RightPanelSurface::SubagentHistory {
            self.close_subagent_history();
        }
        if self.right_panel_surfaces[index] == RightPanelSurface::Diff {
            self.right_panel_review_width = None;
        }
        self.right_panel_surfaces.remove(index);
        let closed_active = self.right_panel_active_surface == Some(index);
        let next = active_tab_after_close(
            self.right_panel_active_surface,
            index,
            self.right_panel_surfaces.len(),
        );
        if closed_active {
            self.select_right_panel_tab(next, cx);
        } else {
            // An inactive close moves indices without changing focus.
            self.right_panel_active_surface = next;
            self.prune_right_panel_file_editors();
            if let Some(active) = next {
                self.reveal_right_panel_tab(active);
            }
            cx.notify();
        }
    }

    fn select_right_panel_tab(&mut self, index: Option<usize>, cx: &mut Context<Self>) {
        self.right_panel_active_surface = index;
        self.prune_right_panel_file_editors();
        if let Some(active) = index {
            self.refresh_workspace_surfaces(cx);
            self.reveal_right_panel_tab(active);
        } else {
            self.right_panel_pending_tab_reveal = None;
            self.refresh_revealed_repositories();
            self.invalidate_revealed_workspace_terminals();
        }
        self.request_active_terminal_focus();
        self.request_active_browser_focus();
        cx.notify();
    }

    pub(super) fn close_window_or_right_panel_tab_action(
        &mut self,
        _: &CloseWindow,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.active_page == Some(AppPage::Terminal) {
            self.close_active_terminal_pane_or_tab(window, cx);
        } else if self.active_page.is_none() && self.right_panel_visible {
            if let Some(active) = self.right_panel_active_surface {
                self.request_close_right_panel_surface(active, window, cx);
            } else {
                self.set_right_panel_visible(false, cx);
            }
            if self.right_panel_active_surface.is_none() {
                let focus_handle = self.composer_focus(cx);
                window.focus(&focus_handle, cx);
            }
        } else {
            self.close_workbench(window, cx);
        }
    }

    pub(super) fn render_right_panel_toggle(
        &self,
        cx: &mut Context<Self>,
    ) -> gpui_component::button::Button {
        let theme = Theme::current(cx);
        let activity = self.background_activity_summary();
        let toggle = tr!("right_panel.toggle");
        let tip = if activity.is_empty() {
            toggle
        } else {
            format!("{toggle} · {activity}")
        };
        toolbar_icon_button("toggle-right-panel", "icons/panel-right.svg", theme)
            .aria_expanded(self.right_panel_visible)
            .relative()
            .when(!activity.is_empty(), |button| {
                button.child(
                    div()
                        .absolute()
                        .top(px(4.0))
                        .right(px(4.0))
                        .child(pulse_dot(5.0, theme.accent)),
                )
            })
            .track_focus(&self.transcript_control_focus("toggle-right-panel", cx))
            .tab_index(0)
            .tab_stop(true)
            .tooltip(tip)
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_activation(cx, |this, _, cx| {
                this.set_right_panel_visible(!this.right_panel_visible, cx);
            })
    }

    pub(super) fn render_right_panel(
        &mut self,
        width: f32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let theme = Theme::current(cx);
        let active_terminal_id = self
            .active_right_panel_surface()
            .and_then(RightPanelSurface::terminal_id);
        if self.right_panel_pending_terminal_focus == active_terminal_id
            && let Some(terminal_id) = active_terminal_id
            && let Some(terminal) = self.right_panel_terminals.get(&terminal_id)
        {
            let focus_handle = terminal.read(cx).focus_handle(cx);
            window.focus(&focus_handle, cx);
            self.right_panel_pending_terminal_focus = None;
        }
        let active = self.active_right_panel_surface().cloned();
        // Review needs its picker even when opened directly. In a plain
        // parent directory, discovery also enables Review in the add-tab menu.
        if self.right_panel_visible
            && active.is_some()
            && (active == Some(RightPanelSurface::Diff) || !self.workspace_has_checkout())
            && self
                .selected_session()
                .is_none_or(|session| session.detail_loaded)
        {
            self.request_workspace_repositories(cx);
        }
        if self.right_panel_visible
            && active.is_none()
            && let Some(root) = self.selected_workspace_path().map(Path::to_owned)
        {
            self.request_directory_terminals(root, cx);
        }
        let repositories = repository_card::CardSite::right_panel(
            self.selected_session(),
            self.right_panel_visible,
            active.as_ref(),
        )
        .and_then(|site| {
            let inner = width - tokens::size::WINDOW_EDGE_INSET - 2.0;
            let available = (inner - 2.0 * tokens::space::LG)
                .min(f32::from(sp(560.0).to_pixels(window.rem_size())));
            self.render_repository_card(site, available, None, window, cx)
        });
        let body = match active {
            None => self
                .render_right_panel_chooser(repositories, cx)
                .into_any_element(),
            Some(RightPanelSurface::SubagentHistory) => self.render_subagent_history(window, cx),
            Some(RightPanelSurface::BackgroundWork { key, .. }) => self
                .render_background_work_surface(&key, cx)
                .into_any_element(),
            Some(RightPanelSurface::Files) => self
                .render_right_panel_files(width, window, cx)
                .into_any_element(),
            Some(RightPanelSurface::Diff) => self
                .render_right_panel_diff(width, window, cx)
                .into_any_element(),
            Some(RightPanelSurface::Terminal(terminal_id)) => self
                .right_panel_terminals
                .get(&terminal_id)
                .cloned()
                .inspect(|_terminal| {
                    #[cfg(not(launcher_ghostty))]
                    _terminal.update(cx, |terminal, _| terminal.set_panel_width(width));
                })
                .map(IntoElement::into_any_element)
                .unwrap_or_else(|| {
                    self.render_right_panel_empty_message(
                        tr!("right_panel.terminal_unavailable"),
                        tr!("right_panel.terminal_unavailable_description"),
                        cx,
                    )
                    .into_any_element()
                }),
            Some(RightPanelSurface::File(path)) => self
                .render_right_panel_file(path, width, window, cx)
                .into_any_element(),
            Some(RightPanelSurface::Browser(browser_id)) => {
                let browser = self.ensure_right_panel_browser(browser_id, window, cx);
                if self.right_panel_slide.is_none()
                    && !browser.read(cx).needs_resume()
                    && self
                        .right_panel_pending_browser_focus
                        .take_if(|pending| *pending == browser_id)
                        .is_some()
                {
                    browser.update(cx, |view, cx| view.focus_default(window, cx));
                }
                browser.into_any_element()
            }
        };

        div()
            .id("right-panel")
            .w(px(width))
            .h_full()
            .flex_none()
            .flex()
            .flex_col()
            .min_w_0()
            .relative()
            .child(self.render_right_panel_header(window, cx))
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .pr(tokens::size::window_edge_inset())
                    .pb(tokens::size::window_edge_inset())
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .id("right-panel-floating-surface")
                            .flex_1()
                            .min_h_0()
                            .w_full()
                            .flex()
                            .flex_col()
                            .bg(theme.surface)
                            .rounded(tokens::radius::lg())
                            .border_1()
                            .border_color(theme.border)
                            .overflow_hidden()
                            .relative()
                            .child(body),
                    ),
            )
            .child(self.render_panel_resize_handle(
                "right-panel-resize-handle",
                PanelResizeTarget::RightPanel,
                cx,
            ))
    }

    fn ensure_right_panel_browser(
        &mut self,
        browser_id: Uuid,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<crate::browser::BrowserView> {
        if let Some(browser) = self.right_panel_browsers.get(&browser_id) {
            return browser.clone();
        }
        let browser = cx.new(|cx| crate::browser::BrowserView::new(window, cx));
        // Tab titles and toolbar state live on the browser entity; the panel
        // chrome re-renders when they move.
        cx.observe(&browser, |_, _, cx| cx.notify()).detach();
        let session = self.selected_panel_session();
        cx.subscribe(
            &browser,
            move |this, _, event: &crate::browser::HostNavigation, cx| {
                if this.selected_panel_session() == session
                    && this
                        .active_right_panel_surface()
                        .and_then(RightPanelSurface::browser_id)
                        == Some(browser_id)
                {
                    this.open_transcript_link(&event.0, cx);
                }
            },
        )
        .detach();
        self.right_panel_browsers
            .insert(browser_id, browser.clone());
        browser
    }

    fn remove_right_panel_browser(&mut self, browser_id: Uuid) {
        self.right_panel_browsers.remove(&browser_id);
        self.right_panel_browser_lru.remove(&browser_id);
        if self.right_panel_browser_last_active == Some(browser_id) {
            self.right_panel_browser_last_active = None;
        }
    }

    fn touch_right_panel_browser_lru(&mut self, browser_id: Uuid) {
        if self.right_panel_browser_last_active == Some(browser_id)
            && self.right_panel_browser_lru.contains_key(&browser_id)
        {
            return;
        }
        self.right_panel_browser_lru_clock = self.right_panel_browser_lru_clock.wrapping_add(1);
        self.right_panel_browser_lru
            .insert(browser_id, self.right_panel_browser_lru_clock);
        self.right_panel_browser_last_active = Some(browser_id);
    }

    /// Drop browser views whose tab no longer exists in any session.
    pub(super) fn retain_right_panel_browsers(&mut self) {
        let retained_browser_ids = self
            .right_panel_surfaces
            .iter()
            .filter_map(RightPanelSurface::browser_id)
            .chain(self.right_panel_session_states.values().flat_map(|state| {
                state
                    .surfaces
                    .iter()
                    .filter_map(RightPanelSurface::browser_id)
            }))
            .collect::<HashSet<_>>();
        self.right_panel_browsers
            .retain(|browser_id, _| retained_browser_ids.contains(browser_id));
        self.right_panel_browser_lru
            .retain(|browser_id, _| retained_browser_ids.contains(browser_id));
        if self
            .right_panel_browser_last_active
            .is_some_and(|browser_id| !retained_browser_ids.contains(&browser_id))
        {
            self.right_panel_browser_last_active = None;
        }
    }

    /// Whether any GPUI overlay that could float above the right panel is
    /// open. On Windows the native webview draws over GPUI, so while this
    /// holds the live page swaps for a frozen snapshot.
    fn any_overlay_open(&self, window: &mut Window, cx: &mut App) -> bool {
        use gpui_component::WindowExt as _;
        let kit_overlay_open = window.root::<gpui_component::Root>().is_some()
            && (window.has_active_dialog(cx) || window.has_active_sheet(cx));
        kit_overlay_open
            || self.menus.borrow().values().any(ContextMenuHandle::is_open)
            || self.selected_runtime().is_some_and(|runtime| {
                runtime.computer_use_previews.iter().any(|preview| {
                    preview.visible
                        && preview.target.is_some()
                        && preview.phase != ComputerUsePhase::AwaitingApproval
                })
            })
            || self.command_palette.is_open()
            || self.task_switcher.is_open()
            || self.commit_dialog.is_some()
            || self.goal_dialog.is_some()
            || self.host_picker.is_some()
            || self.image_preview.is_some()
            || self.composer.read(cx).context_menu_open(cx)
            || self
                .right_panel_browsers
                .values()
                .any(|browser| browser.read(cx).overlay_open(cx))
    }

    /// Once per frame, from the very top of the app's render: push down to
    /// every browser whether its native view belongs on screen, resume a
    /// suspended active tab, and evict excess background webviews by LRU. This is the
    /// single authority — tab switches, panel toggles, session switches, the
    /// settings page and overlay menus all funnel through here, so a webview
    /// can never linger over unrelated UI.
    pub(super) fn sync_native_surfaces(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.right_panel_browsers.is_empty()
            && self.right_panel_terminals.is_empty()
            && self.terminal_page.tabs.is_empty()
        {
            return;
        }
        // A Windows webview composites above the GPUI scene, so the panel's
        // clip does not apply to it: shown mid-slide it would hang over the
        // transcript at full width. Keep it down until the panel has finished
        // moving, which also spares a native frame update per slide frame.
        let active_browser = if self.active_page.is_none()
            && self.right_panel_visible
            && self.right_panel_slide.is_none()
        {
            self.active_right_panel_surface()
                .and_then(RightPanelSurface::browser_id)
        } else {
            None
        };
        if let Some(browser_id) = active_browser {
            self.touch_right_panel_browser_lru(browser_id);
            if let Some(browser) = self.right_panel_browsers.get(&browser_id).cloned()
                && browser.update(cx, |view, _| view.claim_deferred_resume())
            {
                // Never construct a native WKWebView / WebView2 synchronously
                // inside `Launcher::render`; defer creation to the post-frame
                // turn and re-verify the tab is still active before resuming.
                let launcher = cx.entity().downgrade();
                window.defer(cx, move |window, cx| {
                    let still_active = launcher
                        .update(cx, |this, _| {
                            this.active_page.is_none()
                                && this.right_panel_visible
                                && this.right_panel_slide.is_none()
                                && this
                                    .active_right_panel_surface()
                                    .and_then(RightPanelSurface::browser_id)
                                    == Some(browser_id)
                        })
                        .unwrap_or(false);
                    if still_active {
                        browser.update(cx, |view, cx| view.resume_webview(window, cx));
                    } else {
                        browser.update(cx, |view, _| view.cancel_deferred_resume());
                    }
                });
            }
        }
        let live_count = self
            .right_panel_browsers
            .values()
            .filter(|browser| browser.read(cx).has_live_webview())
            .count();
        if live_count > MAX_LIVE_BROWSER_HOSTS {
            let live_browsers = self
                .right_panel_browsers
                .iter()
                .filter(|(_, browser)| browser.read(cx).has_live_webview())
                .map(|(browser_id, _)| {
                    (
                        *browser_id,
                        self.right_panel_browser_lru
                            .get(browser_id)
                            .copied()
                            .unwrap_or(0),
                    )
                })
                .collect::<Vec<_>>();
            for victim_id in select_browser_eviction_victims(
                &live_browsers,
                active_browser,
                MAX_LIVE_BROWSER_HOSTS,
            ) {
                if let Some(browser) = self.right_panel_browsers.get(&victim_id) {
                    browser.update(cx, |view, cx| view.suspend_webview(cx));
                }
            }
        }
        // macOS composites native views beneath GPUI's content, so open menus
        // draw over them. Windows child windows draw above GPUI, so there the
        // page swaps for a snapshot while an overlay is open.
        let overlay_open = !cfg!(target_os = "macos") && self.any_overlay_open(window, cx);
        #[cfg(launcher_ghostty)]
        self.sync_terminal_visibility(window, overlay_open, cx);
        for (browser_id, browser) in &self.right_panel_browsers {
            if !browser.read(cx).has_live_webview() {
                continue;
            }
            let surface_visible = active_browser == Some(*browser_id);
            browser.update(cx, |view, cx| {
                view.sync_native_state(surface_visible, overlay_open, cx);
            });
        }
    }

    fn ensure_right_panel_terminal(&mut self, terminal_id: Uuid, cx: &mut Context<Self>) {
        let Some(working_directory) = self
            .selected_workspace_path()
            .map(std::path::Path::to_path_buf)
        else {
            self.right_panel_terminals.remove(&terminal_id);
            return;
        };
        let matches_project =
            self.right_panel_terminals
                .get(&terminal_id)
                .is_some_and(|terminal| {
                    let view = terminal.read(cx);
                    view.server_key() == self.server.key()
                        && view.working_directory() == working_directory
                });
        if !matches_project {
            let terminal = {
                // The tab keeps its focus across worktree changes. Its old
                // shell may still be live, so only reuse the UI identity.
                let focus = self
                    .right_panel_terminals
                    .get(&terminal_id)
                    .map(|previous| {
                        let view = previous.read(cx);
                        self.server.directory_terminals.invalidate(view);
                        view.focus_handle(cx)
                    });
                self.build_daemon_terminal(working_directory, None, focus, cx)
            };
            self.right_panel_terminals.insert(terminal_id, terminal);
        }
    }

    pub(super) fn ensure_right_panel_terminals(&mut self, cx: &mut Context<Self>) {
        let active_terminal_ids = self
            .right_panel_surfaces
            .iter()
            .filter_map(RightPanelSurface::terminal_id)
            .collect::<Vec<_>>();
        let retained_terminal_ids = active_terminal_ids
            .iter()
            .copied()
            .chain(self.right_panel_session_states.values().flat_map(|state| {
                state
                    .surfaces
                    .iter()
                    .filter_map(RightPanelSurface::terminal_id)
            }))
            .collect::<HashSet<_>>();
        self.right_panel_terminals
            .retain(|terminal_id, _| retained_terminal_ids.contains(terminal_id));
        for terminal_id in active_terminal_ids {
            self.ensure_right_panel_terminal(terminal_id, cx);
        }
    }

    fn navigate_panel_tabs(
        &mut self,
        current: usize,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if event.keystroke.modifiers.modified() {
            return;
        }
        // The pinned overview is position zero. Move focus without stealing
        // it for a live terminal or webview until Enter / Space is pressed.
        let last = self.right_panel_surfaces.len();
        let position = match event.keystroke.key.as_str() {
            "home" => 0,
            "end" => last,
            "left" => current.checked_sub(1).unwrap_or(last),
            "right" => (current + 1) % (last + 1),
            "escape" => {
                window.focus(&self.composer_focus(cx), cx);
                cx.stop_propagation();
                return;
            }
            _ => return,
        };
        let focus = if position == 0 {
            self.transcript_control_focus("right-panel-overview", cx)
        } else {
            let index = position - 1;
            self.reveal_right_panel_tab(index);
            self.transcript_control_focus(format!("panel-tab-{index}"), cx)
        };
        window.focus(&focus, cx);
        cx.stop_propagation();
        cx.notify();
    }

    fn render_right_panel_header(&self, window: &Window, cx: &mut Context<Self>) -> Stateful<Div> {
        let theme = Theme::current(cx);
        let active_surface = self.right_panel_active_surface;
        let mut tabs = div()
            .id("right-panel-tabs")
            .role(gpui::Role::TabList)
            .aria_label(tr_cow!("workspace.workspace"))
            .h_full()
            .min_w_0()
            .flex_1()
            .flex()
            .items_center()
            .gap(px(4.0))
            .overflow_x_scroll()
            .track_scroll(&self.right_panel_tabs_scroll_handle);
        for (index, surface) in self.right_panel_surfaces.iter().cloned().enumerate() {
            let active = active_surface == Some(index);
            let dirty = self.right_panel_surface_is_dirty(&surface);
            let label = SharedString::from(match &surface {
                // Browser tabs read like browser tabs: the page title once
                // known, the address until then.
                RightPanelSurface::Browser(browser_id) => self
                    .right_panel_browsers
                    .get(browser_id)
                    .and_then(|browser| browser.read(cx).tab_label())
                    .unwrap_or_else(|| surface.label()),
                RightPanelSurface::Terminal(id) => self
                    .right_panel_terminals
                    .get(id)
                    .map(|terminal| terminal.read(cx).tab_label())
                    .unwrap_or_else(|| surface.label()),
                _ => {
                    right_panel_tab_label(&surface, self.right_panel_files_selected_path.as_deref())
                }
            });
            let icon_path =
                right_panel_tab_icon(&surface, self.right_panel_files_selected_path.as_deref());
            let uses_file_icon = matches!(&surface, RightPanelSurface::File(_))
                || matches!(&surface, RightPanelSurface::Files)
                    && self.right_panel_files_selected_path.is_some();
            let focus = self.transcript_control_focus(format!("panel-tab-{index}"), cx);
            let close_focus = self.transcript_control_focus(format!("close-panel-tab-{index}"), cx);
            let close_title = tr!("right_panel.close_tab", title = label.clone());
            let close_title = if surface
                .terminal_id()
                .and_then(|id| self.right_panel_terminals.get(&id))
                .is_some_and(|view| view.read(cx).detaches_on_close())
            {
                tr!("web.terminal_detach")
            } else {
                close_title
            };
            tabs = tabs.child(
                div()
                    .id(("right-panel-tab", index))
                    .role(gpui::Role::Tab)
                    .aria_label(label.clone())
                    .aria_selected(active)
                    .track_focus(&focus.tab_stop(true))
                    .tooltip(Tooltip::text(label.clone()))
                    .on_key_down(cx.listener(move |this, event, window, cx| {
                        this.navigate_panel_tabs(index + 1, event, window, cx);
                    }))
                    .border_1()
                    .border_color(gpui::transparent_black())
                    .focus_visible(|style| style.border_color(theme.accent))
                    .h(tokens::size::control_md())
                    .min_w(px(100.0))
                    .max_w(px(176.0))
                    .px(tokens::space::sm())
                    .rounded(tokens::radius::sm())
                    .flex_none()
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .cursor_pointer()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                        cx.stop_propagation();
                    })
                    .on_aux_click(
                        cx.listener(move |this, event: &gpui::ClickEvent, window, cx| {
                            if event.is_middle_click() {
                                cx.stop_propagation();
                                this.request_close_right_panel_surface(index, window, cx);
                            }
                        }),
                    )
                    .when(active, |element| {
                        element.bg(theme.surface).border_color(theme.border)
                    })
                    .when(!active, |element| {
                        element.hover(|element| element.bg(theme.overlay))
                    })
                    .child(if uses_file_icon {
                        file_icon(icon_path, tokens::size::ICON_SM).into_any_element()
                    } else {
                        icon(icon_path, tokens::size::ICON_SM, theme.text_secondary)
                            .into_any_element()
                    })
                    .child(
                        div()
                            .min_w_0()
                            .flex_1()
                            .truncate()
                            .text_size(tokens::font::subhead())
                            .when(active, |el| el.font_weight(FontWeight::MEDIUM))
                            .text_color(if active {
                                theme.text
                            } else {
                                theme.text_secondary
                            })
                            .child(label),
                    )
                    .when(dirty, |element| {
                        element.child(
                            div()
                                .id(SharedString::from(format!("right-panel-tab-dirty-{index}")))
                                .size(px(7.0))
                                .flex_none()
                                .rounded_full()
                                .bg(theme.warning)
                                .tooltip(|window, cx| {
                                    Tooltip::new(tr!(
                                        "files.unsaved_changes",
                                        shortcut =
                                            crate::platform::primary_shortcut("⌘S", "Ctrl+S")
                                    ))
                                    .build(window, cx)
                                }),
                        )
                    })
                    .child(
                        tab_close_button(
                            ("close-right-panel-tab", index),
                            &close_focus,
                            close_title,
                            theme,
                        )
                        .on_activation(cx, move |this, window, cx| {
                            this.request_close_right_panel_surface(index, window, cx);
                        }),
                    )
                    .on_activation(cx, move |this, _, cx| {
                        if this.right_panel_active_surface != Some(index) {
                            this.select_right_panel_tab(Some(index), cx);
                        }
                    }),
            );
        }
        tabs = tabs.child(div().w(px(TAB_SCROLL_FADE_WIDTH)).h(px(1.0)).flex_none());

        let mut header = div()
            .id("right-panel-header")
            .h(tokens::size::titlebar_height())
            .flex_none()
            .flex()
            .items_center()
            .gap(px(4.0))
            .pr(tokens::size::window_edge_inset())
            .when(self.right_panel_surfaces.is_empty(), |el| {
                el.child(
                    div()
                        .pl(px(12.0))
                        .flex()
                        .items_center()
                        .gap(sp(7.0))
                        .text_size(tokens::font::body())
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.text_secondary)
                        .child(icon("icons/layout-grid.svg", 14.0, theme.text_secondary))
                        .child(tr_cow!("workspace.workspace")),
                )
            })
            .when(!self.right_panel_surfaces.is_empty(), |el| {
                el.child(
                    toolbar_icon_button("right-panel-overview", "icons/layout-grid.svg", theme)
                        .aria_selected(active_surface.is_none())
                        .track_focus(&self.transcript_control_focus("right-panel-overview", cx))
                        .tab_index(0)
                        .tab_stop(true)
                        .tooltip(tr!("right_panel.overview"))
                        .on_key_down(cx.listener(|this, event, window, cx| {
                            this.navigate_panel_tabs(0, event, window, cx);
                        }))
                        .when(active_surface.is_none(), |button| {
                            button.bg(theme.surface).border_color(theme.border)
                        })
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_activation(cx, |this, _, cx| this.select_right_panel_tab(None, cx)),
                )
            })
            .child(
                div()
                    .relative()
                    .h_full()
                    .min_w_0()
                    .flex_1()
                    .overflow_hidden()
                    .child(tabs)
                    .when_some(self.right_panel_pending_tab_reveal, |element, tab_index| {
                        element.child(tab_scroll_reveal_guard(
                            self.right_panel_tabs_scroll_handle.clone(),
                            tab_index,
                            cx.entity().downgrade(),
                        ))
                    }),
            );

        if !self.right_panel_surfaces.is_empty() {
            let weak = cx.entity().downgrade();
            let files_open = self
                .right_panel_surfaces
                .contains(&RightPanelSurface::Files);
            let review_open = self.right_panel_surfaces.contains(&RightPanelSurface::Diff);
            let can_review = self.can_review_workspace();
            let handle = self.menu_handle("add-right-panel-surface", cx);
            header = header.child(
                div()
                    .flex_none()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                        cx.stop_propagation();
                    })
                    .child(dropdown_menu(
                        icon_button("add-right-panel-surface", "icons/plus.svg", theme)
                            .track_focus(handle.trigger_focus())
                            .aria_expanded(handle.is_open())
                            .tooltip(tr!("right_panel.add_tab")),
                        "add-right-panel-surface-menu",
                        &handle,
                        MenuAlign::BelowRight,
                        move |_| {
                            PanelTool::available(can_review)
                                .map(|(_, tool)| {
                                    let weak = weak.clone();
                                    let (glyph, title, _) = tool.presentation();
                                    let already_open = match tool {
                                        PanelTool::Files => files_open,
                                        PanelTool::Review => review_open,
                                        PanelTool::Browser | PanelTool::Terminal => false,
                                    };
                                    MenuItem::new(title, move |_, cx| {
                                        let _ = weak.update(cx, |this, cx| {
                                            this.open_right_panel_surface(tool.open(), cx);
                                        });
                                    })
                                    .icon(glyph)
                                    .selected(already_open)
                                })
                                .collect()
                        },
                    )),
            );
        }

        self.window_drag_region(
            header.child(self.render_right_panel_toggle(cx)).children(
                self.render_client_window_controls(
                    super::window_chrome::WindowControlSide::Right,
                    window,
                    cx,
                ),
            ),
            cx,
        )
    }

    fn render_right_panel_chooser(
        &self,
        repositories: Option<AnyElement>,
        cx: &mut Context<Self>,
    ) -> Div {
        let theme = Theme::current(cx);
        let project = self.selected_project().filter(|p| !p.is_projectless());
        let workspace = project.map(|project| {
            let root = self.selected_workspace_path().unwrap_or(&project.path);
            let path =
                super::settings::abbreviate_home_path(root, self.server.home_directory.as_deref());
            let absolute = root.to_string_lossy().into_owned();
            let copy = icon_button("copy-workspace-path", "icons/copy.svg", theme)
                .track_focus(&self.transcript_control_focus("copy-workspace-path", cx))
                .tab_index(0)
                .tab_stop(true)
                .flex_none()
                .tooltip(tr!("right_panel.copy_path"))
                .on_activation(cx, move |this, _, cx| {
                    cx.write_to_clipboard(ClipboardItem::new_string(absolute.clone()));
                    this.show_success_toast(tr!("common.copied"));
                    cx.notify();
                });
            div()
                .w_full()
                .flex()
                .items_center()
                .gap(sp(11.0))
                .child(
                    div()
                        .size(sp(38.0))
                        .flex_none()
                        .flex()
                        .items_center()
                        .justify_center()
                        .rounded(tokens::radius::md())
                        .bg(theme.overlay)
                        .child(icon("icons/folder-open.svg", 20.0, theme.text_secondary)),
                )
                .child(
                    div()
                        .id("workspace-location")
                        .min_w_0()
                        .flex_1()
                        .flex()
                        .flex_col()
                        .gap(sp(2.0))
                        .tooltip(Tooltip::text(path.clone()))
                        .child(
                            div()
                                .truncate()
                                .text_size(tokens::font::title())
                                .line_height(tokens::font::title_line())
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(theme.text)
                                .child(project.display_name()),
                        )
                        .child(
                            div()
                                .truncate()
                                .text_size(tokens::font::subhead())
                                .line_height(tokens::font::subhead_line())
                                .text_color(theme.text_tertiary)
                                .child(path),
                        ),
                )
                .child(copy)
        });

        // One horizontal row of equal-width tiles keeps all quick actions
        // compact above the expanded Git card without crowding narrow panels.
        // Terminal and browser ids belong to an actual open action, never to a
        // render of the workspace.
        let tools = div()
            .w_full()
            .flex_none()
            .flex()
            .items_stretch()
            .gap(sp(8.0))
            .children(
                PanelTool::available(self.can_review_workspace())
                    .map(|(index, tool)| self.render_right_panel_tool(tool, index, cx)),
            );
        let background_overview = self.render_background_overview(cx);
        let workspace_terminals =
            self.selected_workspace_path()
                .map(Path::to_owned)
                .and_then(|root| {
                    self.render_workspace_terminals_overview(
                        &root,
                        background_overview.is_some(),
                        cx,
                    )
                });
        let overview_groups = (background_overview.is_some() || workspace_terminals.is_some())
            .then(|| {
                div()
                    .w_full()
                    .flex_none()
                    .flex()
                    .flex_col()
                    .children(background_overview)
                    .children(workspace_terminals)
            });
        let content = div()
            .w_full()
            .max_w(sp(560.0))
            .flex_none()
            .flex()
            .flex_col()
            .gap(sp(18.0))
            .children(workspace)
            .child(
                div()
                    .w_full()
                    .flex()
                    .flex_col()
                    .gap(sp(8.0))
                    .child(
                        div()
                            .pl(px(2.0))
                            .text_size(tokens::font::subhead())
                            .line_height(tokens::font::subhead_line())
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme.text_tertiary)
                            .child(tr_cow!("right_panel.quick_access")),
                    )
                    .child(tools),
            )
            .children(repositories)
            .children(overview_groups);

        div()
            .flex_1()
            .min_h_0()
            .w_full()
            .relative()
            .child(
                div()
                    .id("right-panel-chooser")
                    .size_full()
                    .overflow_y_scroll()
                    .track_scroll(&self.right_panel_chooser_scroll)
                    .flex()
                    .flex_col()
                    .items_center()
                    .px(tokens::space::lg())
                    .py(tokens::space::xl())
                    .child(content),
            )
            .child(scrollbar::vertical(
                &self.right_panel_chooser_scroll,
                &self.right_panel_chooser_scrollbar,
            ))
    }

    fn render_right_panel_tool(
        &self,
        tool: PanelTool,
        index: usize,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let theme = Theme::current(cx);
        let (glyph, title, description) = tool.presentation();
        let focus = self.transcript_control_focus(format!("panel-tool-{index}"), cx);
        div()
            .id(("workspace-tool", index))
            .role(gpui::Role::Button)
            .aria_label(title.clone())
            .track_focus(&focus.tab_stop(true))
            .flex_1()
            .min_w_0()
            .px(sp(8.0))
            .py(sp(10.0))
            .rounded(tokens::radius::md())
            .border_1()
            .border_color(theme.border_strong)
            .bg(theme.surface)
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap(sp(6.0))
            .cursor_pointer()
            .hover(|style| style.bg(theme.overlay))
            .active(|style| style.bg(theme.overlay_strong))
            .focus_visible(|style| style.border_color(theme.accent).bg(theme.overlay))
            .tooltip(Tooltip::text(description))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_center()
                    .size(sp(28.0))
                    .rounded(tokens::radius::sm())
                    .flex_none()
                    .bg(theme.overlay)
                    .child(icon(glyph, 15.0, theme.text_secondary)),
            )
            .child(
                div()
                    .w_full()
                    .truncate()
                    .text_center()
                    .text_size(tokens::font::subhead())
                    .line_height(tokens::font::subhead_line())
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.text)
                    .child(title),
            )
            .on_activation(cx, move |this, _, cx| {
                this.open_right_panel_surface(tool.open(), cx);
            })
    }

    fn render_right_panel_files(
        &mut self,
        panel_width: f32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Div {
        if let Some(relative_path) = self.right_panel_files_selected_path.clone() {
            self.render_right_panel_file(relative_path, panel_width, window, cx)
        } else {
            self.render_right_panel_working_tree(None, window, cx)
        }
    }

    fn render_right_panel_working_tree(
        &self,
        selected_path: Option<&str>,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let theme = Theme::current(cx);
        let Some(project) = self.selected_project() else {
            return self.render_right_panel_empty_message(
                tr!("files.no_project_open"),
                tr!("files.no_project_open_description"),
                cx,
            );
        };
        let project_name = project.display_name();
        // Read only. The walk is filesystem I/O, so it happens in
        // `refresh_right_panel_working_tree`, never in a frame.
        let entries = self.right_panel_working_tree.clone();
        let selected_path = selected_path.map(str::to_owned);
        let focus = self.transcript_control_focus("right-panel-files", cx);
        let cursor = focus
            .is_focused(window)
            .then_some(self.right_panel_files_cursor);
        let weak = cx.entity().downgrade();
        let rows = list(self.right_panel_files_list.clone(), move |index, _, _| {
            let Some(entry) = entries.get(index) else {
                return div().h(px(30.0)).into_any_element();
            };
            let selected = selected_path.as_deref() == Some(&entry.relative_path);
            let weak = weak.clone();
            let path = entry.relative_path.clone();
            let row = div()
                .id(("workspace-file", index))
                .role(gpui::Role::TreeItem)
                .aria_label(entry.name.clone())
                .aria_selected(selected)
                .when(entry.is_dir, |el| el.aria_expanded(entry.expanded))
                .h(px(30.0))
                .w_full()
                .pl(px(6.0 + entry.depth as f32 * 15.0))
                .pr(px(6.0))
                .rounded(tokens::radius::sm())
                .border_1()
                .border_color(gpui::transparent_black())
                .when(cursor == Some(index), |el| el.border_color(theme.accent))
                .flex()
                .items_center()
                .gap(px(6.0))
                .cursor_pointer()
                .tooltip(Tooltip::text(path.clone()))
                .when(selected, |el| el.bg(theme.overlay_strong))
                .hover(|el| el.bg(theme.overlay))
                .when(entry.is_dir, |el| {
                    let (chevron, folder) = if entry.expanded {
                        ("icons/chevron-down.svg", "icons/folder-open.svg")
                    } else {
                        ("icons/chevron-right.svg", "icons/folder.svg")
                    };
                    el.child(icon(chevron, 10.0, theme.text_tertiary))
                        .child(icon(folder, 14.0, theme.text_secondary))
                })
                .when_some(entry.file_icon, |el, file| {
                    el.child(div().w(px(10.0)).flex_none())
                        .child(file_icon(file, 14.0))
                })
                .child(
                    div()
                        .min_w_0()
                        .flex_1()
                        .truncate()
                        .text_size(tokens::font::subhead())
                        .when(selected, |el| el.font_weight(FontWeight::MEDIUM))
                        .text_color(if selected {
                            theme.text
                        } else {
                            theme.text_secondary
                        })
                        .child(entry.name.clone()),
                )
                .on_click(move |_, window, cx| {
                    let _ = weak.update(cx, |this, cx| {
                        // A background refresh may have replaced the clicked row.
                        if this
                            .right_panel_working_tree
                            .get(index)
                            .is_some_and(|row| row.relative_path == path)
                        {
                            window
                                .focus(&this.transcript_control_focus("right-panel-files", cx), cx);
                            this.activate_working_tree_entry(index, cx);
                        }
                    });
                });
            div().w_full().px(px(6.0)).child(row).into_any_element()
        });

        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .child(
                div()
                    .h(sp(38.0))
                    .flex_none()
                    .pl(px(14.0))
                    .pr(px(6.0))
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .border_b_1()
                    .border_color(theme.border)
                    .child(icon("icons/folder-open.svg", 14.0, theme.text_tertiary))
                    .child(
                        div()
                            .min_w_0()
                            .flex_1()
                            .truncate()
                            .text_size(tokens::font::subhead())
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme.text_secondary)
                            .child(project_name),
                    )
                    .child(
                        icon_button("browse-host-files", "icons/folder-open.svg", theme)
                            .track_focus(&self.transcript_control_focus("browse-host-files", cx))
                            .tab_index(0)
                            .tab_stop(true)
                            .tooltip(tr!("file_picker.show_files"))
                            .on_activation(cx, |this, _, cx| {
                                this.browse_host_files(
                                    this.selected_workspace_path().map(Path::to_owned),
                                    cx,
                                )
                            }),
                    )
                    .child(
                        icon_button("refresh-panel-files", "icons/rotate-cw.svg", theme)
                            .track_focus(&self.transcript_control_focus("refresh-panel-files", cx))
                            .tab_index(0)
                            .tab_stop(true)
                            .tooltip(tr!("files.refresh"))
                            .on_activation(cx, |this, _, cx| {
                                this.refresh_right_panel_working_tree(cx)
                            }),
                    ),
            )
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .relative()
                    .id("right-panel-files-scroll")
                    .role(gpui::Role::Tree)
                    .aria_label(tr_cow!("files.workspace_files"))
                    .track_focus(&focus.tab_stop(true))
                    .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                        if event.keystroke.modifiers.modified() {
                            return;
                        }
                        let key = event.keystroke.key.as_str();
                        if key == "escape" {
                            window.focus(&this.composer_focus(cx), cx);
                        } else if let Some(action) = working_tree_navigation(
                            &this.right_panel_working_tree,
                            this.right_panel_files_cursor,
                            key,
                        ) {
                            match action {
                                TreeNavigation::Activate(index) => {
                                    this.activate_working_tree_entry(index, cx)
                                }
                                TreeNavigation::Move(index) => {
                                    this.right_panel_files_cursor = index;
                                    this.right_panel_files_list.scroll_to_reveal_item(index);
                                    cx.notify();
                                }
                            }
                        } else {
                            return;
                        }
                        cx.stop_propagation();
                    }))
                    .child(rows.size_full().py(px(5.0)))
                    .child(crate::ui::list_hints::keep_item_height_hints(
                        &self.right_panel_files_list,
                        px(30.0),
                    ))
                    .child(scrollbar::vertical(
                        &self.right_panel_files_list,
                        &self.right_panel_files_scrollbar,
                    )),
            )
    }

    fn activate_working_tree_entry(&mut self, index: usize, cx: &mut Context<Self>) {
        let Some(entry) = self.right_panel_working_tree.get(index) else {
            return;
        };
        self.right_panel_files_cursor = index;
        if entry.is_dir {
            if !self.right_panel_expanded_paths.remove(&entry.absolute_path) {
                self.right_panel_expanded_paths
                    .insert(entry.absolute_path.clone());
            }
            self.refresh_right_panel_working_tree(cx);
        } else {
            self.host_navigation = self.host_navigation.wrapping_add(1);
            self.host_location = None;
            self.host_source = None;
            self.open_right_panel_file(entry.relative_path.clone(), cx);
        }
        cx.notify();
    }

    fn render_right_panel_file(
        &mut self,
        relative_path: String,
        panel_width: f32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let theme = Theme::current(cx);
        let file_tree_width = fitted_file_tree_width(panel_width, self.right_panel_file_tree_width);
        // Markdown files carry the global source/preview toggle; every other
        // language always shows source.
        let is_markdown = file_highlighter_language(&relative_path) == "markdown";
        let source = self.host_source.as_ref().is_some_and(|(session, path)| {
            Some(*session) == self.selected_panel_session() && path == &relative_path
        });
        // A parked edit may outlive its checkout. Never resolve its Markdown
        // or a download against an identically named file on a new host.
        let moved = self
            .right_panel_file_editors
            .get(&relative_path)
            .is_some_and(|editor| {
                editor.host_changed || editor.workspace.as_deref() != self.selected_workspace_path()
            });
        let preview = is_markdown && !moved && self.device.read().markdown_preview && !source;
        let raster = relative_path.rsplit_once('.').is_some_and(|(_, ext)| {
            matches!(
                ext.to_ascii_lowercase().as_str(),
                "png" | "jpg" | "jpeg" | "gif" | "webp"
            )
        });
        let (body, writable) = if raster {
            let preview = div()
                .flex_1()
                .min_h_0()
                .min_w_0()
                .flex()
                .items_center()
                .justify_center()
                .when_some(self.selected_workspace_path(), |view, root| {
                    let scope = self.host_images.scope(root, None);
                    view.child(
                        img(scope.source(PathBuf::from(&relative_path)))
                            .with_fallback(|| {
                                div()
                                    .child(tr!("files.unavailable_image"))
                                    .into_any_element()
                            })
                            .size_full()
                            .object_fit(ObjectFit::Contain),
                    )
                });
            (preview, false)
        } else {
            let (editor_state, writable, _) =
                self.ensure_right_panel_file_editor(&relative_path, window, cx);
            if self
                .host_location
                .as_ref()
                .is_some_and(|(session, path, _, _)| {
                    Some(*session) == self.selected_panel_session() && path == &relative_path
                })
                && self
                    .right_panel_file_editors
                    .get(&relative_path)
                    .is_some_and(|e| !e.reading)
                && let Some((_, _, line, column)) = self.host_location.take()
                && writable
            {
                editor_state.update(cx, |state, cx| {
                    let offset = md::host::file_offset(state.content(), (line, column));
                    state.select_range(offset..offset, cx);
                });
                window.focus(&editor_state.focus_handle(cx), cx);
            }
            let body = if preview {
                self.render_file_markdown_preview(&relative_path, &editor_state, cx)
            } else {
                self.render_file_editor_body(
                    &relative_path,
                    &editor_state,
                    panel_width - file_tree_width,
                    writable,
                    window,
                    cx,
                )
            };
            (body, writable)
        };
        let preview_toggle = (is_markdown && !moved).then(|| {
            let focus = self.transcript_control_focus("file-markdown-preview-toggle", cx);
            let (icon_path, label) = if preview {
                ("icons/pencil.svg", tr!("files.edit_markdown_source"))
            } else {
                ("icons/eye.svg", tr!("files.preview_markdown"))
            };
            toolbar_icon_button("file-markdown-preview-toggle", icon_path, theme)
                .track_focus(&focus)
                .toggled(preview)
                .tooltip(label)
                .on_activation(cx, |this, _, cx| this.toggle_markdown_preview(cx))
        });

        let editor = div()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .flex()
            .flex_col()
            .child(
                div()
                    .h(px(42.0))
                    .flex_none()
                    .px(px(16.0))
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .border_b_1()
                    .border_color(theme.border)
                    .child(file_icon(file_icon_for_path(&relative_path), 13.0))
                    .child(
                        div()
                            .min_w_0()
                            .flex_1()
                            .truncate()
                            .text_size(tokens::font::subhead())
                            .text_color(theme.text_secondary)
                            .child(relative_path.clone()),
                    )
                    .when(writable && !moved, |header| {
                        header.child(
                            icon_button("file-save-copy", "icons/copy.svg", theme)
                                .track_focus(&self.transcript_control_focus("file-save-copy", cx))
                                .tab_index(0)
                                .tab_stop(true)
                                .tooltip(tr!("files.save_as"))
                                .on_activation(cx, |this, _, cx| this.save_host_copy(cx)),
                        )
                    })
                    .when(!moved, |header| {
                        header.child(
                            icon_button("file-download", "icons/download.svg", theme)
                                .track_focus(&self.transcript_control_focus("file-download", cx))
                                .tab_index(0)
                                .tab_stop(true)
                                .tooltip(tr!("files.download_host"))
                                .on_activation(cx, |this, _, cx| {
                                    if let Some(path) = this.visible_right_panel_file_path() {
                                        this.resolve_host_target(
                                            this.server.applied_connection(),
                                            md::host::FileTarget {
                                                path: path.into(),
                                                location: None,
                                            },
                                            None,
                                            true,
                                            cx,
                                        )
                                    }
                                }),
                        )
                    })
                    .children(preview_toggle),
            )
            .children(self.editor_draft_notice(&relative_path, cx))
            .child(body);

        div()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .flex()
            .child(editor)
            .child(
                div()
                    .w(px(file_tree_width))
                    .min_w(px(FILE_TREE_MIN_WIDTH))
                    .h_full()
                    .flex_none()
                    .flex()
                    .flex_col()
                    .relative()
                    .border_l_1()
                    .border_color(theme.border_strong)
                    .child(self.render_right_panel_working_tree(Some(&relative_path), window, cx))
                    .child(self.render_panel_resize_handle(
                        "right-panel-file-tree-resize-handle",
                        PanelResizeTarget::FileTree,
                        cx,
                    )),
            )
    }

    fn ensure_right_panel_file_editor(
        &mut self,
        relative_path: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> (Entity<TextInput>, bool, bool) {
        if let Some(editor) = self.right_panel_file_editors.get(relative_path) {
            return (
                editor.state.clone(),
                editor.writable(&self.server, self.selected_workspace_path()),
                editor.dirty,
            );
        }

        // Reached from `render`, so the file cannot be read here. The editor
        // starts empty and locked, and `read_right_panel_file_into_editor`
        // fills it in from the background executor a frame or two later.
        let language = file_highlighter_language(relative_path);
        let state = cx.new(|cx| {
            TextInput::new(window, cx)
                .multi_line()
                .syntax(Some(language))
                .read_only(true)
        });

        self.right_panel_file_editors.insert(
            relative_path.to_owned(),
            RightPanelFileEditor {
                state: state.clone(),
                source: None,
                host_changed: false,
                workspace: None,
                disk_content: String::new(),
                version: None,
                saves: EditorSaves::default(),
                draft: None,
                dirty: false,
                reading: false,
                read_epoch: 0,
            },
        );

        // Compare content on edits only, never on caret blinks or selection drags.
        let subscribed_path = relative_path.to_owned();
        cx.subscribe(
            &state,
            move |this: &mut Self, state, event: &InputEvent, cx| {
                if !matches!(event, InputEvent::Edited) {
                    return;
                }
                let mut restored = false;
                if let Some(editor) = this
                    .right_panel_file_editors
                    .get_mut(subscribed_path.as_str())
                    .filter(|editor| editor.state == state)
                {
                    // Clearing a locked buffer for a new worktree can emit a
                    // deferred edit event. Do not cancel the replacement read.
                    if editor.reading && editor.version.is_none() {
                        return;
                    }
                    let dirty = editor.version.is_some()
                        && editor
                            .saves
                            .dirty(state.read(cx).content(), &editor.disk_content);
                    // Retire stale reads and discard confirmations. A save
                    // still uses the version of the text the user edited.
                    editor.read_epoch = editor.read_epoch.wrapping_add(1);
                    editor.reading = false;
                    let changed = editor.dirty != dirty;
                    if changed {
                        editor.dirty = dirty;
                        restored = !dirty;
                        cx.notify();
                    }
                    if dirty || changed {
                        this.editor_activity.changed();
                        // A clean editor may be pruned immediately. Its
                        // deferred clear must survive that eviction.
                        editor.sync_draft(!dirty, cx);
                    }
                }
                if restored
                    && let Some(editor) = this.right_panel_file_editors.get(&subscribed_path)
                    && editor.workspace.as_deref() != this.selected_workspace_path()
                {
                    this.reload_right_panel_file_if_clean(&subscribed_path, cx);
                }
                // Any content change — typing, a replace, a reload from disk —
                // moves the text out from under an open find's match list.
                this.refresh_file_search_for_edit(subscribed_path.as_str(), cx);
            },
        )
        .detach();

        let focused_path = relative_path.to_owned();
        cx.subscribe(
            &state,
            move |this: &mut Self, state, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Focus)
                    && this
                        .right_panel_file_editors
                        .get(&focused_path)
                        .is_some_and(|editor| editor.state == state)
                {
                    this.reload_right_panel_file_if_clean(focused_path.as_str(), cx);
                }
            },
        )
        .detach();

        self.read_right_panel_file_into_editor(relative_path.to_owned(), cx);
        (state, false, false)
    }

    /// Reads a file into its editor off the UI thread.
    ///
    /// The editor keeps whatever it is already showing until the read lands.
    ///
    /// The result is applied only if the same session is still selected and the
    /// editor is still the one that asked, so a read started before a project
    /// or session switch cannot write another workspace's text into the view.
    fn read_right_panel_file_into_editor(&mut self, relative_path: String, cx: &mut Context<Self>) {
        let project_path = self
            .selected_workspace_path()
            .map(std::path::Path::to_path_buf);
        let (Some(project_path), Some(session_id)) = (project_path, self.selected_panel_session())
        else {
            // Nothing to read from. Say so in the editor rather than leaving it
            // looking like an empty file.
            if let Some(editor) = self.right_panel_file_editors.get_mut(&relative_path)
                && !editor.dirty
            {
                editor.read_epoch = editor.read_epoch.wrapping_add(1);
                editor.reading = false;
                editor.source = None;
                editor.draft = None;
                editor.workspace = None;
                editor.disk_content = tr!("files.no_project_is_open");
                editor.version = None;
                let state = editor.state.clone();
                let content = editor.disk_content.clone();
                state.update(cx, |state, cx| {
                    state.set_read_only(true);
                    state.set_content(content, cx);
                });
            }
            return;
        };
        if self
            .right_panel_file_editors
            .get(&relative_path)
            .is_some_and(|editor| {
                !editor.dirty
                    && editor
                        .workspace
                        .as_ref()
                        .is_some_and(|old| old != &project_path)
            })
        {
            self.clear_file_preview();
        }
        let Some(editor) = self.right_panel_file_editors.get_mut(&relative_path) else {
            return;
        };
        if editor.workspace.as_deref() != Some(&project_path) {
            if editor.dirty {
                return;
            }
            // Retire reads for the old checkout. Editing remains locked until
            // the replacement read succeeds, even for identical relative paths.
            editor.workspace = Some(project_path.clone());
            editor.reading = false;
            editor.source = None;
            editor.draft = None;
            editor.version = None;
            editor.disk_content.clear();
            editor.state.update(cx, |state, cx| {
                state.set_read_only(true);
                state.clear(cx);
            });
        }
        // A second asker would only duplicate the read and race to apply it.
        if editor.reading {
            return;
        }
        editor.reading = true;
        editor.read_epoch = editor.read_epoch.wrapping_add(1);
        let epoch = editor.read_epoch;
        let editor_id = editor.state.entity_id();
        let source = self.server.applied_connection();
        let workspace = launcher_client::WorkspaceClient::new(source.client.clone());

        cx.spawn(async move |launcher, cx| {
            let read = cx
                .background_executor()
                .spawn({
                    let project_path = project_path.clone();
                    let relative_path = relative_path.clone();
                    async move { read_right_panel_file(&workspace, &project_path, &relative_path) }
                })
                .await;
            launcher
                .update(cx, |launcher, cx| {
                    if launcher.selected_panel_session() != Some(session_id)
                        || !launcher.server.accepts(&source)
                        || launcher
                            .selected_workspace_path()
                            .is_none_or(|path| path != project_path)
                    {
                        return;
                    }
                    let (content, version) = read;
                    let Some(editor) = launcher.right_panel_file_editors.get_mut(&relative_path)
                    else {
                        return;
                    };
                    // A close followed by reopening the same path can produce
                    // a new editor with the same initial epoch.
                    if editor.state.entity_id() != editor_id || editor.read_epoch != epoch {
                        return;
                    }
                    editor.reading = false;
                    // An edit landed while the read was in flight; the user's text
                    // wins over the copy on disk.
                    if editor.dirty {
                        return;
                    }
                    editor.source = Some(source.clone());
                    if version.is_some() {
                        if editor
                            .draft
                            .as_ref()
                            .is_none_or(|draft| !draft.matches(&source, &project_path))
                        {
                            editor.draft = editor_draft::DraftWriter::new(
                                source,
                                &launcher.editor_activity,
                                project_path.clone(),
                                PathBuf::from(&relative_path),
                                cx,
                            );
                        }
                    } else {
                        editor.draft = None;
                    }
                    if editor.disk_content == content && editor.version == version {
                        cx.notify();
                        return;
                    }
                    editor.disk_content = content.clone();
                    let writable = version.is_some();
                    editor.version = version;
                    editor.dirty = false;
                    let state = editor.state.clone();
                    state.update(cx, |state, cx| {
                        state.set_read_only(!writable);
                        state.set_content(content, cx);
                    });
                    cx.notify();
                })
                .ok();
        })
        .detach();
    }

    /// The editor body: a line-number gutter beside soft-wrapped text.
    ///
    /// The gutter is *painted*, not laid out — one canvas that shapes only the
    /// numbers currently on screen, the way Zed's editor element does. A div per
    /// line would put one layout node per line of the file in every frame, which
    /// is what made large files crawl.
    ///
    /// Row heights come from the text's measured layout rather than a nominal
    /// line height, so a soft-wrapped line still gets exactly one number and the
    /// two columns cannot drift apart down a long file.
    fn render_file_editor_body(
        &mut self,
        relative_path: &str,
        editor_state: &Entity<TextInput>,
        pane_width: f32,
        writable: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Div {
        const GUTTER_PAD_RIGHT: f32 = 8.0;
        const CONTENT_PAD_TOP: f32 = 6.0;

        let text_size = self.device.read().code_font_size;
        let line_height = (text_size * 1.5).round();

        // An open find bar follows whichever file this body is showing; a
        // cheap comparison every frame, one recompute on the frame after the
        // visible file actually changes.
        self.sync_file_search_target(relative_path, cx);
        let find_bar = self.render_file_search_bar(pane_width, writable, window, cx);

        let theme = Theme::current(cx);
        let field = editor_state.read(cx);
        let offsets = field.wrapped_line_offsets(px(line_height));
        let line_count = offsets.len() - 1;
        // A mono digit advances ~0.6em, so the gutter tracks the font size.
        let digit_width = (text_size * 0.6).ceil();
        let gutter_width = 20.0 + digit_width * (line_count.to_string().len() as f32);
        let content_height = offsets[line_count];

        let viewport = self.right_panel_editor_scroll_handle.clone();
        let number_color = theme.text_ghost;
        let gutter = canvas(
            |_, _, _| (),
            move |bounds: gpui::Bounds<Pixels>, _, window: &mut Window, cx: &mut App| {
                let visible = viewport.bounds();
                let visible_lines = visible_gutter_lines(
                    &offsets,
                    visible.top() - bounds.origin.y,
                    visible.bottom() - bounds.origin.y,
                );
                for index in visible_lines {
                    let y = bounds.origin.y + offsets[index];
                    let number = index + 1;
                    let text = SharedString::from(number.to_string());
                    let run = gpui::TextRun {
                        len: text.len(),
                        font: crate::assets::mono_font(),
                        color: number_color,
                        ..Default::default()
                    };
                    let line = window
                        .text_system()
                        .shape_line(text, px(text_size), &[run], None);
                    let origin = point(bounds.right() - line.width, y);
                    let _ = line.paint(
                        origin,
                        px(line_height),
                        gpui::TextAlign::Left,
                        None,
                        window,
                        cx,
                    );
                }
            },
        )
        .flex_none()
        .w(px(gutter_width - GUTTER_PAD_RIGHT))
        .h(content_height);

        // The find bar sits in normal flow above the scroll region — Zed's
        // buffer-search arrangement — so an open bar pushes the content and
        // its line-number gutter down instead of covering the first lines.
        div()
            .key_context("FileEditorPane")
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .rounded_b(px(tokens::radius::concentric(tokens::radius::LG, 1.0)))
            .bg(theme.surface)
            .font_family(md::render::MONO_FAMILY)
            .text_size(px(text_size))
            .line_height(px(line_height))
            .children(find_bar)
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .relative()
                    .child(
                        div()
                            .id(SharedString::from(format!("file-editor-{relative_path}")))
                            .size_full()
                            .overflow_y_scroll()
                            .track_scroll(&self.right_panel_editor_scroll_handle)
                            .child(
                                div()
                                    .w_full()
                                    .pt(px(CONTENT_PAD_TOP))
                                    .pb(px(CONTENT_PAD_TOP))
                                    .flex()
                                    .items_start()
                                    .child(gutter)
                                    .child(div().w(px(GUTTER_PAD_RIGHT)).flex_none())
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .pr(px(10.0))
                                            .child(editor_state.clone()),
                                    ),
                            ),
                    )
                    .child(scrollbar::vertical(
                        &self.right_panel_editor_scroll_handle,
                        &self.right_panel_editor_scrollbar,
                    )),
            )
    }

    /// Flips the global markdown source/preview mode and persists it, so the
    /// choice follows the user across files and sessions.
    fn toggle_markdown_preview(&mut self, cx: &mut Context<Self>) {
        let forced_source = self.host_source.take().is_some_and(|(session, path)| {
            Some(session) == self.selected_panel_session()
                && self.visible_right_panel_file_path().as_ref() == Some(&path)
        });
        {
            let mut prefs = self.device.edit();
            prefs.markdown_preview = forced_source || !prefs.markdown_preview;
        }
        self.save_device_preferences();
        Desktop::broadcast_device_change(
            self.server.key(),
            registry::DeviceChange::Preferences,
            cx,
        );
        cx.notify();
    }

    fn clear_file_preview(&mut self) {
        self.file_preview_markdown.get_mut().take();
        self.file_preview_selection.clear();
        self.file_preview_scroll_handle
            .set_offset(Default::default());
    }

    /// The rendered-markdown alternative to the editor body, shown while the
    /// global preview toggle is on. It renders the editor's current text —
    /// unsaved edits included — with the transcript's markdown engine; the
    /// parse is cached per editor, so re-rendering an unchanged document costs
    /// `Rc` clones, not a re-parse. Reads only in-memory editor state: the
    /// render path may not touch the filesystem.
    fn render_file_markdown_preview(
        &mut self,
        relative_path: &str,
        editor_state: &Entity<TextInput>,
        cx: &mut Context<Self>,
    ) -> Div {
        let theme = Theme::current(cx);
        let palette = MarkdownPalette::from_theme(&theme);
        let mut cache = self.file_preview_markdown.borrow_mut();
        let id = editor_state.entity_id();
        if !matches!(cache.as_ref(), Some((cached, _)) if *cached == id) {
            self.file_preview_selection.clear();
            *cache = Some((id, MarkdownView::document()));
        }
        let (_, view) = cache.as_mut().expect("entry ensured above");
        view.set_text(editor_state.read(cx).content(), false);
        let launcher = cx.entity().downgrade();
        let base = self
            .selected_workspace_path()
            .and_then(|root| md::host::parent(&root.to_string_lossy(), relative_path));
        let link_base = base.clone();
        let source = self.server.applied_connection();
        let preferences = self.device.read();
        let mut ctx = MarkdownCtx::new(
            format!("file-preview-{relative_path}"),
            &palette,
            MarkdownMetrics::document(preferences.ui_font_size, preferences.code_font_size),
            self.file_preview_selection.clone(),
        )
        .with_math_enabled(preferences.render_math)
        .with_math_context_menu(self.menu_handle("file-preview-math", cx))
        .with_link_handler(Rc::new(move |target, _, cx| {
            let handled = launcher
                .update(cx, |launcher, cx| {
                    if launcher
                        .visible_right_panel_file_path()
                        .and_then(|path| launcher.right_panel_file_editors.get(&path))
                        .is_none_or(|editor| {
                            editor.state.entity_id() != id
                                || editor.host_changed
                                || editor.workspace.as_deref() != launcher.selected_workspace_path()
                        })
                    {
                        return true;
                    }
                    launcher.open_host_link_from(source.clone(), target, link_base.clone(), cx)
                })
                .unwrap_or(true);
            if !handled {
                cx.open_url(target);
            }
        }));
        if let Some(workspace) = self.selected_workspace_path() {
            ctx = ctx.with_image_scope(self.host_images.scope(workspace, base));
        }
        let document = md::render::markdown(view, &ctx);

        let selection_input = {
            let selection = self.file_preview_selection.clone();
            canvas(
                |_, _, _| (),
                move |_, _, window, _| md::render::install_selection_input(window, &selection),
            )
            .absolute()
            .w(px(0.0))
            .h(px(0.0))
        };

        div()
            .flex_1()
            .min_h_0()
            .relative()
            .rounded_b(px(tokens::radius::concentric(tokens::radius::LG, 1.0)))
            .bg(theme.surface)
            .child(
                div()
                    .id(SharedString::from(format!("file-preview-{relative_path}")))
                    .size_full()
                    .overflow_y_scroll()
                    .track_scroll(&self.file_preview_scroll_handle)
                    // Painted before the document, so the frame's selection
                    // registry holds exactly this frame's text elements.
                    .child(md::render::frame_reset(self.file_preview_selection.clone()))
                    .child(
                        div()
                            .w_full()
                            .max_w(px(760.0))
                            .mx_auto()
                            .px(px(28.0))
                            .pt(px(22.0))
                            .pb(px(36.0))
                            .text_color(theme.text)
                            .children(document),
                    ),
            )
            .child(selection_input)
            .child(scrollbar::vertical(
                &self.file_preview_scroll_handle,
                &self.file_preview_scrollbar,
            ))
    }

    /// Picks up an external edit to a file the user has not modified here.
    ///
    /// Reaches the filesystem, so it queues a background read rather than
    /// blocking; the editor keeps showing its current text until that lands.
    fn reload_right_panel_file_if_clean(&mut self, relative_path: &str, cx: &mut Context<Self>) {
        if self
            .right_panel_file_editors
            .get(relative_path)
            .is_none_or(|editor| editor.dirty)
        {
            return;
        }
        self.read_right_panel_file_into_editor(relative_path.to_owned(), cx);
    }

    pub(super) fn reload_clean_right_panel_file_editors(&mut self, cx: &mut Context<Self>) {
        if self.right_panel_visible
            && let Some(path) = self.visible_right_panel_file_path()
        {
            self.reload_right_panel_file_if_clean(&path, cx);
        }
    }

    pub(super) fn save_right_panel_file_action(
        &mut self,
        _: &SaveFile,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.right_panel_visible || self.active_page.is_some() {
            return;
        }
        let (Some(relative_path), Some(project_path), Some(session_id)) = (
            self.visible_right_panel_file_path(),
            self.selected_workspace_path().map(Path::to_owned),
            self.selected_panel_session(),
        ) else {
            return;
        };
        let Some(editor) = self.right_panel_file_editors.get_mut(&relative_path) else {
            return;
        };
        let source = self.server.applied_connection();
        let workspace = launcher_client::WorkspaceClient::supervised(&self.server.daemon);
        if editor.workspace.as_deref() != Some(&project_path)
            || editor.host_changed
            || !editor.on_connection(&source)
            || !source.client.same_connection(workspace.connection())
            || source.client.is_disconnected()
        {
            self.show_warning_toast(tr!("files.workspace_changed"));
            cx.notify();
            return;
        }
        if editor.reading {
            self.show_toast(tr!("files.could_not_save_opening", path = relative_path));
            cx.notify();
            return;
        }
        let Some(mut version) = editor.version.clone() else {
            self.show_toast(tr!("files.could_not_save_read_only", path = relative_path));
            cx.notify();
            return;
        };
        let Some(mut content) = editor
            .saves
            .request(editor.state.read(cx).content(), &editor.disk_content)
        else {
            return;
        };
        editor.dirty = true;
        editor.read_epoch = editor.read_epoch.wrapping_add(1);
        let editor_id = editor.state.entity_id();
        self.editor_activity.changed();
        let write = self.editor_activity.begin_write();
        cx.spawn(async move |launcher, cx| {
            let _write = write;
            loop {
                let (saved, result) = cx
                    .background_executor()
                    .spawn({
                        let root = project_path.clone();
                        let relative_path = PathBuf::from(&relative_path);
                        let workspace = workspace.clone();
                        async move {
                            let result = write_right_panel_file(
                                &workspace,
                                root,
                                relative_path,
                                version,
                                content.clone(),
                            );
                            (content, result)
                        }
                    })
                    .await;
                let next = launcher.update(cx, |launcher, cx| {
                    let current = launcher.server.accepts(&source);
                    let active = launcher.selected_panel_session() == Some(session_id);
                    if current && result.is_ok() {
                        launcher.invalidate_repositories(&project_path);
                    }
                    // Switching sessions parks this exact editor. Its save must
                    // still advance its own baseline, never a same-named tab.
                    let editor = if active {
                        launcher.right_panel_file_editors.get_mut(&relative_path)
                    } else {
                        launcher
                            .right_panel_session_states
                            .get_mut(&session_id)
                            .and_then(|panel| panel.file_editors.get_mut(&relative_path))
                    }?;
                    if editor.state.entity_id() != editor_id
                        || !editor.on_connection(&source)
                        || editor.workspace.as_ref() != Some(&project_path)
                    {
                        return None;
                    }
                    if !current {
                        // Release the old editor's save button while offline.
                        // A rebound editor has already failed the socket check.
                        editor.saves.disconnect();
                        cx.notify();
                        return None;
                    }
                    let next = match result {
                        Ok(version) => {
                            editor.disk_content = saved;
                            editor.version = Some(version.clone());
                            let next = editor.saves.finish(Some(&editor.disk_content));
                            editor.dirty = editor
                                .saves
                                .dirty(editor.state.read(cx).content(), &editor.disk_content);
                            editor.sync_draft(true, cx);
                            next.map(|text| (text, version))
                        }
                        Err(error) => {
                            editor.saves.finish(None);
                            editor.dirty = editor
                                .saves
                                .dirty(editor.state.read(cx).content(), &editor.disk_content);
                            launcher.show_warning_toast(tr!(
                                "files.could_not_save",
                                path = &relative_path,
                                error = error.to_string()
                            ));
                            None
                        }
                    };
                    if active {
                        launcher.prune_right_panel_file_editors();
                        if launcher.selected_workspace_path() != Some(project_path.as_path()) {
                            // A worktree switch may have skipped this editor
                            // while it was dirty. Rebind only after it is clean.
                            launcher.reload_clean_right_panel_file_editors(cx);
                        }
                    } else if let Some(panel) =
                        launcher.right_panel_session_states.get_mut(&session_id)
                    {
                        panel.file_editors.retain(|_, editor| editor.dirty);
                    }
                    cx.notify();
                    next
                });
                let Ok(Some((text, new_version))) = next else {
                    break;
                };
                content = text;
                version = new_version;
            }
        })
        .detach();
    }

    fn render_right_panel_diff(
        &mut self,
        panel_width: f32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let theme = Theme::current(cx);
        let toolbar = self.render_right_panel_diff_toolbar(panel_width, cx);
        let content = match self.right_panel_diff_snapshot.clone() {
            Some(snapshot) => {
                let tree_width = fitted_file_tree_width(
                    panel_width,
                    self.right_panel_file_tree_width.max(220.0),
                );
                div()
                    .flex_1()
                    .min_h_0()
                    .min_w_0()
                    .flex()
                    .child(self.render_right_panel_unified_diff(
                        snapshot.clone(),
                        panel_width - tree_width,
                        cx,
                    ))
                    .child(
                        div()
                            .w(px(tree_width))
                            .min_w(px(FILE_TREE_MIN_WIDTH))
                            .h_full()
                            .flex_none()
                            .relative()
                            .border_l_1()
                            .border_color(theme.border_strong)
                            .child(self.render_right_panel_diff_tree(window, cx))
                            .child(self.render_panel_resize_handle(
                                "right-panel-diff-tree-resize-handle",
                                PanelResizeTarget::FileTree,
                                cx,
                            )),
                    )
                    .into_any_element()
            }
            None if self.right_panel_diff_loading => render_right_panel_diff_skeleton(&theme),
            None if self.right_panel_diff_error.is_some() => self
                .render_right_panel_empty_message(
                    tr!("diff.unavailable"),
                    self.right_panel_diff_error.clone().unwrap_or_default(),
                    cx,
                )
                .into_any_element(),
            None => self
                .render_right_panel_empty_message(
                    tr!("diff.no_changes"),
                    tr!("diff.no_changes_description"),
                    cx,
                )
                .into_any_element(),
        };

        div()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .relative()
            .flex()
            .flex_col()
            .child(md::render::frame_reset(
                self.right_panel_diff_selection.clone(),
            ))
            .child(toolbar)
            .child(content)
            .child(self.right_panel_diff_selection_input())
    }

    fn render_right_panel_diff_toolbar(
        &self,
        panel_width: f32,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = Theme::current(cx);
        let selected = self.right_panel_diff_target.source;
        let narrow = panel_width < 720.0;
        let compact = panel_width < 460.0;
        let mut publish = self.review_publish_controls(compact, cx);
        let picker_width = if !narrow {
            (panel_width * 0.32).min(300.0)
        } else if compact {
            (panel_width - 144.0).max(84.0)
        } else {
            (panel_width - 280.0).max(84.0)
        };
        let mut repository = self.render_review_repository_picker(
            self.right_panel_diff_target.repository.as_deref(),
            picker_width,
            cx,
        );
        let source_label = Self::review_diff_source_label(selected);
        let weak = cx.entity().downgrade();
        let handle = self.menu_handle("right-panel-diff-source", cx);
        let source = dropdown_menu(
            MenuChip::new("right-panel-diff-source")
                .label(source_label)
                .height(px(28.0))
                .background(theme.surface)
                .selected(handle.is_open()),
            "right-panel-diff-source-menu",
            &handle,
            MenuAlign::BelowLeft,
            move |_| {
                let choice = |source| {
                    let weak = weak.clone();
                    MenuItem::new(Self::review_diff_source_label(source), move |_, cx| {
                        let _ = weak.update(cx, |this, cx| this.change_review_source(source, cx));
                    })
                    .selected(source == selected)
                };
                vec![
                    choice(ReviewDiffSource::Uncommitted),
                    choice(ReviewDiffSource::Unstaged),
                    choice(ReviewDiffSource::Staged),
                    MenuItem::Separator,
                    choice(ReviewDiffSource::Committed),
                    choice(ReviewDiffSource::Branch),
                ]
            },
        );

        let (additions, deletions, truncated) = self
            .right_panel_diff_snapshot
            .as_ref()
            .map_or((0, 0, false), |snapshot| {
                (snapshot.additions, snapshot.deletions, snapshot.truncated)
            });
        let refresh_focus = self.transcript_control_focus("right-panel-diff-refresh", cx);
        let refresh_icon: AnyElement = if self.right_panel_diff_loading {
            spinner(12.0, theme.text_tertiary).into_any_element()
        } else {
            icon("icons/rotate-cw.svg", 12.0, theme.text_tertiary).into_any_element()
        };
        let refresh = button(
            "right-panel-diff-refresh",
            ButtonVariant::Ghost,
            ButtonSize::Md,
            self.right_panel_diff_loading,
            &theme,
        )
        .track_focus(&refresh_focus)
        .size(tokens::size::toolbar_button())
        .p_0()
        .flex_none()
        .child(refresh_icon)
        .tooltip(tr!("diff.refresh"))
        .on_activation(cx, |this, _, cx| {
            this.refresh_revealed_repositories();
            this.refresh_right_panel_diff(cx);
        });

        let tools = div()
            .h(px(42.0))
            .flex_none()
            .px(px(10.0))
            .flex()
            .items_center()
            .gap(px(6.0))
            .when(!narrow, |row| row.children(repository.take()))
            .child(source)
            .child(
                div()
                    .text_size(tokens::font::subhead())
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.success)
                    .child(format!("+{additions}")),
            )
            .child(
                div()
                    .text_size(tokens::font::subhead())
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.danger)
                    .child(format!("-{deletions}")),
            )
            .when(truncated, |row| {
                row.child(
                    div()
                        .text_size(tokens::font::subhead())
                        .min_w_0()
                        .truncate()
                        .text_color(theme.warning)
                        .child(tr!("diff.truncated")),
                )
            })
            .child(div().flex_1())
            .child(refresh)
            .when(!narrow, |el| el.children(publish.take()));
        div()
            .flex()
            .flex_col()
            .flex_none()
            .w_full()
            .border_b_1()
            .border_color(theme.border)
            .when_some(repository, |el, picker| {
                el.child(
                    div()
                        .flex()
                        .items_center()
                        .px(px(10.0))
                        .pt(px(6.0))
                        .child(picker)
                        .child(div().flex_1())
                        .children(publish),
                )
            })
            .child(tools)
            .into_any_element()
    }

    fn render_right_panel_unified_diff(
        &self,
        snapshot: Arc<ReviewDiffSnapshot>,
        width: f32,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        if snapshot.files.is_empty() {
            return self
                .render_right_panel_empty_message(
                    tr!("diff.no_changes"),
                    tr!("diff.no_changes_description"),
                    cx,
                )
                .into_any_element();
        }
        let labels = width >= 420.0;
        let sticky_header = self.render_right_panel_diff_sticky_header(&snapshot, labels, cx);
        let entity = cx.entity().downgrade();
        div()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .relative()
            .overflow_hidden()
            .child(
                list(
                    self.right_panel_diff_list_state.clone(),
                    move |index, _window, cx| {
                        entity
                            .upgrade()
                            .map(|entity| {
                                entity.update(cx, |this, cx| {
                                    this.render_right_panel_diff_line(index, labels, cx)
                                })
                            })
                            .unwrap_or_else(|| div().into_any_element())
                    },
                )
                .size_full(),
            )
            .child(crate::ui::list_hints::keep_item_height_hints(
                &self.right_panel_diff_list_state,
                px(DiffRowStyle::review(self.device.read().code_font_size).row_height),
            ))
            .when_some(sticky_header, |container, header| container.child(header))
            .child(scrollbar::vertical(
                &self.right_panel_diff_list_state,
                &self.right_panel_diff_scrollbar,
            ))
            .into_any_element()
    }

    fn render_right_panel_diff_sticky_header(
        &self,
        snapshot: &ReviewDiffSnapshot,
        labels: bool,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let scroll_top = self.right_panel_diff_list_state.logical_scroll_top();
        let (header_index, next_header_index) = snapshot.file_headers_around(scroll_top.item_ix)?;
        let needs_sticky = header_index < scroll_top.item_ix
            || (header_index == scroll_top.item_ix && scroll_top.offset_in_item > px(0.));
        if !needs_sticky {
            return None;
        }

        let line = snapshot.lines.get(header_index)?;
        let file = snapshot.files.get(line.file_index)?;
        let top_offset = next_header_index
            .and_then(|next_header_index| {
                let bounds = self
                    .right_panel_diff_list_state
                    .bounds_for_item(next_header_index)?;
                let viewport = self.right_panel_diff_list_state.viewport_bounds();
                let y_in_viewport = bounds.origin.y - viewport.origin.y;
                (y_in_viewport < bounds.size.height).then_some(y_in_viewport - bounds.size.height)
            })
            .unwrap_or(px(0.));

        Some(
            div()
                .absolute()
                .top(top_offset)
                .left_0()
                .w_full()
                .child(self.render_right_panel_diff_file_header(
                    line.file_index,
                    file,
                    true,
                    labels,
                    cx,
                ))
                .into_any_element(),
        )
    }

    fn render_right_panel_diff_file_header(
        &self,
        index: usize,
        file: &crate::review_diff::File,
        sticky: bool,
        labels: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = Theme::current(cx);
        let id_prefix = if sticky {
            "review-diff-sticky-file"
        } else {
            "review-diff-file"
        };
        div()
            .id(SharedString::from(format!("{id_prefix}-{index}")))
            .w_full()
            .min_w_0()
            .h(px(REVIEW_DIFF_FILE_HEADER_HEIGHT))
            .px(px(12.0))
            .flex()
            .items_center()
            .gap(px(8.0))
            .border_b_1()
            .border_color(theme.border)
            .bg(theme.surface)
            .when(sticky, |header| header.block_mouse_except_scroll())
            .child(file_icon(file_icon_for_path(&file.path), 14.0))
            .child(
                div()
                    .id(SharedString::from(format!("{id_prefix}-path-{index}")))
                    .min_w_0()
                    .flex_1()
                    .truncate()
                    .text_size(px(12.5))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.text_secondary)
                    .tooltip(Tooltip::text(file.path.clone()))
                    .child(file.path.clone()),
            )
            .child(
                div()
                    .text_size(px(12.5))
                    .text_color(theme.success)
                    .child(format!("+{}", file.additions)),
            )
            .child(
                div()
                    .text_size(px(12.5))
                    .text_color(theme.danger)
                    .child(format!("-{}", file.deletions)),
            )
            .children(self.review_file_controls(
                index,
                file,
                if sticky {
                    FileActionSite::Sticky
                } else {
                    FileActionSite::Header
                },
                labels,
                cx,
            ))
            .into_any_element()
    }

    fn render_right_panel_diff_line(
        &self,
        index: usize,
        labels: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(snapshot) = self.right_panel_diff_snapshot.as_ref() else {
            return div().into_any_element();
        };
        let Some(line) = snapshot.lines.get(index) else {
            return div().into_any_element();
        };
        let Some(file) = snapshot.files.get(line.file_index) else {
            return div().into_any_element();
        };
        let theme = Theme::current(cx);
        let style = DiffRowStyle::review(self.device.read().code_font_size);
        // Chrome rows keep their gutters flush with the code rows'.
        let gutter_width = style.gutter_width();

        match &line.kind {
            crate::review_diff::LineKind::FileHeader => {
                self.render_right_panel_diff_file_header(line.file_index, file, false, labels, cx)
            }
            crate::review_diff::LineKind::Gap(gap) => {
                let expandable = gap.is_expandable();
                let chunked = gap.count() > crate::review_diff::DEFAULT_EXPANSION_LINE_COUNT as u32;
                let directions = review_diff_gap_directions(gap.position, chunked);
                let two_directions = directions.len() > 1;
                let gutter = div()
                    .w(px(gutter_width))
                    .h_full()
                    .flex_none()
                    .flex()
                    .when(two_directions, |gutter| gutter.flex_col())
                    .border_r_1()
                    .border_color(theme.border)
                    .bg(theme.overlay)
                    .when(expandable, |mut gutter| {
                        for (button_index, direction) in directions.iter().copied().enumerate() {
                            gutter = gutter.child(self.render_right_panel_diff_gap_action(
                                index,
                                gap.id,
                                direction,
                                review_diff_gap_icon_path(direction),
                                review_diff_gap_tooltip(direction),
                                two_directions,
                                two_directions && button_index == 0,
                                cx,
                            ));
                        }
                        gutter
                    });
                let gap_label =
                    SharedString::from(tr!("diff.unmodified_lines", count = gap.count()));
                let label = div()
                    .id(SharedString::from(format!(
                        "right-panel-diff-gap-{}-label",
                        gap.id
                    )))
                    .h_full()
                    .min_w_0()
                    .flex_1()
                    .px(px(12.0))
                    .flex()
                    .items_center()
                    .bg(theme.overlay)
                    .border_1()
                    .border_color(gpui::transparent_black())
                    .child(gap_label.clone())
                    .when(expandable, |label| {
                        let focus = self.transcript_control_focus(
                            format!("right-panel-diff-gap-{}-label", gap.id),
                            cx,
                        );
                        label
                            .role(gpui::Role::Button)
                            .aria_label(gap_label)
                            .aria_expanded(false)
                            .track_focus(&focus.tab_stop(true))
                            .cursor_pointer()
                            .focus_visible(|style| style.border_color(theme.accent))
                            .hover(|style| {
                                style
                                    .bg(theme.overlay_strong)
                                    .text_color(theme.text_secondary)
                            })
                            .active(|style| style.bg(theme.overlay_strong))
                            .tooltip(Tooltip::text(tr!("diff.expand_context")))
                            .on_click(cx.listener(move |this, event: &gpui::ClickEvent, _, cx| {
                                let direction = if event.modifiers().shift {
                                    crate::review_diff::ExpansionDirection::All
                                } else {
                                    crate::review_diff::ExpansionDirection::Both
                                };
                                this.expand_right_panel_diff_gap(index, direction, cx);
                                cx.stop_propagation();
                            }))
                            .on_key_down(cx.listener(move |this, event: &KeyDownEvent, _, cx| {
                                if expand_all_key(event) {
                                    this.expand_right_panel_diff_gap(
                                        index,
                                        crate::review_diff::ExpansionDirection::All,
                                        cx,
                                    );
                                    cx.stop_propagation();
                                }
                            }))
                    });
                div()
                    .h(px(32.0))
                    .w_full()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .text_size(px(12.5))
                    .text_color(theme.text_tertiary)
                    .child(gutter)
                    .child(label)
                    .into_any_element()
            }
            crate::review_diff::LineKind::HunkHeader => div()
                .min_h(px(24.0))
                .w_full()
                .min_w_0()
                .flex()
                .items_stretch()
                .font_family(md::render::MONO_FAMILY)
                .text_size(px(12.5))
                .line_height(px(16.0))
                .text_color(theme.text_tertiary)
                .child(
                    div()
                        .w(px(gutter_width))
                        .min_h(px(24.0))
                        .self_stretch()
                        .flex_none()
                        .border_r_1()
                        .border_color(theme.border)
                        .bg(theme.overlay),
                )
                .child(
                    div()
                        .min_h(px(24.0))
                        .min_w_0()
                        .flex_1()
                        .px(px(12.0))
                        .py(px(4.0))
                        .flex()
                        .items_start()
                        .overflow_hidden()
                        .whitespace_normal()
                        .bg(theme.overlay)
                        .child(line.content.clone()),
                )
                .into_any_element(),
            crate::review_diff::LineKind::Meta => div()
                .min_h(px(24.0))
                .w_full()
                .min_w_0()
                .flex()
                .items_stretch()
                .font_family(md::render::MONO_FAMILY)
                .text_size(px(12.5))
                .line_height(px(16.0))
                .text_color(theme.text_tertiary)
                .child(
                    div()
                        .w(px(gutter_width))
                        .min_h(px(24.0))
                        .self_stretch()
                        .flex_none(),
                )
                .child(
                    div()
                        .min_h(px(24.0))
                        .min_w_0()
                        .flex_1()
                        .py(px(4.0))
                        .overflow_hidden()
                        .whitespace_normal()
                        .pr(px(10.0))
                        .child(line.content.clone()),
                )
                .into_any_element(),
            crate::review_diff::LineKind::Context
            | crate::review_diff::LineKind::Addition
            | crate::review_diff::LineKind::Deletion => render_diff_code_row(
                line,
                index,
                "review-diff",
                &self.right_panel_diff_selection,
                style,
                &theme,
            ),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn render_right_panel_diff_gap_action(
        &self,
        line_index: usize,
        gap_id: u64,
        direction: crate::review_diff::ExpansionDirection,
        icon_path: &'static str,
        tooltip: String,
        compact_half: bool,
        border_bottom: bool,
        cx: &mut Context<Self>,
    ) -> gpui_component::button::Button {
        let theme = Theme::current(cx);
        let direction_name = match direction {
            crate::review_diff::ExpansionDirection::Start => "start",
            crate::review_diff::ExpansionDirection::End => "end",
            crate::review_diff::ExpansionDirection::Both => "both",
            crate::review_diff::ExpansionDirection::All => "all",
        };
        let focus = self.transcript_control_focus(
            format!("right-panel-diff-gap-{gap_id}-button-{direction_name}"),
            cx,
        );
        button(
            SharedString::from(format!(
                "right-panel-diff-gap-{gap_id}-button-{direction_name}"
            )),
            ButtonVariant::Ghost,
            ButtonSize::Sm,
            false,
            &theme,
        )
        .track_focus(&focus)
        .compact()
        .rounded(px(0.0))
        .p_0()
        .w_full()
        .h_full()
        .min_w_0()
        .flex_1()
        .when(compact_half, |button| button.h(px(16.0)).flex_none())
        .when(border_bottom, |button| {
            button.border_b_1().border_color(theme.border)
        })
        .tooltip(tooltip)
        .child(icon(icon_path, 11.0, theme.text_tertiary))
        .on_click(cx.listener(move |this, event: &gpui::ClickEvent, _, cx| {
            let direction = if event.modifiers().shift {
                crate::review_diff::ExpansionDirection::All
            } else {
                direction
            };
            this.expand_right_panel_diff_gap(line_index, direction, cx);
            cx.stop_propagation();
        }))
        .on_key_down(cx.listener(move |this, event: &KeyDownEvent, _, cx| {
            if expand_all_key(event) {
                this.expand_right_panel_diff_gap(
                    line_index,
                    crate::review_diff::ExpansionDirection::All,
                    cx,
                );
                cx.stop_propagation();
            }
        }))
    }

    fn expand_right_panel_diff_gap(
        &mut self,
        line_index: usize,
        direction: crate::review_diff::ExpansionDirection,
        cx: &mut Context<Self>,
    ) {
        let Some(snapshot) = self.right_panel_diff_snapshot.clone() else {
            return;
        };
        let original = Arc::downgrade(&snapshot);
        cx.spawn(async move |launcher, cx| {
            let prepared = cx
                .background_executor()
                .spawn(async move { snapshot.prepare_gap(line_index, direction) })
                .await;
            let Some(prepared) = prepared else { return };
            let _ = launcher.update(cx, |launcher, cx| {
                let Some(current) = launcher.right_panel_diff_snapshot.as_mut() else {
                    return;
                };
                // A refresh or another expansion can invalidate every row index.
                if !original.ptr_eq(&Arc::downgrade(current)) {
                    return;
                }
                let expansion = Arc::make_mut(current).apply_gap(line_index, prepared);
                launcher
                    .right_panel_diff_list_state
                    .splice(line_index..line_index + 1, expansion.replacement_count);
                cx.notify();
            });
        })
        .detach();
    }

    /// One listener set covers every selectable code line registered while
    /// the virtualized Review list paints this frame.
    fn right_panel_diff_selection_input(&self) -> impl IntoElement {
        let selection = self.right_panel_diff_selection.clone();
        canvas(
            |_, _, _| (),
            move |_, _, window, _| md::render::install_selection_input(window, &selection),
        )
        .absolute()
        .w(px(0.0))
        .h(px(0.0))
    }

    fn render_right_panel_diff_tree(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let theme = Theme::current(cx);
        let focus = self.transcript_control_focus("right-panel-diff-tree", cx);
        let tree_focused = focus.is_focused(window);
        let entity = cx.entity().downgrade();
        div()
            .size_full()
            .min_h_0()
            .flex()
            .flex_col()
            .child(
                div()
                    .h(px(44.0))
                    .flex_none()
                    .px(px(8.0))
                    .flex()
                    .items_center()
                    .border_b_1()
                    .border_color(theme.border)
                    .child(
                        TextField::new(
                            "right-panel-diff-filter",
                            self.right_panel_diff_filter.clone(),
                        )
                        .icon("icons/search.svg", 13.0)
                        .w_full(),
                    ),
            )
            .child(
                div()
                    .id("right-panel-diff-tree")
                    .role(gpui::Role::Tree)
                    .aria_label(tr_cow!("diff.changed_files"))
                    .track_focus(&focus.tab_stop(true))
                    .key_context("ReviewDiffTree")
                    .flex_1()
                    .min_h_0()
                    .relative()
                    .border_1()
                    .border_color(gpui::transparent_black())
                    .focus_visible(|style| style.border_color(theme.accent))
                    .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                        this.right_panel_diff_tree_key_down(event, window, cx)
                    }))
                    .child(
                        list(
                            self.right_panel_diff_tree_list_state.clone(),
                            move |index, _window, cx| {
                                entity
                                    .upgrade()
                                    .map(|entity| {
                                        entity.update(cx, |this, cx| {
                                            this.render_right_panel_diff_tree_row(
                                                index,
                                                tree_focused,
                                                cx,
                                            )
                                        })
                                    })
                                    .unwrap_or_else(|| div().into_any_element())
                            },
                        )
                        .size_full()
                        .py(px(4.0)),
                    )
                    .child(crate::ui::list_hints::keep_item_height_hints(
                        &self.right_panel_diff_tree_list_state,
                        px(30.0),
                    ))
                    .child(scrollbar::vertical(
                        &self.right_panel_diff_tree_list_state,
                        &self.right_panel_diff_tree_scrollbar,
                    )),
            )
    }

    fn render_right_panel_diff_tree_row(
        &self,
        index: usize,
        tree_focused: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(row) = self.right_panel_diff_tree_rows.borrow().get(index).cloned() else {
            return div().h(px(30.0)).into_any_element();
        };
        let theme = Theme::current(cx);
        let cursor = tree_focused && self.right_panel_diff_tree_cursor == Some(index);
        match row {
            ReviewDiffTreeRow::Directory {
                path,
                name,
                depth,
                expanded,
            } => div()
                .w_full()
                .h(px(30.0))
                .px(px(6.0))
                .flex()
                .items_center()
                .child(
                    div()
                        .id(SharedString::from(format!("review-diff-directory-{path}")))
                        .role(gpui::Role::TreeItem)
                        .aria_label(name.clone())
                        .aria_expanded(expanded)
                        .h(px(26.0))
                        .flex_1()
                        .min_w_0()
                        .pl(px(7.0 + depth as f32 * 14.0))
                        .pr(px(7.0))
                        .rounded(tokens::radius::sm())
                        .flex()
                        .items_center()
                        .gap(px(6.0))
                        .cursor_pointer()
                        .when(cursor, |row| row.bg(theme.overlay_strong))
                        .when(!cursor, |row| row.hover(|row| row.bg(theme.overlay)))
                        .child(icon(
                            if expanded {
                                "icons/chevron-down.svg"
                            } else {
                                "icons/chevron-right.svg"
                            },
                            10.0,
                            theme.text_ghost,
                        ))
                        .child(icon("icons/folder.svg", 13.0, theme.text_tertiary))
                        .child(
                            div()
                                .min_w_0()
                                .flex_1()
                                .truncate()
                                .text_size(tokens::font::subhead())
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(theme.text_secondary)
                                .child(name),
                        )
                        .on_click(cx.listener(move |this, _, window, cx| {
                            let focus = this.transcript_control_focus("right-panel-diff-tree", cx);
                            focus.focus(window, cx);
                            this.right_panel_diff_tree_cursor = Some(index);
                            this.toggle_right_panel_diff_directory(path.clone(), cx);
                        })),
                )
                .into_any_element(),
            ReviewDiffTreeRow::File { file_index, depth } => {
                let Some(snapshot) = self.right_panel_diff_snapshot.as_ref() else {
                    return div().h(px(30.0)).into_any_element();
                };
                let Some(file) = snapshot.files.get(file_index) else {
                    return div().h(px(30.0)).into_any_element();
                };
                let path = file.path.clone();
                let name = path.rsplit('/').next().unwrap_or(&path).to_owned();
                let selected = self.right_panel_diff_selected_file == Some(file_index);
                let (status, status_color) = match file.status {
                    crate::review_diff::FileStatus::Added => ("A", theme.success),
                    crate::review_diff::FileStatus::Deleted => ("D", theme.danger),
                    crate::review_diff::FileStatus::Binary => ("B", theme.warning),
                    crate::review_diff::FileStatus::Modified => ("M", theme.warning),
                };
                div()
                    .w_full()
                    .h(px(30.0))
                    .px(px(6.0))
                    .flex()
                    .items_center()
                    .child(
                        div()
                            .id(SharedString::from(format!("review-diff-tree-file-{path}")))
                            .role(gpui::Role::TreeItem)
                            .aria_label(path.clone())
                            .aria_selected(selected)
                            .h(px(26.0))
                            .flex_1()
                            .min_w_0()
                            .pl(px(23.0 + depth.min(4) as f32 * 14.0))
                            .pr(px(3.0))
                            .rounded(tokens::radius::sm())
                            .flex()
                            .items_center()
                            .gap(px(6.0))
                            .cursor_pointer()
                            .when(selected && cursor, |row| row.bg(theme.overlay_strong))
                            .when(selected ^ cursor, |row| row.bg(theme.overlay))
                            .when(!selected && !cursor, |row| {
                                row.hover(|row| row.bg(theme.overlay))
                            })
                            .child(file_icon(file_icon_for_path(&path), 13.0))
                            .child(
                                div()
                                    .id(SharedString::from(format!(
                                        "review-diff-tree-file-path-{file_index}"
                                    )))
                                    .min_w_0()
                                    .flex_1()
                                    .truncate()
                                    .text_size(tokens::font::subhead())
                                    .text_color(if selected {
                                        theme.text
                                    } else {
                                        theme.text_secondary
                                    })
                                    .tooltip(Tooltip::text(format!(
                                        "{path} · +{} -{}",
                                        file.additions, file.deletions
                                    )))
                                    .child(name),
                            )
                            .child(
                                div()
                                    .w(px(18.0))
                                    .h(px(18.0))
                                    .flex_none()
                                    .rounded(tokens::radius::xs())
                                    .border_1()
                                    .border_color(status_color.opacity(0.65))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .text_size(tokens::font::caption())
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(status_color)
                                    .child(status),
                            )
                            .children(self.review_file_controls(
                                file_index,
                                file,
                                FileActionSite::Tree,
                                false,
                                cx,
                            ))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                let focus =
                                    this.transcript_control_focus("right-panel-diff-tree", cx);
                                focus.focus(window, cx);
                                this.right_panel_diff_tree_cursor = Some(index);
                                this.select_right_panel_diff_file(file_index, cx);
                            })),
                    )
                    .into_any_element()
            }
        }
    }

    fn render_right_panel_empty_message(
        &self,
        title: String,
        description: String,
        cx: &mut Context<Self>,
    ) -> Div {
        use gpui_component::empty::{Empty, EmptyDescription, EmptyHeader, EmptyTitle};
        let theme = Theme::current(cx);
        div().flex_1().min_h_0().flex().flex_col().child(
            Empty::new().p_0().pb(px(32.0)).header(
                EmptyHeader::new()
                    .gap(px(6.0))
                    .title(
                        EmptyTitle::new()
                            .text_size(tokens::font::body())
                            .line_height(tokens::font::body_line())
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme.text)
                            .child(title),
                    )
                    .description(
                        EmptyDescription::new()
                            .max_w(px(300.0))
                            .text_size(tokens::font::subhead())
                            .line_height(tokens::font::subhead_line())
                            .text_color(theme.text_tertiary)
                            .child(description),
                    ),
            ),
        )
    }

    /// A reconnect replaces the socket even when all paths, state IDs and
    /// versions match. Old acknowledgements must not retire new requests.
    pub(super) fn reset_workspace_surfaces(&mut self, cx: &mut Context<Self>) {
        self.clear_file_preview();
        self.right_panel_tree_workspace = None;
        self.publish_working_tree(Arc::default());
        self.working_trees.clear();
        self.working_tree_requests = DiscoveryRequests::new();
        self.right_panel_diff_requests = DiscoveryRequests::new();
        self.reset_review_content(cx);
        self.refresh_workspace_surfaces(cx);
    }

    /// Re-reads whichever workspace surface is on screen.
    pub(super) fn refresh_workspace_surfaces(&mut self, cx: &mut Context<Self>) {
        if !self.right_panel_visible {
            return;
        }
        match self.active_right_panel_surface() {
            Some(RightPanelSurface::Diff) => self.refresh_right_panel_diff(cx),
            Some(RightPanelSurface::BackgroundWork { .. }) => {
                // Hidden logs do not keep the event pump awake. Revisit
                // buffered output when a tab or session becomes visible.
                if self.background_output_refresh_delay().is_some() {
                    signal_event_pump(&self.server.event_wake_tx);
                }
            }
            Some(RightPanelSurface::Files | RightPanelSurface::File(_)) => {
                self.reload_clean_right_panel_file_editors(cx);
                self.refresh_right_panel_working_tree(cx)
            }
            _ => {}
        }
    }

    fn publish_working_tree(&mut self, entries: Arc<Vec<WorkingTreeEntry>>) {
        let list = &self.right_panel_files_list;
        if list.item_count() != entries.len() {
            let offset = list.logical_scroll_top();
            list.reset_with_uniform_height(entries.len(), px(30.0));
            if offset.item_ix < entries.len() {
                list.scroll_to(offset);
            }
        }
        self.right_panel_files_cursor = self
            .right_panel_files_cursor
            .min(entries.len().saturating_sub(1));
        self.right_panel_working_tree = entries;
    }

    /// Re-walks the project's working tree.
    ///
    /// `read_dir` plus a `stat` per entry, recursively over expanded
    /// directories — filesystem I/O, so it runs on the background executor and
    /// the panel keeps drawing the previous listing until the result lands.
    /// Called when the tree's inputs change, never from a frame.
    fn refresh_right_panel_working_tree(&mut self, cx: &mut Context<Self>) {
        let Some(project_path) = self
            .selected_workspace_path()
            .map(std::path::Path::to_path_buf)
        else {
            self.right_panel_tree_workspace = None;
            self.publish_working_tree(Arc::default());
            return;
        };
        let source = self.server.applied_connection();
        let key = PanelWorkspace {
            server: source.key(),
            root: project_path,
        };
        if self.right_panel_tree_workspace.as_ref() != Some(&key) {
            self.right_panel_tree_workspace = Some(key.clone());
            self.publish_working_tree(Arc::default());
        }
        // The tree on disk moves under us, and the expanded set may just have
        // changed, so a cached listing is only good until something asks again.
        self.working_trees.invalidate(&key);
        match self
            .working_tree_requests
            .read(&mut self.working_trees, &key)
        {
            Query::Ready(entries) => self.publish_working_tree(entries),
            Query::Pending => {}
            Query::Missing(token) => {
                let session_id = self.selected_panel_session();
                let expanded = self.right_panel_expanded_paths.clone();
                let workspace = launcher_client::WorkspaceClient::new(source.client.clone());
                cx.spawn(async move |launcher, cx| {
                    let entries = cx
                        .background_executor()
                        .spawn({
                            let path = key.root.clone();
                            async move {
                                match workspace.request(
                                    launcher_client::WorkspaceOperation::ListTree {
                                        root: path,
                                        expanded_paths: expanded.into_iter().collect(),
                                    },
                                ) {
                                    Ok(launcher_client::WorkspaceResult::WorkingTree {
                                        entries,
                                    }) => entries
                                        .into_iter()
                                        .map(|entry| WorkingTreeEntry {
                                            file_icon: (!entry.is_dir)
                                                .then(|| file_icon_for_name(&entry.name)),
                                            relative_path: entry.relative_path,
                                            absolute_path: entry.absolute_path,
                                            name: entry.name,
                                            is_dir: entry.is_dir,
                                            expanded: entry.expanded,
                                            depth: entry.depth,
                                        })
                                        .collect(),
                                    Ok(_) | Err(_) => Vec::new(),
                                }
                            }
                        })
                        .await;
                    launcher
                        .update(cx, |launcher, cx| {
                            if !launcher.server.accepts(&source) {
                                return;
                            }
                            let deferred = launcher.working_tree_requests.finish(&token);
                            if launcher.working_trees.fulfill(token, entries)
                                && launcher.selected_panel_session() == session_id
                                && launcher.selected_workspace_path() == Some(key.root.as_path())
                                && let Some(entries) = launcher.working_trees.peek(&key)
                            {
                                launcher.publish_working_tree(entries);
                                cx.notify();
                            }
                            if deferred.is_some_and(|deferred| {
                                deferred.server == launcher.server.key()
                                    && launcher.selected_workspace_path()
                                        == Some(deferred.root.as_path())
                            }) && launcher.right_panel_visible
                                && matches!(
                                    launcher.active_right_panel_surface(),
                                    Some(RightPanelSurface::Files | RightPanelSurface::File(_))
                                )
                            {
                                launcher.refresh_right_panel_working_tree(cx);
                            }
                        })
                        .ok();
                })
                .detach();
            }
        }
    }

    fn review_diff_source_label(source: ReviewDiffSource) -> String {
        match source {
            ReviewDiffSource::Uncommitted => tr!("diff.source_uncommitted"),
            ReviewDiffSource::Unstaged => tr!("diff.source_unstaged"),
            ReviewDiffSource::Staged => tr!("diff.source_staged"),
            ReviewDiffSource::Committed => tr!("diff.source_committed"),
            ReviewDiffSource::Branch => tr!("diff.source_branch"),
        }
    }

    /// Task-level review commands target the default repository.
    pub(super) fn set_right_panel_diff_source(
        &mut self,
        source: ReviewDiffSource,
        cx: &mut Context<Self>,
    ) {
        self.open_review(None, source, cx);
    }

    fn change_review_source(&mut self, source: ReviewDiffSource, cx: &mut Context<Self>) {
        self.open_review(self.right_panel_diff_target.repository.clone(), source, cx);
    }

    pub(super) fn select_review_repository(&mut self, repository: PathBuf, cx: &mut Context<Self>) {
        self.open_review(Some(repository), self.right_panel_diff_target.source, cx);
    }

    pub(super) fn open_review(
        &mut self,
        repository: Option<PathBuf>,
        source: ReviewDiffSource,
        cx: &mut Context<Self>,
    ) {
        let Some(workspace) = self.review_workspace() else {
            return;
        };
        let repository =
            repository.or_else(|| self.server.git.repositories.default_root(&workspace));
        self.set_review_target(
            ReviewTarget::new(self.server.key(), workspace, repository, source),
            cx,
        );
        self.open_right_panel_surface(RightPanelSurface::Diff, cx);
    }

    pub(super) fn active_review_repository(&self) -> Option<&Path> {
        if self.active_right_panel_surface() == Some(&RightPanelSurface::Diff)
            && self.right_panel_diff_target.server == Some(self.server.key())
        {
            self.right_panel_diff_target.repository.as_deref()
        } else {
            None
        }
    }

    fn review_workspace(&self) -> Option<PathBuf> {
        self.selected_workspace_path()
            .or_else(|| {
                self.selected_project()
                    .map(|project| project.path.as_path())
            })
            .map(Path::to_owned)
    }

    fn set_review_target(&mut self, target: ReviewTarget, cx: &mut Context<Self>) {
        if self.right_panel_diff_target != target {
            self.right_panel_diff_target = target;
            self.reset_review_content(cx);
        }
    }

    fn reset_review_content(&mut self, cx: &mut Context<Self>) {
        self.right_panel_diff_generation = self.right_panel_diff_generation.wrapping_add(1);
        self.right_panel_diff_selection.clear();
        self.right_panel_diff_snapshot = None;
        self.right_panel_diff_error = None;
        self.right_panel_diff_loading = false;
        self.right_panel_diff_selected_file = None;
        self.right_panel_diff_expanded_paths.clear();
        self.right_panel_diff_tree_cursor = None;
        self.right_panel_diff_tree_rows.borrow_mut().clear();
        self.right_panel_diff_tree_list_state.reset(0);
        self.right_panel_diff_list_state.reset(0);
        self.right_panel_diff_filter
            .update(cx, |input, cx| input.clear(cx));
    }

    /// A plain directory can contain multiple checkouts but has no diff of
    /// its own. Resume an initial review once shared discovery has finished.
    pub(super) fn review_repositories_ready(
        &mut self,
        workspace: &Path,
        confirmed_empty: bool,
        cx: &mut Context<Self>,
    ) {
        // A restored task can still have a review tab after the last checkout
        // disappeared. A partial scan or daemon error must leave it alone.
        if confirmed_empty
            && let Some(index) = self
                .right_panel_surfaces
                .iter()
                .position(|surface| *surface == RightPanelSurface::Diff)
        {
            self.right_panel_diff_target = ReviewTarget::default();
            self.reset_review_content(cx);
            self.close_right_panel_surface(index, cx);
            return;
        }
        if !matches!(
            self.active_right_panel_surface(),
            Some(RightPanelSurface::Diff)
        ) {
            return;
        }
        if self.right_panel_diff_target.server != Some(self.server.key())
            || self.right_panel_diff_target.workspace != workspace
            || self.right_panel_diff_target.repository.is_none()
        {
            self.refresh_right_panel_diff(cx);
        } else if let Some(root) = &self.right_panel_diff_target.repository
            && self
                .server
                .git
                .repositories
                .repository_missing(workspace, root)
        {
            self.reset_review_content(cx);
            self.right_panel_diff_error = Some(tr!("repositories.unavailable"));
        }
    }

    /// Never apply a reply to a different worktree, repository, source or task.
    fn refresh_right_panel_diff(&mut self, cx: &mut Context<Self>) {
        let Some(project_path) = self.review_workspace() else {
            self.reset_review_content(cx);
            self.right_panel_diff_error = Some(tr!("diff.unavailable"));
            return;
        };
        let session_id = self.selected_panel_session();
        let mut target = self.right_panel_diff_target.clone();
        if target.server != Some(self.server.key()) || target.workspace != project_path {
            target = ReviewTarget::new(
                self.server.key(),
                project_path.clone(),
                None,
                ReviewDiffSource::Uncommitted,
            );
        }
        if target.repository.is_none()
            && self.selected_project().is_some_and(|p| !p.is_projectless())
        {
            self.request_repository_snapshot(&project_path, cx);
            if !self.server.git.repositories.has_snapshot(&project_path) {
                self.set_review_target(target, cx);
                self.right_panel_diff_loading = true;
                cx.notify();
                return;
            }
            target.repository = self.server.git.repositories.default_root(&project_path);
        }
        self.set_review_target(target.clone(), cx);
        self.right_panel_diff_generation = self.right_panel_diff_generation.wrapping_add(1);
        self.right_panel_diff_loading = true;
        self.right_panel_diff_error = None;
        cx.notify();
        let origin = self.server.applied_connection();
        let key = PanelWorkspace {
            server: origin.key(),
            root: project_path,
        };
        if !self.right_panel_diff_requests.begin(&key) {
            return;
        }
        let generation = self.right_panel_diff_generation;
        let source = target.source;
        let repository = target.repository.clone();
        let had_snapshot = self.right_panel_diff_snapshot.is_some();
        let previous_directories = self
            .right_panel_diff_snapshot
            .as_ref()
            .map_or_else(HashSet::new, |snapshot| {
                review_diff_directory_paths(&snapshot.files)
            });
        let workspace = launcher_client::WorkspaceClient::new(origin.client.clone());
        cx.spawn(async move |launcher, cx| {
            let result = cx
                .background_executor()
                .spawn({
                    let project_path = key.root.clone();
                    async move {
                        match workspace.request(
                            launcher_client::WorkspaceOperation::CollectReviewDiff {
                                cwd: project_path,
                                repository,
                                source,
                            },
                        )? {
                            launcher_client::WorkspaceResult::ReviewDiff { data }
                                if data.source == source =>
                            {
                                Ok(crate::review_diff::parse_collected(&data))
                            }
                            _ => anyhow::bail!("the daemon returned an invalid diff response"),
                        }
                    }
                })
                .await;
            launcher
                .update(cx, |launcher, cx| {
                    if !launcher.server.accepts(&origin) {
                        return;
                    }
                    if let Some(deferred) = launcher.right_panel_diff_requests.finish_key(&key)
                        && launcher.server.key() == deferred.server
                        && launcher.right_panel_visible
                        && launcher.active_right_panel_surface() == Some(&RightPanelSurface::Diff)
                        && launcher.review_workspace() == Some(deferred.root)
                    {
                        launcher.refresh_right_panel_diff(cx);
                        return;
                    }
                    let still_current = launcher.selected_panel_session() == session_id
                        && launcher.right_panel_diff_generation == generation
                        && launcher.right_panel_diff_target == target
                        && launcher.review_workspace().as_ref() == Some(&key.root);
                    if !still_current {
                        return;
                    }

                    launcher.right_panel_diff_loading = false;
                    match result {
                        Ok(snapshot) => {
                            launcher.right_panel_diff_selection.clear();
                            let directories = review_diff_directory_paths(&snapshot.files);
                            if had_snapshot {
                                launcher
                                    .right_panel_diff_expanded_paths
                                    .retain(|path| directories.contains(path));
                                launcher
                                    .right_panel_diff_expanded_paths
                                    .extend(directories.difference(&previous_directories).cloned());
                            } else {
                                launcher.right_panel_diff_expanded_paths = directories;
                            }
                            let old = launcher.right_panel_diff_snapshot.as_deref();
                            let top = launcher.right_panel_diff_list_state.logical_scroll_top();
                            let tree_top = launcher
                                .right_panel_diff_tree_list_state
                                .logical_scroll_top();
                            let anchor = old.and_then(|old| snapshot.remap_line(old, top.item_ix));
                            launcher.right_panel_diff_selected_file = old
                                .and_then(|old| {
                                    snapshot
                                        .remap_file(old, launcher.right_panel_diff_selected_file?)
                                })
                                .or_else(|| (!snapshot.files.is_empty()).then_some(0));
                            let line_count = snapshot.lines.len();
                            launcher.right_panel_diff_snapshot = Some(Arc::new(snapshot));
                            launcher.right_panel_diff_error = None;
                            launcher.right_panel_diff_list_state.reset(line_count);
                            if let Some(item_ix) = anchor {
                                launcher
                                    .right_panel_diff_list_state
                                    .scroll_to(ListOffset { item_ix, ..top });
                            }
                            launcher.sync_right_panel_diff_tree_rows(cx);
                            let tree = &launcher.right_panel_diff_tree_list_state;
                            if had_snapshot && tree.item_count() > 0 {
                                tree.scroll_to(ListOffset {
                                    item_ix: tree_top.item_ix.min(tree.item_count() - 1),
                                    ..tree_top
                                });
                            }
                        }
                        Err(error) => {
                            let message = error.to_string();
                            if launcher.right_panel_diff_snapshot.is_some() {
                                launcher.show_toast(tr!("diff.refresh_failed", error = &message));
                            }
                            // Retain the previous view for reference, but never
                            // stage files from it until a fresh read succeeds.
                            launcher.right_panel_diff_error = Some(message);
                        }
                    }
                    cx.notify();
                })
                .ok();
        })
        .detach();
    }

    pub(super) fn sync_right_panel_diff_tree_rows(&mut self, cx: &mut Context<Self>) {
        let filter = self.right_panel_diff_filter.read(cx).content().to_owned();
        let previous_cursor_row = self
            .right_panel_diff_tree_cursor
            .and_then(|index| self.right_panel_diff_tree_rows.borrow().get(index).cloned());
        let rows = self
            .right_panel_diff_snapshot
            .as_ref()
            .map_or_else(Vec::new, |snapshot| {
                review_diff_tree_rows(
                    &snapshot.files,
                    &self.right_panel_diff_expanded_paths,
                    &filter,
                )
            });
        let cursor = previous_cursor_row
            .as_ref()
            .and_then(|previous| {
                rows.iter().position(|row| match (previous, row) {
                    (
                        ReviewDiffTreeRow::Directory { path: left, .. },
                        ReviewDiffTreeRow::Directory { path: right, .. },
                    ) => left == right,
                    (
                        ReviewDiffTreeRow::File {
                            file_index: left, ..
                        },
                        ReviewDiffTreeRow::File {
                            file_index: right, ..
                        },
                    ) => left == right,
                    _ => false,
                })
            })
            .or_else(|| {
                self.right_panel_diff_selected_file.and_then(|selected| {
                    rows.iter().position(|row| {
                        matches!(
                            row,
                            ReviewDiffTreeRow::File { file_index, .. }
                                if *file_index == selected
                        )
                    })
                })
            })
            .or_else(|| (!rows.is_empty()).then_some(0));
        let row_count = rows.len();
        *self.right_panel_diff_tree_rows.borrow_mut() = rows;
        self.right_panel_diff_tree_cursor = cursor;
        self.right_panel_diff_tree_list_state
            .reset_with_uniform_height(row_count, px(30.0));
    }

    fn toggle_right_panel_diff_directory(&mut self, path: String, cx: &mut Context<Self>) {
        if !self.right_panel_diff_expanded_paths.remove(&path) {
            self.right_panel_diff_expanded_paths.insert(path);
        }
        self.sync_right_panel_diff_tree_rows(cx);
        cx.notify();
    }

    fn select_right_panel_diff_file(&mut self, file_index: usize, cx: &mut Context<Self>) {
        self.right_panel_diff_selected_file = Some(file_index);
        if let Some(line) = self
            .right_panel_diff_snapshot
            .as_ref()
            .and_then(|snapshot| snapshot.files.get(file_index))
            .and_then(|file| file.diff_line)
        {
            // `scroll_to_reveal_item` bottom-aligns targets below the viewport,
            // which can reveal only the file header and leave its diff body
            // off-screen. A tree selection is an explicit jump, so top-anchor
            // the header and expose the content immediately below it.
            self.right_panel_diff_list_state
                .scroll_to(gpui::ListOffset {
                    item_ix: line,
                    offset_in_item: px(0.0),
                });
        }
        cx.notify();
    }

    fn right_panel_diff_tree_key_down(
        &mut self,
        event: &KeyDownEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let rows = self.right_panel_diff_tree_rows.borrow().clone();
        if rows.is_empty() {
            return;
        }
        let current = self
            .right_panel_diff_tree_cursor
            .filter(|index| *index < rows.len())
            .unwrap_or(0);
        let key = event.keystroke.key.as_str();
        let target = match key {
            "up" => Some(current.saturating_sub(1)),
            "down" => Some((current + 1).min(rows.len() - 1)),
            "home" => Some(0),
            "end" => Some(rows.len() - 1),
            "left" => match &rows[current] {
                ReviewDiffTreeRow::Directory {
                    path,
                    expanded: true,
                    ..
                } => {
                    self.toggle_right_panel_diff_directory(path.clone(), cx);
                    None
                }
                ReviewDiffTreeRow::Directory { depth, .. }
                | ReviewDiffTreeRow::File { depth, .. } => {
                    rows[..current].iter().rposition(|row| {
                        matches!(
                            row,
                            ReviewDiffTreeRow::Directory {
                                depth: parent_depth,
                                ..
                            } if *parent_depth < *depth
                        )
                    })
                }
            },
            "right" => match &rows[current] {
                ReviewDiffTreeRow::Directory {
                    path,
                    expanded: false,
                    ..
                } => {
                    self.toggle_right_panel_diff_directory(path.clone(), cx);
                    None
                }
                ReviewDiffTreeRow::Directory { depth, .. }
                    if rows.get(current + 1).is_some_and(|row| match row {
                        ReviewDiffTreeRow::Directory {
                            depth: child_depth, ..
                        }
                        | ReviewDiffTreeRow::File {
                            depth: child_depth, ..
                        } => child_depth > depth,
                    }) =>
                {
                    Some(current + 1)
                }
                _ => None,
            },
            "enter" | "space" => {
                match &rows[current] {
                    ReviewDiffTreeRow::Directory { path, .. } => {
                        self.toggle_right_panel_diff_directory(path.clone(), cx)
                    }
                    ReviewDiffTreeRow::File { file_index, .. } => {
                        self.select_right_panel_diff_file(*file_index, cx)
                    }
                }
                None
            }
            _ => return,
        };
        if let Some(target) = target {
            self.right_panel_diff_tree_cursor = Some(target);
            self.right_panel_diff_tree_list_state
                .scroll_to_reveal_item(target);
            cx.notify();
        }
        cx.stop_propagation();
    }
}

/// Loading skeleton for the right-panel diff view while `git diff` runs off
/// the UI thread, shaped like a file header + hunk rows + file-tree rail.
fn render_right_panel_diff_skeleton(theme: &Theme) -> AnyElement {
    let hunk_card = || {
        div()
            .rounded(tokens::radius::md())
            .border_1()
            .border_color(theme.border)
            .bg(theme.surface)
            .p(tokens::space::md())
            .flex()
            .flex_col()
            .gap(tokens::space::sm())
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(tokens::space::sm())
                    .child(skeleton::line(160.0, 11.0, theme))
                    .child(div().flex_1())
                    .child(skeleton::line(36.0, 10.0, theme)),
            )
            .child(skeleton::line_full(10.0, theme))
            .child(skeleton::line(240.0, 10.0, theme))
            .child(skeleton::line(190.0, 10.0, theme))
    };

    skeleton::pulse(
        div()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .p(tokens::space::lg())
            .flex()
            .flex_col()
            .gap(tokens::space::md())
            .child(hunk_card())
            .child(hunk_card()),
    )
}
