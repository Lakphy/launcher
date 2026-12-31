//! Shared inline annotations for drafts and the visible text of user messages.
//! Parsing only reads in-memory indexes and uses UTF-8 offsets in the
//! supplied text. Preview and open actions run separately on input events.

use super::*;
use crate::composer_complete::{CommandScope, FileEntry, SlashCommand};
use crate::input::{HoveredTagPayload, SemanticTag, SemanticTagInfo};
use crate::md::render::{PromptTagEvent, PromptTagHandler};
use crate::md::selection::TextKey;
use crate::theme::TagTone;

#[derive(Clone, Copy, PartialEq, Eq)]
enum PromptMode {
    Editing,
    Sent,
}

const PROMPT_PREVIEW_PREFIX: &str = "prompt:";

fn preview_id(key: &TextKey) -> String {
    format!("{PROMPT_PREVIEW_PREFIX}{}:{}", key.row, key.index)
}

impl Launcher {
    pub(super) fn make_prompt_tag_handler(launcher: WeakEntity<Self>) -> PromptTagHandler {
        Rc::new(move |key, event, window, cx| {
            let _ = launcher.update(cx, |this, cx| {
                this.handle_prompt_tag(key, event, window, cx);
            });
        })
    }

    pub(super) fn has_prompt_tag_preview(&self) -> bool {
        self.composer_tag_hover
            .as_ref()
            .is_some_and(|hovered| hovered.id.starts_with(PROMPT_PREVIEW_PREFIX))
    }

    fn handle_prompt_tag(
        &mut self,
        key: &TextKey,
        event: PromptTagEvent<'_>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            PromptTagEvent::Preview(tag, bounds) => {
                let next = HoveredPathTag {
                    id: preview_id(key),
                    tone: tag.tone,
                    icon: tag.icon,
                    bounds,
                    over_close: false,
                    payload: tag.payload.clone(),
                };
                if self.composer_tag_hover.as_ref() != Some(&next) {
                    self.set_composer_tag_hover(Some(next), cx);
                }
            }
            PromptTagEvent::Dismiss => {
                // Paragraphs are virtualized and their leave notifications
                // can arrive after a different paragraph has taken over.
                if self
                    .composer_tag_hover
                    .as_ref()
                    .is_some_and(|tag| tag.id == preview_id(key))
                {
                    self.set_composer_tag_hover(None, cx);
                }
            }
            PromptTagEvent::Open(tag) => match &tag.payload {
                HoveredTagPayload::Attachment(item) if item.is_image => {
                    self.open_composer_tag_preview(item.clone(), window, cx);
                }
                HoveredTagPayload::Attachment(item) => {
                    self.open_activity_file(&item.path.to_string_lossy(), cx);
                }
                HoveredTagPayload::Mention { path, .. } => self.open_activity_file(path, cx),
                // Historical commands and skills are informational only.
                HoveredTagPayload::Command { .. } => {}
            },
        }
    }

    /// Both sources advance monotonically. Either one invalidates cached
    /// annotations, including a switch to a workspace with no index yet.
    pub(super) fn prompt_tag_revision(&self) -> u64 {
        self.slash_command_index_generation
            .wrapping_add(self.mention_file_index_generation)
    }

    pub(super) fn sent_semantic_tags(
        &self,
        content: &str,
        excluded: &[Range<usize>],
    ) -> Vec<SemanticTag> {
        extract_semantic_tags(
            content,
            excluded,
            &self.slash_command_index,
            &self.mention_file_index,
            PromptMode::Sent,
        )
    }

    pub(super) fn sync_composer_semantic_tags(&mut self, cx: &mut Context<Self>) {
        let composer = self.composer.read(cx);
        let tags = extract_semantic_tags(
            composer.content(cx),
            &composer.path_span_ranges(cx),
            &self.slash_command_index,
            &self.mention_file_index,
            PromptMode::Editing,
        );
        self.composer
            .update(cx, |composer, cx| composer.set_semantic_tags(tags, cx));
    }
}

/// Keep the original shallow-first order for fuzzy completion. Most paths
/// already identify themselves by a slash or extension. Only ambiguous names
/// and exceptions need an exact lookup, built once on the discovery worker.
#[derive(Default)]
pub(super) struct MentionFiles {
    pub(super) entries: Vec<FileEntry>,
    exceptions: HashMap<String, bool>,
}

