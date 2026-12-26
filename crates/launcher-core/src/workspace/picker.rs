//! The daemon owns directory hierarchy, ordering, and path interpretation.
//! Both versions share one bounded cache. Each cursor is single-use and tied
//! to a particular query, scope, ordering, and directory modification time.
use super::*;
use launcher_protocol::workspace::{PickerEntry, PickerPlace, PickerSort};
use parking_lot::Mutex;
use std::cmp::Ordering;
use std::collections::HashMap;
use std::sync::LazyLock;
use std::time::SystemTime;
use unicode_normalization::UnicodeNormalization;
use uuid::Uuid;

mod thumbnail;

#[derive(PartialEq)]
pub(super) enum View {
    Legacy {
        directories_only: bool,
    },
    Picker {
        sort: PickerSort,
        descending: bool,
        scope: Option<PathBuf>,
    },
}

impl View {
    fn scope(&self) -> Option<&Path> {
        match self {
            Self::Legacy { .. } => None,
            Self::Picker { scope, .. } => scope.as_deref(),
        }
    }
}

#[derive(PartialEq)]
struct Listing {
    path: PathBuf,
    modified: SystemTime,
    query: String,
    hidden: bool,
    view: View,
}

struct PendingPage {
    filter: Listing,
    entries: std::vec::IntoIter<PickerEntry>,
    total: usize,
    places: Vec<PickerPlace>,
    created: Instant,
    bytes: usize,
}

static PAGES: LazyLock<Mutex<HashMap<Uuid, PendingPage>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
const BUDGET: usize = 32 * 1024 * 1024;
const LIFETIME: Duration = Duration::from_secs(60);

impl PendingPage {
    fn retain(self) -> Option<String> {
        if self.entries.len() == 0 {
            return None;
        }
        let mut pages = PAGES.lock();
        pages.retain(|_, p| p.created.elapsed() < LIFETIME);
        while pages.len() >= 64
            || pages.values().map(|p| p.bytes).sum::<usize>() + self.bytes > BUDGET
        {
            let id = *pages.iter().min_by_key(|(_, p)| p.created)?.0;
            pages.remove(&id);
        }
        let id = Uuid::new_v4();
        pages.insert(id, self);
        Some(id.to_string())
    }
}

fn absolute_directory(path: &Path) -> anyhow::Result<PathBuf> {
    ensure!(path.is_absolute(), "Choose an absolute host directory");
    let path = fs::canonicalize(path)?;
    ensure!(path.is_dir(), "Choose a directory");
    ensure!(path.to_str().is_some(), "Invalid directory name");
    Ok(path)
}

pub(super) fn create_folder(
    parent: &Path,
    name: &str,
    scope: Option<&Path>,
) -> anyhow::Result<WorkspaceResult> {
    ensure!(!name.trim().is_empty(), "Choose a folder name");
    let path = child_path(parent, name, scope)?;
    fs::create_dir(&path)?;
    Ok(WorkspaceResult::PickerFolder { path })
}

fn child_path(parent: &Path, name: &str, scope: Option<&Path>) -> anyhow::Result<PathBuf> {
    check_name(name)?;
    Ok(scoped_parent(parent, scope)?.join(name))
}

fn check_name(name: &str) -> anyhow::Result<()> {
    ensure!(
        Path::new(name).file_name().is_some_and(|part| part == name),
        "Choose a single item name"
    );
    #[cfg(windows)]
    ensure!(
        !name.contains(['<', '>', ':', '"', '|', '?', '*']) && !name.ends_with(['.', ' ']),
        "Invalid Windows item name"
    );
    Ok(())
}

fn scoped_parent(parent: &Path, scope: Option<&Path>) -> anyhow::Result<PathBuf> {
    let parent = absolute_directory(parent)?;
    if let Some(scope) = scope {
        ensure!(
            parent.starts_with(absolute_directory(scope)?),
            "Target is outside the selected workspace"
        );
    }
    Ok(parent)
}

