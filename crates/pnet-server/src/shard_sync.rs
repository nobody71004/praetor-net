//! Several game servers on one account database.
//!
//! A server keeps sessions and characters in memory, so a join never waits for
//! MariaDB. This thread keeps that memory right while other servers use the
//! same database. Every two seconds it
//!
//! - says which accounts play here (`online_accounts`),
//! - reads which accounts play on another server: they cannot join here until
//!   they have left there and their character is saved,
//! - takes over sessions that another server issued or ended,
//! - takes over characters that another server saved.
//!
//! The order matters. A server keeps an account in its list until the last save
//! is in the database, and the list is read before the characters. So when an
//! account is free to join here, the newest values of its character are here.
//! Only a visit shorter than two seconds can go unnoticed at the next join; the
//! round after that join puts the money and XP right.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::Result;
use parking_lot::Mutex;
use tracing::{info, warn};

use crate::auth::SessionCache;
use crate::database::Database;
use crate::state::Core;

const INTERVAL: Duration = Duration::from_secs(2);
/// A server that has been silent for this long no longer holds its players.
const SILENT_MS: u64 = 10_000;
/// Read this much more than the time since the last round.
const OVERLAP_SECONDS: u64 = 5;
/// Without the database for this long, nobody is kept out because of it.
const GIVE_UP: Duration = Duration::from_secs(30);

pub struct ShardSync {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<Round>>,
}

struct Round {
    database: Database,
    core: Arc<Mutex<Core>>,
    sessions: Arc<Mutex<SessionCache>>,
    shard: String,
    /// Prefix shared by zones of one cluster (for example "cluster/"). An
    /// account imported by a handoff is not sent away because its old zone is
    /// still in its last announcement for a moment; every other competing
    /// login is still handled like another server.
    cluster_group: Option<String>,
    /// When each account came to this server.
    since: HashMap<u64, u64>,
    last_good: Instant,
    failing: bool,
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

impl Round {
    fn sync(&mut self) -> Result<()> {
        let now = now_ms();
        let here = self.core.lock().accounts_here();
        self.since.retain(|account, _| here.contains_key(account));
        for account in here.keys() {
            self.since.entry(*account).or_insert(now);
        }
        let mine: Vec<(u64, u64)> = self.since.iter().map(|(a, s)| (*a, *s)).collect();
        self.database.announce_online(&self.shard, &mine, now)?;

        let others = self
            .database
            .online_elsewhere(&self.shard, now.saturating_sub(SILENT_MS))?;
        let read_ms = now_ms();
        let sessions = self.database.load_active_sessions(read_ms)?;
        let behind = self.last_good.elapsed().as_secs() + OVERLAP_SECONDS;
        let rows = self.database.load_recent_characters(behind)?;

        let (new, gone) = self.sessions.lock().sync(sessions, read_ms);
        let elsewhere: HashSet<u64> = others.iter().map(|(account, ..)| *account).collect();
        let mut core = self.core.lock();
        let changed = core.merge_characters(elsewhere, rows);
        // Two joins within the same two seconds: the later one goes.
        let mut sent_off = 0;
        for (account, shard, their_since) in &others {
            let (Some(player), Some(my_since)) = (here.get(account), self.since.get(account))
            else {
                continue;
            };
            let same_cluster = self
                .cluster_group
                .as_deref()
                .is_some_and(|group| shard.starts_with(group));
            if same_cluster && core.is_handoff_imported(*player) {
                continue;
            }
            let they_were_first = (their_since, shard.as_str()) < (my_since, self.shard.as_str());
            if *player != 0
                && they_were_first
                && core.send_away_unsaved(*player, "this account plays on another server")
            {
                sent_off += 1;
                info!("account {account} is on {shard} already; player {player} leaves");
            }
        }
        drop(core);
        if new + gone + changed + sent_off > 0 {
            info!(
                "other servers: {new} new session(s), {gone} ended, {changed} character(s) updated, {} account(s) online there",
                others.len()
            );
        }
        self.last_good = Instant::now();
        Ok(())
    }

    fn run_once(&mut self) {
        match self.sync() {
            Ok(()) if self.failing => {
                self.failing = false;
                info!("account database is back");
            }
            Ok(()) => {}
            Err(error) => {
                if !self.failing {
                    warn!("accounts of other servers could not be read: {error:#}");
                }
                self.failing = true;
                if self.last_good.elapsed() > GIVE_UP {
                    self.core
                        .lock()
                        .merge_characters(HashSet::new(), Vec::new());
                }
            }
        }
    }
}

impl ShardSync {
    /// The first round is done when this returns.
    pub fn start(
        database: Database,
        core: Arc<Mutex<Core>>,
        sessions: Arc<Mutex<SessionCache>>,
        shard: String,
    ) -> Result<Self> {
        Self::start_grouped(database, core, sessions, shard, None)
    }

    /// Like `start`, with a cluster prefix for zones of one cluster that hand
    /// players to each other over live handoff.
    pub fn start_grouped(
        database: Database,
        core: Arc<Mutex<Core>>,
        sessions: Arc<Mutex<SessionCache>>,
        shard: String,
        cluster_group: Option<String>,
    ) -> Result<Self> {
        let shard: String = shard.chars().take(96).collect();
        info!("sharing accounts and characters with other servers on this database as \"{shard}\"");
        let mut round = Round {
            database,
            core,
            sessions,
            shard,
            cluster_group,
            since: HashMap::new(),
            last_good: Instant::now(),
            failing: false,
        };
        round.run_once();
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        let thread = thread::Builder::new()
            .name("shard-sync".into())
            .spawn(move || {
                while !flag.load(Ordering::SeqCst) {
                    thread::park_timeout(INTERVAL);
                    if !flag.load(Ordering::SeqCst) {
                        round.run_once();
                    }
                }
                round
            })?;
        Ok(Self {
            stop,
            thread: Some(thread),
        })
    }

    /// Call after the last character is saved: the players may go elsewhere.
    pub fn stop(mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let Some(thread) = self.thread.take() else {
            return;
        };
        thread.thread().unpark();
        if let Ok(round) = thread.join() {
            if let Err(error) = round.database.announce_online(&round.shard, &[], now_ms()) {
                warn!("could not sign the players off: {error:#}");
            }
        }
    }
}
