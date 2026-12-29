//! The progression file: XP and money by name, in JSON.
//!
//! Without a character database it is the only store; with one it is the
//! backup. The zones of a cluster may share one file: a save takes over what
//! the others wrote, and the newest record of each name wins.
//!
//! Until 0.10.8 the game loop read, merged and wrote the whole file while it
//! held the state lock. With tens of thousands of names that stopped a zone
//! for a good part of a second every 30 seconds. Now the loop only hands over
//! the records that changed, and a thread does the rest.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// More names than this are written without line breaks.
const PRETTY_UP_TO: usize = 5_000;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ProgressRecord {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub xp: u32,
    #[serde(default = "default_level")]
    pub level: u16,
    #[serde(default)]
    pub balance: i64,
    #[serde(default)]
    pub last_seen_ms: u64,
    /// The LeonidaMP account that this name and its progress belong to (0.5.0). Only on a server without a database; there
    /// the first account that joins with a name owns it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<u64>,
}

fn default_level() -> u16 {
    1
}

#[derive(Serialize, Deserialize)]
struct ProgressFile<T> {
    #[serde(default = "default_progress_version")]
    version: u32,
    #[serde(default)]
    players: T,
}

fn default_progress_version() -> u32 {
    1
}

/// OS file lock held while a zone merges and writes the shared progression
/// file. The kernel releases it if the process dies, so it cannot go stale.
struct ProgressLock {
    _file: std::fs::File,
}

fn lock_progression(path: &Path) -> Result<ProgressLock, String> {
    let lock_path = path.with_file_name(format!(".{}.lock", file_name(path)));
    if let Some(parent) = lock_path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("could not create {}: {error}", parent.display()))?;
    }
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
        .map_err(|error| format!("could not open progression lock {}: {error}", lock_path.display()))?;
    // Nobody waits for this thread, and another zone may be writing a large
    // file. (0.10.8 gave up after 0.3 s: "progression file is busy".)
    for _ in 0..1_000 {
        match file.try_lock() {
            Ok(()) => return Ok(ProgressLock { _file: file }),
            Err(std::fs::TryLockError::WouldBlock) => {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            Err(std::fs::TryLockError::Error(error)) => {
                return Err(format!("could not lock {}: {error}", path.display()));
            }
        }
    }
    Err(format!("progression file {} is busy; trying again with the next save", path.display()))
}

fn file_name(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "progression.json".to_string())
}

type Stamp = (SystemTime, u64);

fn stamp(path: &Path) -> Option<Stamp> {
    let data = std::fs::metadata(path).ok()?;
    Some((data.modified().ok()?, data.len()))
}

fn read(path: &Path) -> Result<HashMap<String, ProgressRecord>, String> {
    let bytes =
        std::fs::read(path).map_err(|error| format!("could not read {}: {error}", path.display()))?;
    let file: ProgressFile<HashMap<String, ProgressRecord>> = serde_json::from_slice(&bytes)
        .map_err(|error| format!("{} is not a readable progression file: {error}", path.display()))?;
    if file.version != 1 {
        return Err(format!(
            "{} uses progression version {}; this server supports version 1.",
            path.display(),
            file.version
        ));
    }
    Ok(file.players)
}

/// What the file holds, as far as this process knows.
pub struct ProgressStore {
    path: PathBuf,
    known: HashMap<String, ProgressRecord>,
    /// The file as this process last read or wrote it.
    stamp: Option<Stamp>,
    /// Records that did not get into the file yet.
    dirty: bool,
}

impl ProgressStore {
    /// A missing file is a fresh server; a malformed file is an error instead
    /// of silently wiping XP.
    pub fn open(path: &Path) -> Result<Self, String> {
        let mut store = Self {
            path: path.to_path_buf(),
            known: HashMap::new(),
            stamp: None,
            dirty: false,
        };
        if path.exists() {
            let stamp = stamp(path);
            store.known = read(path)?;
            store.stamp = stamp;
        }
        Ok(store)
    }