pub(super) fn thumbnails(
    parent: &Path,
    names: &[String],
    scope: Option<&Path>,
) -> anyhow::Result<WorkspaceResult> {
    use launcher_protocol::workspace::PICKER_THUMBNAIL_BATCH;
    // Don't queue preview work behind an old viewport or occupy all the
    // daemon's worker threads. One decoder at a time per admitted batch.
    static SLOTS: smol::lock::Semaphore = smol::lock::Semaphore::new(2);
    ensure!(
        names.len() <= PICKER_THUMBNAIL_BATCH,
        "Too many thumbnails requested"
    );
    let _permit = SLOTS.try_acquire().context("Thumbnail workers busy")?;
    let started = Instant::now();
    let parent = scoped_parent(parent, scope)?;
    let images = names
        .iter()
        .map(|name| {
            if started.elapsed() >= Duration::from_secs(2) || check_name(name).is_err() {
                return None;
            }
            thumbnail::render(&parent, &parent.join(name))
        })
        .collect();
    Ok(WorkspaceResult::PickerThumbnails { images })
}

// Extra metadata is deliberately requested for the selection alone. Looking
// up tags or Spotlight attributes while enumerating would stall large folders.
pub(super) fn inspect_item(
    parent: &Path,
    name: &str,
    scope: Option<&Path>,
) -> anyhow::Result<WorkspaceResult> {
    let path = child_path(parent, name, scope)?;
    let path = host::checked_path(scope.unwrap_or(parent), &path)?;
    let metadata = path.metadata()?;
    ensure!(
        metadata.is_file() || metadata.is_dir(),
        "Unsupported filesystem object"
    );
    #[cfg(unix)]
    let allocated_size = {
        use std::os::unix::fs::MetadataExt;
        metadata
            .is_file()
            .then(|| metadata.blocks().saturating_mul(512))
    };
    #[cfg(not(unix))]
    let allocated_size = None;
    #[cfg(target_os = "macos")]
    return Ok(mac_info(&path, metadata.is_dir(), allocated_size));
    #[cfg(not(target_os = "macos"))]
    Ok(WorkspaceResult::PickerInfo {
        tags: Vec::new(),
        localized_kind: None,
        allocated_size,
        last_opened: None,
    })
}

#[cfg(target_os = "macos")]
fn mac_info(path: &Path, folder: bool, fallback_size: Option<u64>) -> WorkspaceResult {
    use objc2::{AnyThread as _, rc::autoreleasepool};
    use objc2_foundation::{
        NSArray, NSDate, NSMetadataItem, NSMetadataItemLastUsedDateKey, NSNumber, NSString, NSURL,
        NSURLLocalizedTypeDescriptionKey, NSURLTagNamesKey, NSURLTotalFileAllocatedSizeKey,
    };
    autoreleasepool(|_| {
        let url = NSURL::fileURLWithPath_isDirectory(
            &NSString::from_str(&path.to_string_lossy()),
            folder,
        );
        // SAFETY: The immutable Foundation key constants are available on
        // every supported macOS version. Check all returned types at runtime.
        let (tags_key, kind_key, size_key, used_key) = unsafe {
            (
                NSURLTagNamesKey,
                NSURLLocalizedTypeDescriptionKey,
                NSURLTotalFileAllocatedSizeKey,
                NSMetadataItemLastUsedDateKey,
            )
        };
        let keys = NSArray::from_slice(&[tags_key, kind_key, size_key]);
        let values = url.resourceValuesForKeys_error(&keys).ok();
        let value = |key: &NSString| values.as_ref()?.objectForKey(key);
        let mut tags = Vec::new();
        if let Some(names) = value(tags_key)
            && let Some(names) = names.downcast_ref::<NSArray>()
        {
            for index in 0..names.count().min(64) {
                if let Some(tag) = names.objectAtIndex(index).downcast_ref::<NSString>() {
                    tags.push(tag.to_string());
                }
            }
        }
        let localized_kind =
            value(kind_key).and_then(|v| v.downcast_ref::<NSString>().map(ToString::to_string));
        let allocated_size = if folder {
            None
        } else {
            value(size_key)
                .and_then(|v| {
                    v.downcast_ref::<NSNumber>()
                        .map(NSNumber::unsignedLongLongValue)
                })
                .or(fallback_size)
        };
        // Last used is a Spotlight attribute. POSIX access time would also
        // change for incidental reads such as previewing the selected file.
        let last_opened = NSMetadataItem::initWithURL(NSMetadataItem::alloc(), &url)
            .and_then(|item| item.valueForAttribute(used_key))
            .and_then(|v| {
                v.downcast_ref::<NSDate>()
                    .map(|d| d.timeIntervalSince1970().floor() as i64)
            });
        WorkspaceResult::PickerInfo {
            tags,
            localized_kind,
            allocated_size,
            last_opened,
        }
    })
}

