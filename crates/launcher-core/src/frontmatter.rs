/// Split an optional leading YAML frontmatter block (`---\n...\n---`) from its
/// Markdown body.
///
/// Handles an optional leading UTF-8 BOM, CRLF/LF line endings, and empty
/// frontmatter blocks (`---\n---`), while avoiding false matches against
/// horizontal rules (`----`) or `---` mid-line.
pub(crate) fn split_frontmatter(contents: &str) -> (Option<&str>, &str) {
    let text = contents.strip_prefix('\u{feff}').unwrap_or(contents);
    let after_open = if let Some(rest) = text.strip_prefix("---\r\n") {
        rest
    } else if let Some(rest) = text.strip_prefix("---\n") {
        rest
    } else {
        return (None, text);
    };

    // Empty frontmatter block: `---\n---`
    if let Some(rest) = after_open.strip_prefix("---") {
        if rest.is_empty() || rest.starts_with('\n') || rest.starts_with("\r\n") {
            let body = rest
                .strip_prefix("\r\n")
                .or_else(|| rest.strip_prefix('\n'))
                .unwrap_or(rest);
            return (Some(""), body);
        }
    }

    // Scan line by line for a closing `---` on its own line.
    let mut offset = 0usize;
    for line in after_open.split_inclusive('\n') {
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed == "---" {
            let block = &after_open[..offset];
            let body = &after_open[offset + line.len()..];
            return (Some(block), body);
        }
        offset += line.len();
    }

    (None, text)
}

/// Parse the leading YAML frontmatter block used by commands and skills.
///
/// Unknown and unsupported values are ignored so a hand-written prompt still
/// stays listed. YAML syntax, including folded and literal block scalars, is
/// handled by `serde-saphyr`.
pub(crate) fn parse_frontmatter_fields<'a>(
    contents: &'a str,
    mut visit: impl FnMut(&str, String),
) -> &'a str {
    let (Some(block), body) = split_frontmatter(contents) else {
        return contents;
    };

    if !block.trim().is_empty()
        && let Ok(fields) =
            serde_saphyr::from_str::<serde_json::Map<String, serde_json::Value>>(block)
    {
        for (key, value) in fields {
            if let Some(value) = frontmatter_value(value) {
                visit(&key, value);
            }
        }
    }

    body.trim_start_matches(['\r', '\n'])
}

/// Render a `SKILL.md` document while preserving any existing unknown
/// frontmatter fields (such as `allowed-tools`, `license`, `compatibility`,
/// `metadata`, or `argument-hint`) from `existing_contents`.
pub(crate) fn upsert_frontmatter_fields(
    existing_contents: Option<&str>,
    name: &str,
    description: &str,
    body: &str,
) -> String {
    let mut extra_lines: Vec<String> = Vec::new();
    if let Some(existing) = existing_contents
        && let (Some(block), _) = split_frontmatter(existing)
    {
        let mut skipping_block_scalar = false;
        for line in block.lines() {
            let is_indented = line.starts_with(' ') || line.starts_with('\t');
            if skipping_block_scalar {
                if is_indented || line.trim().is_empty() {
                    continue;
                }
                skipping_block_scalar = false;
            }
            let trimmed_start = line.trim_start();
            if !is_indented
                && let Some((key, _)) = trimmed_start.split_once(':')
                && matches!(key.trim(), "name" | "description")
            {
                skipping_block_scalar = true;
                continue;
            }
            extra_lines.push(line.trim_end_matches('\r').to_owned());
        }
        while extra_lines.last().is_some_and(|l| l.trim().is_empty()) {
            extra_lines.pop();
        }
    }

    let mut out = String::from("---\n");
    out.push_str("name: ");
    out.push_str(&yaml_scalar(name));
    out.push('\n');
    let trimmed_desc = description.trim();
    if !trimmed_desc.is_empty() {
        out.push_str("description: ");
        out.push_str(&yaml_scalar(trimmed_desc));
        out.push('\n');
    }
    for line in extra_lines {
        out.push_str(&line);
        out.push('\n');
    }
    out.push_str("---\n");
    let body_trimmed = body.trim_start_matches(['\r', '\n']);
    if !body_trimmed.is_empty() {
        out.push('\n');
        out.push_str(body_trimmed);
        if !out.ends_with('\n') {
            out.push('\n');
        }
    }
    out
}

