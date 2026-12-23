//! Parse link syntax without interpreting paths on the client OS. Only the
//! daemon can resolve a drive, a relative path, or a symlink in its workspace.
use std::path::PathBuf;

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct FileTarget {
    pub path: PathBuf,
    pub location: Option<(usize, usize)>,
}

pub(crate) fn external(target: &str) -> bool {
    let Some((scheme, rest)) = target.split_once(':') else {
        return false;
    };
    (scheme.eq_ignore_ascii_case("mailto")
        || (rest.starts_with("//")
            && (scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https"))))
        && url::Url::parse(target).is_ok_and(|url| !is_host_preview(&url))
}

pub(crate) fn public_image(target: &str) -> bool {
    let Ok(url) = url::Url::parse(target) else {
        return false;
    };
    matches!(url.scheme(), "http" | "https") && !is_host_preview(&url)
}

pub(crate) fn is_host_preview(url: &url::Url) -> bool {
    if !matches!(url.scheme(), "http" | "https") {
        return false;
    }
    match url.host() {
        Some(url::Host::Domain(host)) => {
            let host = host.trim_end_matches('.');
            host == "localhost" || host.ends_with(".localhost")
        }
        Some(url::Host::Ipv4(ip)) => ip.is_loopback() || ip.is_unspecified(),
        Some(url::Host::Ipv6(ip)) => {
            ip.is_loopback()
                || ip.is_unspecified()
                || ip
                    .to_ipv4_mapped()
                    .is_some_and(|ip| ip.is_loopback() || ip.is_unspecified())
        }
        None => false,
    }
}

/// Shells and Markdown often omit the scheme of a dev server. Require an
/// explicit port so source references such as "hello.rs:42" stay files.
pub(crate) fn bare_preview(target: &str) -> Option<url::Url> {
    let authority = target.split(['/', '?', '#']).next()?;
    let (host, port) = authority.rsplit_once(':')?;
    if host.is_empty()
        || host.contains(['@', '\\'])
        || port.is_empty()
        || !port.bytes().all(|c| c.is_ascii_digit())
    {
        return None;
    }
    let url = url::Url::parse(&format!("http://{target}")).ok()?;
    is_host_preview(&url).then_some(url)
}

fn positive(value: &str) -> Option<usize> {
    if value.bytes().all(|c| c.is_ascii_digit()) {
        value.parse::<usize>().ok().filter(|n| *n > 0)
    } else {
        None
    }
}

fn split_location(target: &str) -> Option<(&str, (usize, usize))> {
    if let Some((path, fragment)) = target.rsplit_once('#')
        && let Some(line_column) = fragment.strip_prefix(['L', 'l'])
    {
        let (line, column) = line_column
            .split_once(['C', 'c'])
            .unwrap_or((line_column, "1"));
        return Some((path, (positive(line)?, positive(column)?)));
    }
    let (prefix, last) = target.rsplit_once(':')?;
    let last = positive(last)?;
    if let Some((path, line)) = prefix.rsplit_once(':')
        && let Some(line) = positive(line)
    {
        Some((path, (line, last)))
    } else {
        Some((prefix, (last, 1)))
    }
}

fn drive(path: &str) -> bool {
    matches!(
        path.as_bytes(),
        [b'a'..=b'z' | b'A'..=b'Z', b':', b'/' | b'\\', ..]
    )
}

/// A Unix basename may contain a literal backslash even on a Windows client.
pub(crate) fn parent(root: &str, path: &str) -> Option<PathBuf> {
    let windows = drive(root) || root.starts_with(r"\\") || root.starts_with("//");
    path.rsplit_once(|ch| ch == '/' || (windows && ch == '\\'))
        .map(|(dir, _)| PathBuf::from(dir))
}

pub(crate) fn file_target(raw: &str) -> Option<FileTarget> {
    let raw = raw.trim();
    if raw.starts_with('#') || raw.starts_with("//") {
        return None;
    }
    let (mut path, location) =
        split_location(raw).map_or((raw, None), |(path, pos)| (path, Some(pos)));
    let unc;
    let file_url = path
        .get(..5)
        .is_some_and(|s| s.eq_ignore_ascii_case("file:"));
    if file_url {
        path = &path[5..];
        if let Some(rest) = path.strip_prefix("//") {
            if rest.starts_with('/') {
                path = rest;
            } else if rest
                .get(..10)
                .is_some_and(|s| s.eq_ignore_ascii_case("localhost/"))
            {
                path = &rest[9..];
            } else {
                unc = path.replace('/', "\\");
                path = &unc;
            }
        } else if !path.starts_with('/') {
            return None;
        }
        if let Some(rest) = path.strip_prefix('/')
            && drive(rest)
        {
            path = rest;
        }
    }
    if !drive(path)
        && let Some((scheme, _)) = path.split_once(':')
        && scheme
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphabetic)
        && scheme
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"+.-".contains(&b))
    {
        return None;
    }
    let mut decoded = percent_decode_file_path(path);
    if file_url && decoded.strip_prefix('/').is_some_and(drive) {
        decoded.remove(0);
    }
    if decoded.is_empty() || decoded.chars().any(char::is_control) {
        return None;
    }
    Some(FileTarget {
        path: PathBuf::from(decoded),
        location,
    })
}

pub(crate) fn file_offset(text: &str, (line, column): (usize, usize)) -> usize {
    let mut start = 0;
    for _ in 1..line {
        let Some(end) = text[start..].find('\n') else {
            return text.len();
        };
        start += end + 1;
    }
    start
        + text[start..]
            .chars()
            .take_while(|c| !matches!(c, '\r' | '\n'))
            .take(column.saturating_sub(1))
            .map(char::len_utf8)
            .sum::<usize>()
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn percent_decode_file_path(path: &str) -> String {
    let bytes = path.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%'
            && let (Some(high), Some(low)) = (
                bytes.get(index + 1).copied().and_then(hex_value),
                bytes.get(index + 2).copied().and_then(hex_value),
            )
        {
            decoded.push(high << 4 | low);
            index += 3;
        } else {
            decoded.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(decoded).unwrap_or_else(|_| path.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn recognizes_bare_loopback_links_but_keeps_file_locations() {
        for raw in ["localhost:4000", "[::1]:4000/x", "127.0.0.1:3000/?q=abc"] {
            assert_eq!(bare_preview(raw).unwrap().scheme(), "http");
        }
        for raw in [
            "hello.rs:42",
            "C:\\main.rs:8",
            "example.net:3000",
            "localhost/foo",
        ] {
            assert!(bare_preview(raw).is_none());
        }
    }
    #[test]
    fn markdown_uses_the_host_separator() {
        assert_eq!(parent("/unix", r"dir/name\part.md"), Some("dir".into()));
        assert_eq!(
            parent("C:/work", r"dir/sub\page.md"),
            Some("dir/sub".into())
        );
        assert_eq!(
            parent(r"\\server\share", r"dir\page.md"),
            Some("dir".into())
        );
    }

    #[test]
    fn preserves_host_path_syntax_and_positions() {
        for (raw, expected, location) in [
            ("../notes/file.md:21", "../notes/file.md", Some((21, 1))),
            (
                "file:///dir/My%20File.rs#L8C3",
                "/dir/My File.rs",
                Some((8, 3)),
            ),
            (
                "file:///C:/work/main.rs:9:2",
                "C:/work/main.rs",
                Some((9, 2)),
            ),
            ("file://server/share/code", r"\\server\share\code", None),
            (r"C:\work\main.rs:9:2", r"C:\work\main.rs", Some((9, 2))),
            ("file://localhost/work/a%23b", "/work/a#b", None),
            (
                "file:///C%3A/work/%23L2.cs#L2C2",
                "C:/work/#L2.cs",
                Some((2, 2)),
            ),
        ] {
            assert_eq!(
                file_target(raw),
                Some(FileTarget {
                    path: expected.into(),
                    location
                })
            );
        }
        for raw in [
            "#abc",
            "javascript:alert(1)",
            "data:image/x",
            "//example.com",
            "https://example.com/a:21",
            "x%00.txt",
        ] {
            assert_eq!(file_target(raw), None);
        }
        assert!(external("https://example.com/a:21"));
        assert!(!external("file:///foo"));
        assert!(!external("http://127.0.0.1:4000"));
    }

    #[test]
    fn loopback_images_never_use_the_device_network() {
        assert!(public_image("https://example.com/image"));
        for url in [
            "file:///dir/img.png",
            "http://127.1/x",
            "http://[::1]/a",
            "http://foo.localhost./a",
            "http://0.0.0.0:3000/a",
        ] {
            assert!(!public_image(url));
        }
    }

    #[test]
    fn file_columns_are_one_based_unicode() {
        let text = "a\n🍋花\r\n";
        assert_eq!(file_offset(text, (2, 2)), 6);
        assert_eq!(file_offset(text, (2, 99)), 9);
        assert_eq!(file_offset(text, (99, 99)), text.len());
    }
}