pub(super) fn browse(
    path: Option<PathBuf>,
    query: String,
    hidden: bool,
    cursor: Option<String>,
    limit: usize,
    mut view: View,
) -> anyhow::Result<WorkspaceResult> {
    if let View::Picker {
        scope: Some(scope), ..
    } = &mut view
    {
        *scope = absolute_directory(scope)?;
    }
    let home = view
        .scope()
        .map(Path::to_owned)
        .or_else(dirs::home_dir)
        .context("Home directory is unavailable")?;
    let path = path.unwrap_or_else(|| home.clone());
    let path = match path.strip_prefix("~") {
        Ok(relative) => home.join(relative),
        Err(_) => path,
    };
    let path = absolute_directory(&path)?;
    let relative = view
        .scope()
        .map(|root| {
            path.strip_prefix(root)
                .map(Path::to_owned)
                .context("Target is outside the selected workspace")
        })
        .transpose()?;
    let filesystem_root = view
        .scope()
        .or_else(|| path.ancestors().last())
        .unwrap_or(&path)
        .to_owned();
    let parent = path
        .parent()
        .filter(|_| path != filesystem_root)
        .map(Path::to_owned);
    let filter = Listing {
        path: path.clone(),
        modified: path.metadata()?.modified()?,
        query: search_key(&query),
        hidden,
        view,
    };
    let mut page = if let Some(cursor) = cursor {
        let cursor = Uuid::parse_str(&cursor)?;
        let page = PAGES
            .lock()
            .remove(&cursor)
            .context("Directory listing expired. Reload the directory.")?;
        ensure!(
            page.filter == filter && page.created.elapsed() < LIFETIME,
            "Directory changed. Reload the directory."
        );
        page
    } else {
        filter.read()?
    };
    let entries = page.entries.by_ref().take(limit.clamp(1, 500));
    if matches!(page.filter.view, View::Legacy { .. }) {
        return Ok(WorkspaceResult::DirectoryPage {
            path,
            home,
            parent,
            filesystem_root,
            entries: entries
                .map(|e| WorkingTreeEntry {
                    absolute_path: e.absolute_path,
                    relative_path: e.name.clone(),
                    name: e.name,
                    is_dir: e.is_dir,
                    expanded: false,
                    depth: 0,
                })
                .collect(),
            next_cursor: page.retain(),
        });
    }
    let mut ancestors: Vec<_> = path
        .ancestors()
        .take_while(|p| p.starts_with(&filesystem_root))
        .map(Path::to_owned)
        .collect();
    ancestors.reverse();
    Ok(WorkspaceResult::PickerPage {
        home,
        parent,
        filesystem_root,
        path,
        entries: entries.collect(),
        ancestors,
        relative,
        places: page.places.clone(),
        separator: std::path::MAIN_SEPARATOR.to_string(),
        total: page.total,
        next_cursor: page.retain(),
    })
}

impl Listing {
    fn read(self) -> anyhow::Result<PendingPage> {
        let mut bytes = self.query.len();
        let mut entries = Vec::new();
        for item in fs::read_dir(&self.path)? {
            let item = item?;
            let Ok(name) = item.file_name().into_string() else {
                continue;
            };
            if (!self.hidden && name.starts_with('.'))
                || crate::fs_ext::is_write_temp(&name)
                || (!self.query.is_empty() && !search_key(&name).contains(&self.query))
            {
                continue;
            }
            let Some(entry) = self.entry(item, name) else {
                continue;
            };
            bytes += entry.name.len()
                + entry.kind.len()
                + entry.absolute_path.as_os_str().len()
                + size_of::<PickerEntry>();
            ensure!(
                bytes <= BUDGET,
                "Directory is too large. Narrow the search."
            );
            entries.push(entry);
        }
        let places = match self.view {
            View::Legacy { .. } => {
                entries.sort_by_cached_key(|entry| (!entry.is_dir, entry.name.to_lowercase()));
                Vec::new()
            }
            View::Picker {
                sort,
                descending,
                ref scope,
            } => {
                entries = sort_entries(entries, sort, descending);
                if scope.is_none() {
                    places()
                } else {
                    Vec::new()
                }
            }
        };
        Ok(PendingPage {
            filter: self,
            total: entries.len(),
            entries: entries.into_iter(),
            places,
            created: Instant::now(),
            bytes,
        })
    }

