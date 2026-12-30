//! Off-loop character persistence.
//!
//! The game keeps every character in memory; that is what plays. The game loop
//! only writes the latest row of a character into a small map and wakes a
//! writer. Writer threads own every MariaDB call, so a slow or unavailable
//! database cannot hold the state lock or stall a tick or a join.
//!
//! A map is keyed by account id, so a burst of saves for one account collapses
//! to the newest row. Memory stays bounded by the number of characters, not by
//! how long the database is down.
//!
//! For 60,000 players (0.10.9): several writers, each with its own accounts,
//! and up to a thousand characters in one transaction. One writer with one
//! commit per character took minutes for one round of saves.

use crate::database::{CharacterSave, Database, Saved};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use tracing::{debug, info, warn};

const RETRY: Duration = Duration::from_secs(2);
const WRITERS: usize = 4;
/// Characters in one transaction.
const BATCH: usize = 1_000;
/// Fewer than this go one by one, which also reports a refused row.
const SMALL: usize = 16;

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
    /// Accounts whose character did not get the name that this server has given it (`Core::names_lost`).
    lost: Mutex<Vec<u64>>,
}

/// Handle for the character writer threads. `save` only updates a pending map
/// and never waits for MariaDB.
pub struct CharacterStore {
    queues: Vec<Arc<Queue>>,
    workers: Vec<JoinHandle<()>>,
}

fn lock_pending(queue: &Queue) -> std::sync::MutexGuard<'_, Pending> {
    queue
        .pending
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Writes one batch, the names that are new to the database first. Returns what must be tried again, and the accounts whose name somebody
/// else has there.
fn write(database: &Database, batch: Vec<CharacterSave>) -> (Vec<CharacterSave>, Vec<u64>) {
    let named: Vec<(u64, String)> = batch.iter().filter(|save| save.named).map(|save| (save.account_id, save.name.clone())).collect();
    for (account, name) in &named {
        if let Err(error) = database.rename_character(*account, name) {
            warn!("the character of account {account} could not be called {name}: {error}");
            return (batch, Vec::new());
        }
    }
    let failed = write_values(database, batch);
    if named.is_empty() {
        return (failed, Vec::new());
    }
    let accounts: Vec<u64> = named.iter().map(|(account, _)| *account).collect();
    let stored = match database.character_names(&accounts) {
        Ok(stored) => stored,
        Err(error) => {
            warn!("the names of {} characters could not be read back: {error}", accounts.len());
            return (failed, Vec::new());
        }
    };
    let again: HashSet<u64> = failed.iter().map(|save| save.account_id).collect();
    let lost = named
        .into_iter()
        .filter(|(account, _)| !again.contains(account))
        .filter(|(account, name)| stored.get(account).is_none_or(|there| there.trim().to_lowercase() != name.trim().to_lowercase()))
        .map(|(account, _)| account)
        .collect();
    (failed, lost)
}

fn write_values(database: &Database, mut batch: Vec<CharacterSave>) -> Vec<CharacterSave> {
    if batch.len() <= SMALL {
        batch.retain(|save| match database.save(save) {
            Ok(Saved::Stored) => false,
            Ok(Saved::Newer) => {
                debug!("character {} (account {}): the database has a newer state", save.name, save.account_id);
                false
            }
            Ok(Saved::NameTaken(holder)) => {
                let whose = holder.map_or("a character without an account".to_string(), |id| format!("account {id}"));
                warn!(
                    "character save for {} (account {}) kept nothing: {whose} has the name",
                    save.name, save.account_id
                );
                false
            }
            Ok(Saved::Refused) => {
                warn!("character save for {} (account {}) kept nothing", save.name, save.account_id);
                false
            }
            Err(error) => {
                warn!("character save failed for {}: {error}", save.name);
                true
            }
        });
        return batch;
    }
    // In key order, so two writers never wait for each other's rows in a circle.
    batch.sort_unstable_by_key(|save| save.account_id);
    for attempt in 1..=3 {
        match database.save_many(&batch) {
            Ok(()) => return Vec::new(),
            Err(error) if attempt < 3 => {
                tracing::debug!("character batch, attempt {attempt}: {error}");
                thread::sleep(Duration::from_millis(20 * attempt));
            }
            Err(error) => warn!("{} character saves failed: {error}", batch.len()),
        }
    }
    batch
}