impl MentionFiles {
    pub(super) fn new(entries: Vec<FileEntry>) -> Self {
        let exceptions = entries
            .iter()
            .filter(|entry| infer_file_mention(&entry.path) != Some(entry.is_dir))
            .map(|entry| (entry.path.clone(), entry.is_dir))
            .collect();
        Self {
            entries,
            exceptions,
        }
    }

    fn classify(&self, mention: &str) -> Option<bool> {
        self.exceptions
            .get(mention)
            .copied()
            .or_else(|| infer_file_mention(mention))
    }
}

pub(super) fn is_standard_text_file(name: &str) -> bool {
    matches!(
        name,
        "README" | "LICENSE" | "Makefile" | "Dockerfile" | "Justfile"
    )
}

fn command_tag_tone(scope: CommandScope) -> TagTone {
    match scope {
        CommandScope::Skill => TagTone::Skill,
        CommandScope::Builtin | CommandScope::Launcher => TagTone::CommandBuiltin,
        CommandScope::Project | CommandScope::User => TagTone::CommandCustom,
    }
}

fn command_tag_icon(scope: CommandScope) -> &'static str {
    match scope {
        CommandScope::Skill => "icons/sparkle.svg",
        CommandScope::Builtin | CommandScope::Launcher => "icons/command.svg",
        CommandScope::Project | CommandScope::User => "icons/slash.svg",
    }
}

// merge_reported_commands orders entries by (display rank, name). Binary
// search that same list so autocomplete and the parser share one catalog.
fn lookup_command<'a>(
    commands: &'a [SlashCommand],
    name: &str,
    at_prompt_start: bool,
) -> Option<&'a SlashCommand> {
    let lookup = |scope: CommandScope, key: &str| {
        let target = (scope.display_rank(), key);
        commands
            .binary_search_by(|cmd| (cmd.scope.display_rank(), cmd.name.as_str()).cmp(&target))
            .ok()
            .map(|index| &commands[index])
    };
    if at_prompt_start {
        // Launcher and Builtin share the same display rank.
        for scope in [
            CommandScope::Builtin,
            CommandScope::Project,
            CommandScope::User,
        ] {
            if let Some(command) = lookup(scope, name) {
                return Some(command);
            }
        }
    }
    lookup(CommandScope::Skill, name)
        .or_else(|| lookup(CommandScope::Skill, name.strip_prefix("skill:")?))
}

fn infer_file_mention(mention: &str) -> Option<bool> {
    if mention.is_empty() {
        return None;
    }
    let trimmed = mention.trim_end_matches('/');
    if trimmed.is_empty() {
        return None;
    }
    if mention.ends_with('/') {
        return Some(true);
    }
    if trimmed.contains('/')
        || is_standard_text_file(trimmed)
        || Path::new(trimmed)
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| !ext.is_empty() && ext.chars().all(|c| c.is_ascii_alphanumeric()))
    {
        return Some(false);
    }
    None
}

/// Excluded ranges are sorted by start so the parser can walk them once.
/// A draft keeps the last token open for autocomplete. In a submitted
/// message, EOF closes the token just like whitespace.
fn extract_semantic_tags(
    content: &str,
    mut excluded: &[Range<usize>],
    commands: &[SlashCommand],
    files: &MentionFiles,
    mode: PromptMode,
) -> Vec<SemanticTag> {
    if !content.contains('@') && !content.contains('/') {
        return Vec::new();
    }
    let mut tags = Vec::new();
    let mut cursor = 0;
    while cursor < content.len() {
        let at_prompt_start = cursor == 0;
        let Some(ws_rel) = content[cursor..].find(|c: char| !c.is_whitespace()) else {
            break;
        };
        let token_start = cursor + ws_rel;
        let token_end = content[token_start..]
            .find(char::is_whitespace)
            .map_or(content.len(), |idx| token_start + idx);
        cursor = token_end;

        if token_end == content.len() && mode == PromptMode::Editing {
            break;
        }
        while excluded
            .first()
            .is_some_and(|range| range.end <= token_start)
        {
            excluded = &excluded[1..];
        }
        let blocked = |range: &Range<usize>| {
            excluded
                .iter()
                .take_while(|span| span.start < range.end)
                .any(|span| span.end > range.start)
        };
        let token = &content[token_start..token_end];
        let token_range = token_start..token_end;

        if let Some(raw_name) = token.strip_prefix('/')
            && !raw_name.is_empty()
            && !blocked(&token_range)
            && let Some(cmd) = lookup_command(commands, raw_name, at_prompt_start)
        {
            tags.push(SemanticTag {
                range: token_range,
                sigil_len: 1,
                id: format!("cmd:{token_start}:{raw_name}"),
                tone: command_tag_tone(cmd.scope),
                icon: command_tag_icon(cmd.scope),
                info: SemanticTagInfo::Command {
                    name: cmd.name.clone(),
                    scope: cmd.scope,
                    argument_hint: cmd.argument_hint.clone(),
                    description: crate::composer_complete::localized_command_description(cmd),
                },
            });
            continue;
        }

        if let Some(rel_at) = token.find('@') {
            // A path in a URL can contain a slash followed by @. Keep the
            // entire token available to the normal link renderer.
            if token[..rel_at].contains("://")
                || token
                    .get(..4)
                    .is_some_and(|s| s.eq_ignore_ascii_case("www."))
            {
                continue;
            }
            let at_pos = token_start + rel_at;
            let boundary_ok = at_pos == 0
                || content[..at_pos]
                    .chars()
                    .next_back()
                    .is_some_and(crate::composer_complete::is_mention_boundary_before);
            let range = at_pos..token_end;
            if !boundary_ok || at_pos + 1 >= token_end || blocked(&range) {
                continue;
            }
            let mention = &content[at_pos + 1..token_end];
            let Some(is_dir) = files.classify(mention) else {
                continue;
            };
            let icon = if is_dir {
                "icons/folder.svg"
            } else {
                right_panel::file_icon_for_path(mention)
            };
            tags.push(SemanticTag {
                range,
                sigil_len: 1,
                id: format!("mention:{at_pos}:{mention}"),
                tone: TagTone::Mention,
                icon,
                info: SemanticTagInfo::Mention {
                    path: mention.to_owned(),
                    is_dir,
                },
            });
        }
    }
    tags
}