    fn entry(&self, item: fs::DirEntry, name: String) -> Option<PickerEntry> {
        let ty = item.file_type().ok()?;
        let absolute_path = item.path();
        let is_symlink = ty.is_symlink();
        let metadata = match self.view {
            // Tree-only clients need a stat only to follow a symlink.
            View::Legacy { .. } if !is_symlink => None,
            _ => {
                let metadata = item.metadata().ok()?;
                if !self.hidden && hidden_by_system(&metadata) {
                    return None;
                }
                Some(if is_symlink {
                    if let Some(root) = self.view.scope()
                        && !fs::canonicalize(&absolute_path).ok()?.starts_with(root)
                    {
                        return None;
                    }
                    absolute_path.metadata().ok()?
                } else {
                    metadata
                })
            }
        };
        let ty = metadata.as_ref().map_or(ty, |m| m.file_type());
        let is_dir = ty.is_dir();
        if !is_dir
            && (!ty.is_file()
                || matches!(
                    self.view,
                    View::Legacy {
                        directories_only: true
                    }
                ))
        {
            return None;
        }
        let kind = if !is_dir && metadata.is_some() {
            absolute_path
                .extension()
                .and_then(|ext| ext.to_str())
                .unwrap_or_default()
                .to_lowercase()
        } else {
            String::new()
        };
        Some(PickerEntry {
            name,
            absolute_path,
            is_dir,
            is_symlink,
            size: metadata.as_ref().filter(|_| !is_dir).map(fs::Metadata::len),
            modified: metadata.as_ref().and_then(|m| timestamp(m.modified())),
            created: metadata.as_ref().and_then(|m| timestamp(m.created())),
            kind,
        })
    }
}

fn timestamp(time: std::io::Result<SystemTime>) -> Option<i64> {
    match time.ok()?.duration_since(SystemTime::UNIX_EPOCH) {
        Ok(duration) => duration.as_secs().try_into().ok(),
        Err(before) => {
            let delta = before.duration();
            let seconds = i64::try_from(delta.as_secs()).ok()?;
            Some(-seconds - i64::from(delta.subsec_nanos() != 0))
        }
    }
}

fn search_key(name: &str) -> String {
    if name.is_ascii() {
        name.to_ascii_lowercase()
    } else {
        name.nfc().flat_map(char::to_lowercase).collect()
    }
}

