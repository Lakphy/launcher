//! Prepare host metadata once on the listing worker. Drawing a row only needs
//! the prepared labels and a bundled icon, even for paths on another OS.
use super::*;
use launcher_client::workspace::PickerEntry;

const UNKNOWN: &str = "—";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ItemIcon {
    Themed(&'static str),
    FileType(&'static str),
}

#[derive(Clone)]
pub(super) struct Item {
    pub entry: PickerEntry,
    pub kind: String,
    pub size: String,
    pub size_detail: String,
    pub modified: String,
    pub created: String,
    icon: ItemIcon,
}

impl Item {
    pub(super) fn new(entry: PickerEntry) -> Self {
        let today = Local::now().date_naive();
        let (size, size_detail) = file_size(entry.size);
        // Use the working tree's mapping on the host-provided basename. Only
        // file-type glyphs carry their own colors.
        let icon = if entry.is_dir {
            ItemIcon::Themed("icons/folder.svg")
        } else {
            match right_panel::file_icon_for_path(&entry.name) {
                "icons/file-types/file.svg" => ItemIcon::Themed("icons/file.svg"),
                path => ItemIcon::FileType(path),
            }
        };
        Self {
            kind: file_kind(&entry),
            size,
            size_detail,
            modified: file_date(entry.modified, today),
            created: file_date(entry.created, today),
            icon,
            entry,
        }
    }

    pub(super) fn icon(&self, size: f32, selected: bool, theme: &Theme) -> AnyElement {
        let image = match self.icon {
            ItemIcon::Themed(path) => {
                let color = if selected {
                    theme.text
                } else {
                    theme.text_secondary
                };
                icon(path, size, color).into_any_element()
            }
            ItemIcon::FileType(path) => file_icon(path, size).into_any_element(),
        };
        if !self.entry.is_symlink {
            return image;
        }
        let badge = (size * 0.35).clamp(9., 24.);
        div()
            .relative()
            .flex_none()
            .size(sp(size))
            .child(image)
            .child(
                div()
                    .absolute()
                    .bottom_0()
                    .left_0()
                    .rounded_full()
                    .size(sp(badge))
                    .bg(theme.raised)
                    .child(icon("icons/arrow-up-right.svg", badge, theme.text)),
            )
            .into_any_element()
    }
}

fn file_kind(entry: &PickerEntry) -> String {
    let kind = if entry.is_dir {
        tr!("file_picker.folder")
    } else {
        let ext = entry.kind.as_str();
        match ext {
            "" => tr!("file_picker.file"),
            "txt" => tr!("picker_info.plain_text"),
            "rtf" => tr!("picker_info.rich_text"),
            "md" | "markdown" => tr!("picker_info.document", format = "Markdown"),
            "doc" | "docx" => tr!("picker_info.document", format = "Word"),
            "xls" | "xlsx" => tr!("picker_info.spreadsheet", format = "Excel"),
            "ppt" | "pptx" => tr!("picker_info.presentation", format = "PowerPoint"),
            "jpg" | "jpeg" => tr!("picker_info.image", format = "JPEG"),
            "png" | "gif" | "svg" | "webp" | "bmp" | "tif" | "tiff" | "heif" | "heic" | "avif"
            | "ico" => tr!("picker_info.image", format = ext.to_ascii_uppercase()),
            "mp3" | "wav" | "aif" | "aiff" | "flac" | "m4a" | "ogg" | "aac" => {
                tr!("picker_info.audio", format = ext.to_ascii_uppercase())
            }
            "mov" | "mp4" | "m4v" | "mpeg" | "mpg" | "webm" | "avi" | "mkv" => {
                tr!("picker_info.movie", format = ext.to_ascii_uppercase())
            }
            "zip" | "gz" | "tgz" | "bz" | "bz2" | "xz" | "zst" | "tar" | "rar" | "7z" => {
                tr!("picker_info.archive", format = ext.to_ascii_uppercase())
            }
            "dmg" | "iso" => tr!("picker_info.disk_image"),
            "rs" => tr!("picker_info.source", language = "Rust"),
            "swift" => tr!("picker_info.source", language = "Swift"),
            "ts" | "tsx" | "mts" | "cts" => tr!("picker_info.source", language = "TypeScript"),
            "js" | "jsx" | "mjs" | "cjs" => tr!("picker_info.source", language = "JavaScript"),
            "py" | "pyi" | "pyw" => tr!("picker_info.source", language = "Python"),
            "c" => tr!("picker_info.source", language = "C"),
            "cpp" | "cc" | "cxx" => tr!("picker_info.source", language = "C++"),
            "go" => tr!("picker_info.source", language = "Go"),
            "java" => tr!("picker_info.source", language = "Java"),
            "sh" | "bash" | "zsh" | "fish" => tr!("picker_info.shell"),
            _ => tr!("picker_info.document", format = ext.to_ascii_uppercase()),
        }
    };
    if entry.is_symlink {
        tr!("picker_info.link", kind = kind)
    } else {
        kind
    }
}

/// Use decimal units in the list and keep the exact count available for
/// inspection. Missing sizes (including folders) must not read as empty files.
pub(super) fn file_size(bytes: Option<u64>) -> (String, String) {
    let Some(bytes) = bytes else {
        return (UNKNOWN.into(), UNKNOWN.into());
    };
    let exact = if bytes == 1 {
        tr!("picker_info.one_byte")
    } else {
        let mut count = bytes.to_string();
        let mut index = count.len();
        while index > 3 {
            index -= 3;
            count.insert(index, ',');
        }
        tr!("picker_info.bytes", count = count)
    };
    if bytes < 1_000 {
        return (exact.clone(), exact);
    }
    let mut amount = bytes as f64;
    let mut unit = "";
    for suffix in ["KB", "MB", "GB", "TB", "PB", "EB"] {
        amount /= 1000.;
        unit = suffix;
        if amount < 999.5 {
            break;
        }
    }
    let digits = if amount < 10. {
        2
    } else if amount < 100. {
        1
    } else {
        0
    };
    let mut number = format!("{amount:.digits$}");
    if digits > 0 {
        number.truncate(number.trim_end_matches('0').trim_end_matches('.').len());
    }
    let label = format!("{number} {unit}");
    let detail = tr!("picker_info.size_detail", label = label, exact = exact);
    (label, detail)
}

pub(super) fn file_date(seconds: Option<i64>, today: chrono::NaiveDate) -> String {
    let Some(time) = seconds.and_then(|s| DateTime::<Utc>::from_timestamp(s, 0)) else {
        return UNKNOWN.into();
    };
    let time = time.with_timezone(&Local);
    let date = time.date_naive();
    let east_asian = crate::i18n::uses_east_asian_date_format();
    let clock = if east_asian { "%H:%M" } else { "%-I:%M %p" };
    if date == today {
        tr!("picker_info.today_at", time = time.format(clock))
    } else if Some(date) == today.pred_opt() {
        tr!("time.yesterday_at", time = time.format(clock))
    } else if east_asian {
        time.format("%Y/%m/%d %H:%M").to_string()
    } else {
        time.format("%b %-d, %Y, %-I:%M %p").to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_distinguish_missing_from_zero_and_keep_exact_counts() {
        assert_eq!(file_size(None).0, UNKNOWN);
        assert_eq!(file_size(Some(0)).0, tr!("picker_info.bytes", count = 0));
        assert_eq!(file_size(Some(1)).0, tr!("picker_info.one_byte"));
        for (bytes, label) in [
            (1_000, "1 KB"),
            (1_234, "1.23 KB"),
            (12_345, "12.3 KB"),
            (123_456, "123 KB"),
            (999_500, "1 MB"),
            (1_000_000_000, "1 GB"),
            (u64::MAX, "18.4 EB"),
        ] {
            let (size, detail) = file_size(Some(bytes));
            assert_eq!(size, label);
            assert!(detail.replace(',', "").contains(&bytes.to_string()));
        }
    }

    #[test]
    fn relative_dates_use_the_viewers_calendar_day() {
        let instant = DateTime::<Utc>::from_timestamp(0, 0)
            .unwrap()
            .with_timezone(&Local);
        let today = instant.date_naive();
        let next = today.succ_opt().unwrap();
        assert_eq!(file_date(None, today), UNKNOWN);
        assert_eq!(file_date(Some(i64::MAX), today), UNKNOWN);
        let clock = if crate::i18n::uses_east_asian_date_format() {
            "%H:%M"
        } else {
            "%-I:%M %p"
        };
        assert_eq!(
            file_date(Some(0), today),
            tr!("picker_info.today_at", time = instant.format(clock))
        );
        assert_eq!(
            file_date(Some(0), next),
            tr!("time.yesterday_at", time = instant.format(clock))
        );
        assert!(
            file_date(Some(0), next.succ_opt().unwrap())
                .contains(&instant.format("%Y").to_string())
        );
    }

    #[test]
    fn folder_and_link_status_take_precedence_over_extension() {
        let mut entry = PickerEntry {
            name: "photos.png".into(),
            absolute_path: PathBuf::from("photos.png"),
            is_dir: false,
            is_symlink: false,
            size: None,
            modified: None,
            created: None,
            kind: "png".into(),
        };
        assert_eq!(file_kind(&entry), tr!("picker_info.image", format = "PNG"));
        entry.is_dir = true;
        let folder = tr!("file_picker.folder");
        assert_eq!(file_kind(&entry), folder);
        entry.is_symlink = true;
        let item = Item::new(entry);
        assert_eq!(item.kind, tr!("picker_info.link", kind = folder));
        assert_eq!(item.icon, ItemIcon::Themed("icons/folder.svg"));
    }

    #[test]
    fn picker_reuses_the_working_tree_mapping_and_themes_generic_files() {
        for name in ["main.rs", "README.md", "Dockerfile.dev", "unknown.data"] {
            let item = Item::new(PickerEntry {
                name: name.into(),
                absolute_path: PathBuf::from(name),
                is_dir: false,
                is_symlink: false,
                size: None,
                modified: None,
                created: None,
                kind: String::new(),
            });
            let expected = if name == "unknown.data" {
                ItemIcon::Themed("icons/file.svg")
            } else {
                ItemIcon::FileType(right_panel::file_icon_for_path(name))
            };
            assert_eq!(item.icon, expected, "{name}");
        }
    }
}
