//! Hot reload: whoever saves a script has it in the game a moment later.
//!
//! A thread of its own looks at the folder with the resources, at names, sizes and times only: `resource.json` and the scripts that it
//! names. What has changed and then stayed as it is for one look is told by the resource's name; what to do about it is decided in
//! `Extensions::reload_changed`, on the thread that runs the rules. An editor that writes a file in pieces, or an upload over a slow line,
//! is therefore waited for, and a README beside the scripts changes nothing.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::thread::JoinHandle;
use std::time::{Duration, SystemTime};

use tracing::warn;

/// Between two looks. A change is told at the second look that finds it, so it takes one to two of them.
pub const EVERY: Duration = Duration::from_millis(400);
/// More scripts than that in one resource are not looked at.
const MOST_FILES: usize = 512;

/// The options of a server for this.
#[derive(clap::Args, Clone, Debug, Default)]
pub struct HotReloadArgs {
    /// Do not start a resource again when one of its files changes (an admin still can: /restart NAME).
    #[arg(long)]
    pub no_hot_reload: bool,
}

/// What a resource's files look like: size and time of each, None for one that is not there.
type Look = BTreeMap<PathBuf, Option<(u64, Option<SystemTime>)>>;
type Folder = BTreeMap<String, Look>;

fn stamp(path: &Path) -> Option<(u64, Option<SystemTime>)> {
    std::fs::metadata(path).ok().filter(|m| m.is_file()).map(|m| (m.len(), m.modified().ok()))
}

/// The scripts that a `resource.json` names, as far as it can be read: one that is being written is no mistake here.
fn scripts(manifest: &Path) -> BTreeSet<String> {
    let text = std::fs::read_to_string(manifest).unwrap_or_default();
    let Ok(json) = serde_json::from_str::<serde_json::Value>(text.trim_start_matches('\u{feff}')) else {
        return BTreeSet::new();
    };
    ["server_scripts", "client_scripts"]
        .iter()
        .filter_map(|list| json.get(list)?.as_array())
        .flatten()
        .filter_map(|path| path.as_str())
        .filter(|path| !path.contains("..") && !path.contains(':') && !path.starts_with(['/', '\\']))
        .take(MOST_FILES)
        .map(str::to_string)
        .collect()
}

/// Every resource in the folder, as `Extensions` counts them: a folder with a `resource.json` whose name begins with no `_` and no `.`.
fn look(folder: &Path) -> Folder {
    let mut out = Folder::new();
    for entry in std::fs::read_dir(folder).into_iter().flatten().flatten() {
        let Some(name) = entry.file_name().to_str().map(str::to_string) else { continue };
        let manifest = entry.path().join("resource.json");
        if name.starts_with(['_', '.']) || !manifest.is_file() {
            continue;
        }
        let mut files = Look::new();
        files.insert(manifest.clone(), stamp(&manifest));
        for script in scripts(&manifest) {
            let path = entry.path().join(script);
            let is = stamp(&path);
            files.insert(path, is);
        }
        out.insert(name, files);
    }
    out
}

/// Looks after the folder until it is dropped.
pub struct Watcher {
    news: mpsc::Receiver<String>,
    over: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Watcher {
    /// Everything that is in the folder now counts as known: start it before the resources are read.
    pub fn start(folder: PathBuf, every: Duration) -> Self {
        let (tell, news) = mpsc::channel();
        let over = Arc::<AtomicBool>::default();
        let end = over.clone();
        let mut known = look(&folder);
        let thread = std::thread::Builder::new().name("hot-reload".into()).spawn(move || {
            let mut before = known.clone();
            loop {
                for _ in 0..(every.as_millis() / 50).max(1) {
                    if end.load(Ordering::Relaxed) {
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
                let now = look(&folder);
                let names: BTreeSet<&String> = now.keys().chain(known.keys()).collect();
                let quiet: Vec<String> = names
                    .into_iter()
                    .filter(|name| now.get(*name) != known.get(*name) && now.get(*name) == before.get(*name))
                    .cloned()
                    .collect();
                for name in quiet {
                    match now.get(&name) {
                        Some(files) => known.insert(name.clone(), files.clone()),
                        None => known.remove(&name),
                    };
                    if tell.send(name).is_err() {
                        return;
                    }
                }
                before = now;
            }
        });
        if let Err(error) = &thread {
            warn!(target: "ext", "hot reload is off: {error}");
        }
        Self { news, over, thread: thread.ok() }
    }

    /// The resources whose files are others now, or gone, since the last time somebody asked.
    pub fn changed(&self) -> Vec<String> {
        self.news.try_iter().collect::<BTreeSet<_>>().into_iter().collect()
    }
}

impl Drop for Watcher {
    fn drop(&mut self) {
        self.over.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            thread.join().ok();
        }
    }
}