#[cfg(test)]
mod tests {
    use super::*;

    fn catalog() -> Vec<SlashCommand> {
        let commands = vec![
            SlashCommand {
                name: "find-skills".into(),
                description: "Discover skills".into(),
                scope: CommandScope::Skill,
                argument_hint: Some("<query>".into()),
                template: None,
                bridged: false,
                description_key: None,
            },
            SlashCommand {
                name: "commit".into(),
                description: "Commit changes".into(),
                scope: CommandScope::Launcher,
                argument_hint: None,
                template: None,
                bridged: false,
                description_key: None,
            },
            SlashCommand {
                name: "review".into(),
                description: "Project review".into(),
                scope: CommandScope::Project,
                argument_hint: None,
                template: None,
                bridged: false,
                description_key: None,
            },
        ];
        crate::composer_complete::merge_reported_commands(&commands, &[])
    }

    #[test]
    fn extract_semantic_tags_distinguishes_skills_commands_and_mentions() {
        let commands = catalog();
        let files = MentionFiles::new(vec![
            FileEntry {
                path: "src/input.rs".into(),
                is_dir: false,
            },
            FileEntry {
                path: "src/app/".into(),
                is_dir: true,
            },
        ]);
        let parse =
            |text: &str| extract_semantic_tags(text, &[], &commands, &files, PromptMode::Editing);

        // Mid-typing without trailing space stays plain text for autocomplete.
        assert!(parse("/find-skills").is_empty());
        assert!(parse("@src/input.rs").is_empty());

        // Committed skill + file mention + folder mention get distinct tones.
        let text = "/find-skills inspect @src/input.rs and @src/app/ please";
        let tags = parse(text);
        assert_eq!(tags.len(), 3);
        assert_eq!(tags[0].tone, TagTone::Skill);
        assert_eq!(tags[0].icon, "icons/sparkle.svg");
        assert_eq!(&text[tags[0].range.clone()], "/find-skills");
        assert_eq!(tags[1].tone, TagTone::Mention);
        assert_eq!(&text[tags[1].range.clone()], "@src/input.rs");
        assert_eq!(tags[2].tone, TagTone::Mention);
        assert_eq!(tags[2].icon, "icons/folder.svg");

        // Builtin/Launcher vs Project/User commands get distinct theme tones at prompt start.
        let builtin = parse("/commit now");
        assert_eq!(builtin[0].tone, TagTone::CommandBuiltin);
        assert_eq!(builtin[0].icon, "icons/command.svg");
        let custom = parse("/review diff");
        assert_eq!(custom[0].tone, TagTone::CommandCustom);
        assert_eq!(custom[0].icon, "icons/slash.svg");

        // Mid-prompt slash only pillifies skills, never session/project commands.
        let mid_text =
            "请用 /find-skills 检查一下 /commit 和 /review 以及看看@/Users/test/demo.rs ";
        let mid_tags = parse(mid_text);
        assert_eq!(mid_tags.len(), 2);
        assert_eq!(mid_tags[0].tone, TagTone::Skill);
        assert_eq!(&mid_text[mid_tags[0].range.clone()], "/find-skills");
        assert_eq!(mid_tags[1].tone, TagTone::Mention);
        assert_eq!(&mid_text[mid_tags[1].range.clone()], "@/Users/test/demo.rs");

        // Unrecognized slash paths and email addresses are never pillified.
        assert!(parse("/usr/local/bin mail user@example.com ").is_empty());
    }