pub(crate) fn yaml_scalar(value: &str) -> String {
    let clean = value.replace(['\r', '\n'], " ");
    let lower = clean.to_ascii_lowercase();
    let looks_like_keyword = matches!(
        lower.as_str(),
        "true" | "false" | "null" | "~" | "yes" | "no" | "on" | "off" | "y" | "n"
    );
    let looks_like_number = clean.parse::<f64>().is_ok()
        || clean.starts_with("0x")
        || clean.starts_with("0X")
        || clean.starts_with("0o")
        || clean.starts_with("0O");
    let needs_quotes = clean.is_empty()
        || looks_like_keyword
        || looks_like_number
        || clean.ends_with(':')
        || clean.contains(": ")
        || clean.contains(" #")
        || clean.starts_with('#')
        || clean.starts_with([
            '-', '?', ':', '[', ']', '{', '}', ',', '&', '*', '!', '|', '>', '\'', '"', '%', '@',
            '`', ' ',
        ])
        || clean.ends_with(' ')
        || clean.chars().any(|c| c.is_control());
    if !needs_quotes {
        return clean;
    }
    let escaped = clean
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\t', "\\t");
    format!("\"{escaped}\"")
}

fn frontmatter_value(value: serde_json::Value) -> Option<String> {
    let value = match value {
        serde_json::Value::String(value) => value,
        // Preserve the bracket notation historically accepted by command
        // metadata such as `argument-hint: [pr-number]`.
        serde_json::Value::Array(values) => {
            let values = values
                .into_iter()
                .map(|value| value.as_str().map(str::to_owned))
                .collect::<Option<Vec<_>>>()?;
            format!("[{}]", values.join(", "))
        }
        serde_json::Value::Bool(value) => value.to_string(),
        serde_json::Value::Number(value) => value.to_string(),
        serde_json::Value::Null | serde_json::Value::Object(_) => return None,
    };
    let value = value.trim();
    (!value.is_empty()).then(|| value.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upsert_preserves_unknown_frontmatter_and_quotes_trailing_colon() {
        let existing = "\u{feff}---\nname: old\ndescription: old desc\nallowed-tools: [Bash, Read]\nlicense: MIT\n---\n\nOld body\n";
        let rendered =
            upsert_frontmatter_fields(Some(existing), "new-skill", "Deploy:", "New body");
        assert!(rendered.contains("allowed-tools: [Bash, Read]"));
        assert!(rendered.contains("license: MIT"));
        assert!(rendered.contains("description: \"Deploy:\""));

        let mut parsed_name = None;
        let mut parsed_desc = None;
        let body = parse_frontmatter_fields(&rendered, |k, v| match k {
            "name" => parsed_name = Some(v),
            "description" => parsed_desc = Some(v),
            _ => {}
        });
        assert_eq!(parsed_name.as_deref(), Some("new-skill"));
        assert_eq!(parsed_desc.as_deref(), Some("Deploy:"));
        assert_eq!(body.trim(), "New body");
    }

    #[test]
    fn empty_frontmatter_and_horizontal_rule_handled_cleanly() {
        let (fm, body) = split_frontmatter("---\n---\nHello");
        assert_eq!(fm, Some(""));
        assert_eq!(body, "Hello");

        let (fm2, body2) = split_frontmatter("----\nNot frontmatter");
        assert_eq!(fm2, None);
        assert_eq!(body2, "----\nNot frontmatter");
    }
}