    pub fn records(&self) -> &HashMap<String, ProgressRecord> {
        &self.known
    }

    /// Writes the changed records. Returns the newer ones that another process
    /// put in the file. After an error the changes stay for the next save, and
    /// the file on disk is as it was.
    pub fn save(
        &mut self,
        changes: Vec<(String, ProgressRecord)>,
    ) -> Result<Vec<(String, ProgressRecord)>, String> {
        for (key, record) in changes {
            let known = self.known.get(&key);
            if known.is_none_or(|known| known.last_seen_ms <= record.last_seen_ms && *known != record) {
                self.known.insert(key, record);
                self.dirty = true;
            }
        }
        let _lock = lock_progression(&self.path)?;
        let mut foreign = Vec::new();
        let now = stamp(&self.path);
        if now.is_some() && now != self.stamp {
            for (key, record) in read(&self.path)? {
                let newer = self.known.get(&key).is_none_or(|known| known.last_seen_ms < record.last_seen_ms);
                if newer {
                    self.known.insert(key.clone(), record.clone());
                    foreign.push((key, record));
                }
            }
        }
        if self.dirty || now.is_none() {
            self.write()?;
            self.dirty = false;
        }
        self.stamp = stamp(&self.path);
        Ok(foreign)
    }

    /// Atomic: the old file stays until the new one is complete.
    fn write(&self) -> Result<(), String> {
        let path = &self.path;
        let file = ProgressFile {
            version: 1,
            players: &self.known,
        };
        let body = if self.known.len() <= PRETTY_UP_TO {
            serde_json::to_vec_pretty(&file)
        } else {
            serde_json::to_vec(&file)
        }
        .map_err(|error| format!("could not serialize progression: {error}"))?;
        let tmp = path.with_file_name(format!(".{}.{}.tmp", file_name(path), std::process::id()));
        std::fs::write(&tmp, body)
            .map_err(|error| format!("could not write {}: {error}", tmp.display()))?;
        if std::fs::rename(&tmp, path).is_err() {
            let copied = std::fs::copy(&tmp, path);
            let _ = std::fs::remove_file(&tmp);
            copied.map_err(|error| format!("could not replace {}: {error}", path.display()))?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(balance: i64, last_seen_ms: u64) -> ProgressRecord {
        ProgressRecord {
            account: None,
            name: "X".into(),
            xp: 0,
            level: 1,
            balance,
            last_seen_ms,
        }
    }

    #[test]
    fn the_newest_record_wins_and_the_others_hear_of_it() {
        let dir = std::env::temp_dir().join(format!("pnet-progress-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("progression.json");
        let _ = std::fs::remove_file(&path);
        let (mut one, mut two) = (ProgressStore::open(&path).unwrap(), ProgressStore::open(&path).unwrap());
        assert!(one.save(vec![("a".into(), record(1, 10))]).unwrap().is_empty());
        let heard = two.save(vec![("b".into(), record(2, 10)), ("a".into(), record(9, 5))]).unwrap();
        assert_eq!(heard, vec![("a".to_string(), record(1, 10))], "two had an older value of a");
        assert_eq!(one.save(Vec::new()).unwrap(), vec![("b".to_string(), record(2, 10))]);
        let disk = ProgressStore::open(&path).unwrap();
        assert_eq!((disk.known["a"].balance, disk.known["b"].balance), (1, 2));

        // A file that cannot be read is an error, never an empty server.
        std::fs::write(&path, b"{ half a file").unwrap();
        assert!(one.save(vec![("a".into(), record(3, 20))]).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"{ half a file");
        std::fs::remove_file(&path).unwrap();
        one.save(Vec::new()).unwrap();
        assert_eq!(ProgressStore::open(&path).unwrap().known["a"].balance, 3, "kept for the next save");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
