//! Off-loop character persistence.
//!
//! The game loop only writes the latest row into a small map and wakes the
//! writer. A dedicated thread owns every MariaDB call, so a slow or unavailable
//! database cannot hold the state lock or stall a tick or a join.
//!
//! The map is keyed by account id, so a burst of saves for one account
//! collapses to the newest row. Memory stays bounded by the number of
//! characters, not by how long the database is down.

use crate::database::{CharacterSave, Database};
use std::collections::HashMap;
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;
use tracing::{info, warn};

const RETRY: Duration = Duration::from_secs(2);

#[derive(Default)]
struct Pending {
    saves: HashMap<u64, CharacterSave>,
    /// Accounts of the batch that the writer is busy with.
    writing: Vec<u64>,
    closed: bool,
}

struct Queue {
    pending: Mutex<Pending>,
    signal: Condvar,
}

/// Handle for the character writer thread. `save` only updates the pending map
/// and never waits for MariaDB.
pub struct CharacterStore {
    queue: Arc<Queue>,
    worker: Option<JoinHandle<()>>,
}

fn lock_pending(queue: &Queue) -> std::sync::MutexGuard<'_, Pending> {
    queue
        .pending
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl CharacterStore {
    pub fn start(database: Database) -> Self {
        let queue = Arc::new(Queue {
            pending: Mutex::new(Pending::default()),
            signal: Condvar::new(),
        });
        let worker_queue = queue.clone();
        let worker = thread::Builder::new()
            .name("character-store".into())
            .spawn(move || {
                loop {
                    let batch = {
                        let mut pending = lock_pending(&worker_queue);
                        while pending.saves.is_empty() && !pending.closed {
                            pending = worker_queue
                                .signal
                                .wait(pending)
                                .unwrap_or_else(|poisoned| poisoned.into_inner());
                        }
                        if pending.closed && pending.saves.is_empty() {
                            break;
                        }
                        let batch = std::mem::take(&mut pending.saves);
                        pending.writing = batch.keys().copied().collect();
                        batch
                    };
                    let mut failed = Vec::new();
                    for (_, save) in batch {
                        match database.save(&save) {
                            Ok(true) => {}
                            Ok(false) => warn!(
                                "character save for {} (account {}) wrote no row; another row owns the name or is newer",
                                save.name, save.account_id
                            ),
                            Err(error) => {
                                warn!("character save failed for {}: {error}", save.name);
                                failed.push(save);
                            }
                        }
                    }
                    let mut pending = lock_pending(&worker_queue);
                    pending.writing.clear();
                    // Try again in a moment, unless a newer row is waiting or
                    // the server stops: then progression.json has the values.
                    if !failed.is_empty() && !pending.closed {
                        for save in failed {
                            pending.saves.entry(save.account_id).or_insert(save);
                        }
                        drop(
                            worker_queue
                                .signal
                                .wait_timeout_while(pending, RETRY, |pending| !pending.closed),
                        );
                    }
                }
                info!("character writer stopped");
            })
            .expect("spawn character writer");
        Self {
            queue,
            worker: Some(worker),
        }
    }

    /// Accounts with a save that is not in the database yet.
    pub fn unsaved(&self) -> Vec<u64> {
        let pending = lock_pending(&self.queue);
        let mut accounts: Vec<u64> = pending.saves.keys().copied().collect();
        accounts.extend(&pending.writing);
        accounts
    }

    /// Queue the newest row for this account. Older queued rows are replaced.
    pub fn save(&self, save: CharacterSave) {
        let mut pending = lock_pending(&self.queue);
        pending.saves.insert(save.account_id, save);
        self.queue.signal.notify_one();
    }
}

impl Drop for CharacterStore {
    fn drop(&mut self) {
        {
            let mut pending = lock_pending(&self.queue);
            pending.closed = true;
        }
        self.queue.signal.notify_all();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}