fn run(database: Database, queue: Arc<Queue>, number: usize) {
    loop {
        let batch: Vec<CharacterSave> = {
            let mut pending = lock_pending(&queue);
            while pending.saves.is_empty() && !pending.closed {
                pending = queue
                    .signal
                    .wait(pending)
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
            }
            if pending.closed && pending.saves.is_empty() {
                break;
            }
            let batch: Vec<CharacterSave> = if pending.saves.len() <= BATCH {
                std::mem::take(&mut pending.saves).into_values().collect()
            } else {
                let accounts: Vec<u64> = pending.saves.keys().take(BATCH).copied().collect();
                accounts.iter().filter_map(|account| pending.saves.remove(account)).collect()
            };
            pending.writing = batch.iter().map(|save| save.account_id).collect();
            batch
        };
        let count = batch.len();
        let started = Instant::now();
        let (failed, lost) = write(&database, batch);
        if !lost.is_empty() {
            queue.lost.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).extend(lost);
        }
        if started.elapsed() > Duration::from_secs(1) {
            warn!("the character database is slow: {count} characters took {:.1} s", started.elapsed().as_secs_f32());
        }
        let mut pending = lock_pending(&queue);
        pending.writing.clear();
        // Try again in a moment, unless a newer row is waiting or the server
        // stops: then progression.json has the values.
        if !failed.is_empty() && !pending.closed {
            for save in failed {
                let named = save.named;
                pending.saves.entry(save.account_id).or_insert(save).named |= named;
            }
            drop(
                queue
                    .signal
                    .wait_timeout_while(pending, RETRY, |pending| !pending.closed),
            );
        }
    }
    info!("character writer {number} stopped");
}

impl CharacterStore {
    pub fn start(database: Database) -> Self {
        let queues: Vec<Arc<Queue>> = (0..WRITERS)
            .map(|_| {
                Arc::new(Queue {
                    pending: Mutex::new(Pending::default()),
                    signal: Condvar::new(),
                    lost: Mutex::new(Vec::new()),
                })
            })
            .collect();
        let workers = queues
            .iter()
            .enumerate()
            .map(|(number, queue)| {
                let (database, queue) = (database.clone(), queue.clone());
                thread::Builder::new()
                    .name(format!("character-store-{number}"))
                    .spawn(move || run(database, queue, number))
                    .expect("spawn character writer")
            })
            .collect();
        Self { queues, workers }
    }

    /// Accounts with a save that is not in the database yet.
    pub fn unsaved(&self) -> Vec<u64> {
        let mut accounts = Vec::new();
        for queue in &self.queues {
            let pending = lock_pending(queue);
            accounts.extend(pending.saves.keys());
            accounts.extend(&pending.writing);
        }
        accounts
    }

    /// The accounts whose name somebody else has in the database, since the last call.
    pub fn take_lost_names(&self) -> Vec<u64> {
        let mut lost = Vec::new();
        for queue in &self.queues {
            lost.append(&mut queue.lost.lock().unwrap_or_else(|poisoned| poisoned.into_inner()));
        }
        lost
    }

    /// Queue the newest row for this account. Older queued rows are replaced; that one of them had a new name is not forgotten.
    pub fn save(&self, mut save: CharacterSave) {
        let queue = &self.queues[(save.account_id % self.queues.len() as u64) as usize];
        let mut pending = lock_pending(queue);
        let idle = pending.saves.is_empty();
        save.named |= pending.saves.get(&save.account_id).is_some_and(|waiting| waiting.named);
        pending.saves.insert(save.account_id, save);
        if idle {
            queue.signal.notify_one();
        }
    }
}

impl Drop for CharacterStore {
    fn drop(&mut self) {
        for queue in &self.queues {
            lock_pending(queue).closed = true;
            queue.signal.notify_all();
        }
        for worker in self.workers.drain(..) {
            let _ = worker.join();
        }
    }
}
