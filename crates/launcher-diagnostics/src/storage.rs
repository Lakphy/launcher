use serde::Serialize;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};
use uuid::Uuid;

const SEGMENT_BYTES: u64 = 4 * 1024 * 1024;
const KEEP: usize = 8;
const MAX_AGE: Duration = Duration::from_secs(7 * 86400);

pub(super) fn directory() -> Option<PathBuf> {
    if cfg!(debug_assertions) {
        Some(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .parent()?
                .parent()?
                .join("temp/logs"),
        )
    } else {
        Some(dirs::data_local_dir()?.join("Launcher").join("logs"))
    }
}

pub(super) struct Files {
    dir: PathBuf,
    current: Option<File>,
    bytes: u64,
    opened: Instant,
    retry: Option<Instant>,
    pub(super) lost: u64,
    pub(super) last_error: Option<io::ErrorKind>,
}

impl Files {
    pub(super) fn new(dir: PathBuf) -> Self {
        Self {
            dir,
            current: None,
            bytes: 0,
            opened: Instant::now(),
            retry: None,
            lost: 0,
            last_error: None,
        }
    }

    pub(super) fn write(&mut self, value: &impl Serialize) -> bool {
        if self.retry.is_some_and(|retry| Instant::now() < retry) {
            self.lost += 1;
            return false;
        }
        if let Err(error) = self.append(value) {
            // The sink itself is unavailable. Only print the category, never
            // the path or the rejected event. Backoff limits repeated notices.
            let _ = writeln!(
                io::stderr(),
                "Launcher diagnostics write failed ({:?}), retry in 30s",
                error.kind()
            );
            self.last_error = Some(error.kind());
            self.current = None;
            self.retry = Some(Instant::now() + Duration::from_secs(30));
            self.lost += 1;
            return false;
        }
        self.retry = None;
        true
    }

    fn append(&mut self, value: &impl Serialize) -> io::Result<()> {
        let mut line = serde_json::to_vec(value)?;
        line.push(b'\n');
        if self.current.is_none()
            || self.bytes + line.len() as u64 > SEGMENT_BYTES
            || self.opened.elapsed() >= Duration::from_secs(86400)
        {
            self.current = None;
            fs::create_dir_all(&self.dir)?;
            let path = self.dir.join(format!("events-{}.jsonl", Uuid::new_v4()));
            let mut options = OpenOptions::new();
            options.create_new(true).write(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt as _;
                options.mode(0o600);
            }
            let file = options.open(&path)?;
            file.try_lock()?;
            self.current = Some(file);
            self.bytes = 0;
            self.opened = Instant::now();
            let _ = prune(&self.dir, &path);
        }
        if let Some(file) = &mut self.current {
            file.write_all(&line)?;
            self.bytes += line.len() as u64;
        }
        Ok(())
    }
}

// Only retire files owned by this sink. Another Launcher process may still
// have an older segment open in the same directory.
fn prune(dir: &Path, active: &Path) -> io::Result<()> {
    let now = SystemTime::now();
    let mut files = Vec::new();
    for entry in fs::read_dir(dir)?.flatten() {
        let path = entry.path();
        if path == active || !entry.file_type().is_ok_and(|ty| ty.is_file()) {
            continue;
        }
        let owned = path
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(|name| name.strip_prefix("events-")?.strip_suffix(".jsonl"))
            .is_some_and(|id| Uuid::parse_str(id).is_ok());
        if owned && let Ok(modified) = entry.metadata().and_then(|m| m.modified()) {
            files.push((modified, path));
        }
    }
    files.sort_unstable_by(|a, b| b.cmp(a));
    for (index, (modified, path)) in files.into_iter().enumerate() {
        if index + 1 < KEEP && now.duration_since(modified).unwrap_or_default() < MAX_AGE {
            continue;
        }
        if let Ok(file) = OpenOptions::new().read(true).write(true).open(&path)
            && file.try_lock().is_ok()
        {
            let _ = fs::remove_file(path);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unavailable_directory_backs_off_and_recovers() {
        let dir = std::env::temp_dir().join(Uuid::new_v4().to_string());
        fs::write(&dir, b"blocker").unwrap();
        let mut files = Files::new(dir.clone());
        files.write(&1);
        assert_eq!(files.lost, 1);
        fs::remove_file(&dir).unwrap();
        files.write(&2);
        assert!(!dir.exists());
        files.retry = None;
        files.write(&3);
        assert_eq!(files.lost, 2);
        drop(files);
        assert_eq!(
            fs::read_to_string(fs::read_dir(&dir).unwrap().next().unwrap().unwrap().path())
                .unwrap(),
            "3\n"
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn rotation_preserves_live_segments_and_unrelated_files() {
        let dir = std::env::temp_dir().join(Uuid::new_v4().to_string());
        let mut first = Files::new(dir.clone());
        first.write(&0);
        let live = fs::read_dir(&dir).unwrap().next().unwrap().unwrap().path();
        fs::write(dir.join("keep.jsonl"), b"keep").unwrap();
        let mut next = Files::new(dir.clone());
        for i in 0..KEEP + 3 {
            next.bytes = SEGMENT_BYTES;
            next.write(&i);
        }
        assert!(live.exists());
        drop(first);
        next.bytes = SEGMENT_BYTES;
        next.write(&11);
        assert!(fs::read_dir(&dir).unwrap().count() <= KEEP + 1);
        assert_eq!(fs::read(dir.join("keep.jsonl")).unwrap(), b"keep");
        drop(next);
        fs::remove_dir_all(dir).unwrap();
    }
}