    #[test]
    fn sent_prompts_close_the_last_token_without_changing_visible_offsets() {
        let commands = catalog();
        let files = MentionFiles::default();
        for text in [
            "/find-skills",
            "  /review",
            "🙂 看看@src/input.rs",
            "请用 /skill:find-skills",
            "查看 @src/app/",
            "参考 @Makefile",
        ] {
            let sent = extract_semantic_tags(text, &[], &commands, &files, PromptMode::Sent);
            let draft = extract_semantic_tags(
                &format!("{text} "),
                &[],
                &commands,
                &files,
                PromptMode::Editing,
            );
            assert_eq!(sent, draft, "{text}");
            assert_eq!(sent.len(), 1);
            assert_eq!(sent[0].range.end, text.len());
            assert!(text[sent[0].range.clone()].starts_with(['@', '/']));
        }
    }

    #[test]
    fn exclusions_cover_multitoken_paths_and_leave_unrelated_mentions_intact() {
        let commands = catalog();
        let files = MentionFiles::default();
        let text = "/review /tmp/图 @src/file.rs /find-skills 还有@README";
        let excluded = [
            0.."/review".len(),
            text.find("/tmp").unwrap()..text.find(" 还有").unwrap(),
        ];
        let tags = extract_semantic_tags(text, &excluded, &commands, &files, PromptMode::Sent);
        assert_eq!(tags.len(), 1);
        assert_eq!(&text[tags[0].range.clone()], "@README");
    }

    #[test]
    fn history_ignores_urls_email_and_unrecognized_names_without_discovery() {
        let text = "https://example.com/@src/file.rs www.example.com/@a.rs user@example.com @alice /unknown";
        let tags = extract_semantic_tags(
            text,
            &[],
            &catalog(),
            &MentionFiles::default(),
            PromptMode::Sent,
        );
        assert!(tags.is_empty());
    }

    fn large_workspace() -> MentionFiles {
        let mut entries: Vec<_> = (1..crate::composer_complete::FILE_INDEX_CAP)
            .map(|index| FileEntry {
                path: format!("src/file-{index}.rs"),
                is_dir: false,
            })
            .collect();
        entries.push(FileEntry {
            path: "BuildRules".into(),
            is_dir: false,
        });
        MentionFiles::new(entries)
    }

    #[test]
    fn large_workspaces_only_index_ambiguous_names_for_exact_matching() {
        let files = large_workspace();
        assert_eq!(files.exceptions.len(), 1);
        assert_eq!(files.classify("BuildRules"), Some(false));
        assert_eq!(files.classify("src/file-1.rs"), Some(false));
        assert_eq!(files.classify("unknown"), None);
        assert_eq!(MentionFiles::default().classify("BuildRules"), None);
    }

    #[test]
    #[ignore = "manual performance measurement"]
    fn benchmark_prompt_tag_cache() {
        use crate::md::render::MarkdownView;
        use std::{hint::black_box, time::Instant};

        let files = large_workspace();
        let commands = catalog();
        for repeats in [1, 128] {
            let text = "用 /find-skills 检查 @src/file-1.rs 和 @BuildRules ".repeat(repeats);
            let source = text.trim_end();
            let mut view = MarkdownView::new();
            let mut parses = 0;
            let mut update = || {
                view.set_prompt(black_box(source), &[], 1, |text, excluded| {
                    parses += 1;
                    let tags =
                        extract_semantic_tags(text, excluded, &commands, &files, PromptMode::Sent);
                    assert_eq!(tags.len(), 3 * repeats);
                    tags
                });
                black_box(&view);
            };
            let started = Instant::now();
            update();
            let cold = started.elapsed();
            let started = Instant::now();
            for _ in 0..100_000 {
                update();
            }
            let warm = started.elapsed();
            assert_eq!(parses, 1);
            eprintln!(
                "{} files, {} tags: cold parse {cold:?}, 100k cache hits {warm:?}",
                files.entries.len(),
                repeats * 3
            );
        }
    }
}