fn hidden_by_system(_metadata: &fs::Metadata) -> bool {
    #[cfg(target_os = "macos")]
    {
        use std::os::macos::fs::MetadataExt;
        _metadata.st_flags() & libc::UF_HIDDEN != 0
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        _metadata.file_attributes() & windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_HIDDEN
            != 0
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    false
}

fn places() -> Vec<PickerPlace> {
    // Known folders can be redirected to offline network shares. Keep a
    // single discovery pass in flight and never hold up browsing for it.
    #[derive(Default)]
    struct Cache {
        entries: Vec<PickerPlace>,
        updated: Option<Instant>,
        loading: bool,
    }
    static CACHE: LazyLock<Mutex<Cache>> = LazyLock::new(Mutex::default);
    let mut cache = CACHE.lock();
    if cache.loading
        || cache
            .updated
            .is_some_and(|t| t.elapsed() < Duration::from_secs(15))
    {
        return cache.entries.clone();
    }
    let (done, ready) = crossbeam_channel::bounded(1);
    cache.loading = std::thread::Builder::new()
        .name("picker-places".into())
        .spawn(move || {
            let entries = discover_places();
            *CACHE.lock() = Cache {
                entries,
                updated: Some(Instant::now()),
                loading: false,
            };
            let _ = done.send(());
        })
        .is_ok();
    // Wait briefly only on the first listing. Subsequent listings use the
    // last successful result while a refresh runs.
    if cache.loading && cache.updated.is_none() {
        drop(cache);
        let _ = ready.recv_timeout(Duration::from_millis(40));
        cache = CACHE.lock();
    }
    cache.entries.clone()
}

fn discover_places() -> Vec<PickerPlace> {
    let mut places = Vec::new();
    let mut add = |key: &str, path: PathBuf| {
        if let Ok(path) = absolute_directory(&path)
            && !places.iter().any(|place: &PickerPlace| place.path == path)
        {
            places.push(PickerPlace {
                key: key.into(),
                path,
            });
        }
    };
    for (key, path) in [
        ("desktop", dirs::desktop_dir()),
        ("documents", dirs::document_dir()),
        ("downloads", dirs::download_dir()),
        ("pictures", dirs::picture_dir()),
        ("music", dirs::audio_dir()),
        ("movies", dirs::video_dir()),
    ] {
        if let Some(path) = path {
            add(key, path);
        }
    }
    #[cfg(target_os = "macos")]
    {
        add("applications", PathBuf::from("/Applications"));
        if let Ok(volumes) = fs::read_dir("/Volumes") {
            for volume in volumes.flatten().take(64) {
                if !volume.file_name().as_encoded_bytes().starts_with(b".")
                    && volume.file_type().is_ok_and(|ty| ty.is_dir())
                {
                    let path = volume.path();
                    if path.to_str().is_some() {
                        places.push(PickerPlace {
                            key: "volume".into(),
                            path,
                        });
                    }
                }
            }
        }
    }
    #[cfg(windows)]
    for path in host::drive_roots() {
        places.push(PickerPlace {
            key: "volume".into(),
            path,
        });
    }
    places
}

fn sort_entries(entries: Vec<PickerEntry>, sort: PickerSort, descending: bool) -> Vec<PickerEntry> {
    // Foundation collation is the expensive part of a large listing.
    // Preorder using the portable numeric comparison, so common numbered
    // sequences take a linear verification pass in the native sort. Always
    // finish with the host locale's actual Finder order on macOS.
    let entries = sort_by_name_key(entries, sort, descending, search_key, |a, b| {
        natural_cmp(a.as_bytes(), b.as_bytes())
    });
    #[cfg(target_os = "macos")]
    let entries = sort_by_name_key(
        entries,
        sort,
        descending,
        objc2_foundation::NSString::from_str,
        |a, b| a.localizedStandardCompare(b).into(),
    );
    entries
}

fn sort_by_name_key<K>(
    entries: Vec<PickerEntry>,
    sort: PickerSort,
    descending: bool,
    key: impl Fn(&str) -> K,
    compare: impl Fn(&K, &K) -> Ordering,
) -> Vec<PickerEntry> {
    // Build the name keys once per listing, not once per comparison.
    let mut keyed: Vec<_> = entries
        .into_iter()
        .map(|entry| {
            let name = key(&entry.name);
            (entry, name)
        })
        .collect();
    keyed.sort_unstable_by(|(a, ak), (b, bk)| {
        let primary = match sort {
            PickerSort::Name => Ordering::Equal,
            PickerSort::Size => a.size.cmp(&b.size),
            PickerSort::Modified => a.modified.cmp(&b.modified),
            PickerSort::Created => a.created.cmp(&b.created),
            PickerSort::Kind => a.kind.cmp(&b.kind),
        };
        let direction = |order: Ordering| if descending { order.reverse() } else { order };
        // Keep folders together on top. Ties within a metadata column are
        // always in Finder name order, independent of enumeration order.
        b.is_dir
            .cmp(&a.is_dir)
            .then(direction(primary))
            .then_with(|| {
                let order = compare(ak, bk).then_with(|| a.name.cmp(&b.name));
                if sort == PickerSort::Name {
                    direction(order)
                } else {
                    order
                }
            })
    });
    keyed.into_iter().map(|(entry, _)| entry).collect()
}

// Numeric runs compare by significant length and then digits, avoiding
// overflow even when a filename contains hundreds of digits.
fn natural_cmp(mut a: &[u8], mut b: &[u8]) -> Ordering {
    fn digits<'a>(s: &mut &'a [u8]) -> &'a [u8] {
        let end = s.iter().take_while(|c| c.is_ascii_digit()).count();
        let (digits, rest) = s.split_at(end);
        *s = rest;
        let zeros = digits.iter().take_while(|&&b| b == b'0').count();
        &digits[zeros..]
    }
    while let (Some(&ac), Some(&bc)) = (a.first(), b.first()) {
        let order = if ac.is_ascii_digit() && bc.is_ascii_digit() {
            let an = digits(&mut a);
            let bn = digits(&mut b);
            an.len().cmp(&bn.len()).then(an.cmp(bn))
        } else {
            a = &a[1..];
            b = &b[1..];
            ac.cmp(&bc)
        };
        if order != Ordering::Equal {
            return order;
        }
    }
    a.len().cmp(&b.len())
}

#[cfg(test)]
mod tests;
