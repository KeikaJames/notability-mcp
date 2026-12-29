//! Per-server cache for decoded text and PDF page counts. Resolve paths before lookup.
use std::{
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::SystemTime,
};

use anyhow::{Result, ensure};

pub const PAGE_CHARS: usize = 24_000;
const CAPACITY: usize = 4;

#[derive(PartialEq)]
struct Revision {
    len: u64,
    modified: SystemTime,
    #[cfg(unix)]
    identity: (u64, u64, i64, i64),
}

fn revision(path: &Path) -> Result<Revision> {
    #[cfg(unix)]
    use std::os::unix::fs::MetadataExt;
    let m = fs::metadata(path)?;
    ensure!(m.is_file(), "Expected a regular file");
    Ok(Revision {
        len: m.len(),
        modified: m.modified()?,
        #[cfg(unix)]
        identity: (m.dev(), m.ino(), m.ctime(), m.ctime_nsec()),
    })
}

struct Entry<T> {
    path: PathBuf,
    version: Revision,
    value: Mutex<Option<Arc<T>>>,
}

#[derive(Default)]
pub struct Cache<T>(Mutex<Vec<Arc<Entry<T>>>>);

impl<T> Cache<T> {
    pub fn get(&self, path: &Path, load: impl FnOnce() -> Result<T>) -> Result<Arc<T>> {
        let version = revision(path)?;
        let entry = {
            let mut recent = self.0.lock().unwrap();
            let entry = recent
                .iter()
                .position(|item| item.path == path)
                .map(|i| recent.remove(i))
                .filter(|item| item.version == version)
                .unwrap_or_else(|| {
                    Arc::new(Entry {
                        path: path.to_owned(),
                        version,
                        value: Mutex::default(),
                    })
                });
            recent.insert(0, entry.clone());
            recent.truncate(CAPACITY);
            entry
        };
        // Readers of the same revision share a load. Other paths can proceed.
        let mut value = entry.value.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(hit) = &*value {
            return Ok(hit.clone());
        }
        let loaded = Arc::new(load()?);
        ensure!(
            entry.version == revision(path)?,
            "File changed during read; retry"
        );
        *value = Some(loaded.clone());
        Ok(loaded)
    }
}

#[derive(Default)]
pub struct Text {
    pub body: String,
    pub characters: usize,
    // UTF-8 byte positions at each 24,000-character boundary.
    starts: Vec<usize>,
}

impl Text {
    pub fn new(body: String) -> Self {
        let characters = body.chars().count();
        let mut starts = vec![0];
        let mut remaining = body.chars();
        while starts.len() * PAGE_CHARS < characters {
            remaining.nth(PAGE_CHARS - 1);
            starts.push(body.len() - remaining.as_str().len());
        }
        Self {
            body,
            characters,
            starts,
        }
    }

    fn byte(&self, offset: usize) -> usize {
        if offset >= self.characters {
            return self.body.len();
        }
        let base = self.starts[offset / PAGE_CHARS];
        let skip = offset % PAGE_CHARS;
        if skip == 0 {
            return base;
        }
        let mut tail = self.body[base..].chars();
        tail.nth(skip - 1);
        self.body.len() - tail.as_str().len()
    }

    pub fn page(&self, offset: usize) -> (&str, Option<usize>) {
        let end = offset.saturating_add(PAGE_CHARS);
        (
            &self.body[self.byte(offset)..self.byte(end)],
            (end < self.characters).then_some(end),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn concurrent_pages_share_a_load_and_changes_invalidate_it() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("note");
        fs::write(&path, "old")?;
        let cache = Cache::default();
        let loads = AtomicUsize::new(0);
        let read = || {
            cache.get(&path, || {
                loads.fetch_add(1, Ordering::Relaxed);
                Ok(fs::read_to_string(&path)?)
            })
        };
        std::thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| assert_eq!(*read().unwrap(), "old"));
            }
        });
        assert_eq!(loads.load(Ordering::Relaxed), 1);
        fs::write(&path, "edited")?;
        assert_eq!(*read()?, "edited");
        let replacement = dir.path().join("temp");
        fs::write(&replacement, "second")?;
        #[cfg(unix)]
        fs::File::options()
            .write(true)
            .open(&replacement)?
            .set_modified(path.metadata()?.modified()?)?;
        fs::rename(&replacement, &path)?;
        assert_eq!(*read()?, "second");
        fs::remove_file(&path)?;
        assert!(read().is_err());
        Ok(())
    }

    #[test]
    fn retries_failed_loads_and_evicts_old_pages() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let cache = Cache::default();
        let path = dir.path().join("0");
        fs::write(&path, "")?;
        assert!(cache.get(&path, || anyhow::bail!("read failed")).is_err());
        assert_eq!(*cache.get(&path, || Ok(1))?, 1);
        for i in 1..=CAPACITY {
            let next = dir.path().join(i.to_string());
            fs::write(&next, "")?;
            cache.get(&next, || Ok(2))?;
        }
        assert_eq!(*cache.get(&path, || Ok(3))?, 3);
        Ok(())
    }

    #[test]
    fn unicode_pages_follow_character_offsets() {
        let text = Text::new("aλ文🌱".repeat(PAGE_CHARS));
        for offset in [
            0,
            1,
            PAGE_CHARS - 1,
            PAGE_CHARS,
            2 * PAGE_CHARS + 1,
            3 * PAGE_CHARS,
            text.characters,
            usize::MAX,
        ] {
            let expected: String = text.body.chars().skip(offset).take(PAGE_CHARS).collect();
            let end = offset.saturating_add(PAGE_CHARS);
            assert_eq!(
                text.page(offset),
                (expected.as_str(), (end < text.characters).then_some(end))
            );
        }
        assert_eq!(Text::new(String::new()).page(0), ("", None));
    }
}
