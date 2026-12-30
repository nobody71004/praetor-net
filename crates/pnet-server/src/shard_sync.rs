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
//! - takes over characters that another server saved,
//! - looks whether the account is still there whose name somebody wanted here
//!   (nobody tells a server that an account was deleted), and gives a character
//!   another name when the database has its name for somebody else.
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
/// How often a server's rows are renewed: well inside `SILENT_MS`.
const RENEW_EVERY: Duration = Duration::from_secs(4);
/// How often the whole session table is read. The recent rows say what was
/// issued and ended; this also notices rows that were deleted, by hand or by a
/// server older than 0.10.9 on the same database.
const ALL_SESSIONS_EVERY: Duration = Duration::from_secs(20);
/// How often a database without the tables of the account service is asked again.
const SUSPENDED_AGAIN: Duration = Duration::from_secs(300);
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
    /// What this server's rows in the database say, and when they were renewed.
    announced: HashMap<u64, u64>,
    renewed: Option<Instant>,
    /// When every session was last read; in between only the recent ones are.
    sessions_read: Option<Instant>,
    /// When the database said that it knows no suspended accounts.
    suspended_read: Option<Instant>,
    /// Accounts whose name somebody else has in the database: their characters need another one.
    lost_names: Vec<u64>,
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
        self.announce(now)?;

        let others = self
            .database
            .online_elsewhere(&self.shard, now.saturating_sub(SILENT_MS))?;
        let read_ms = now_ms();
        let behind = self.last_good.elapsed().as_secs() + OVERLAP_SECONDS;
        let (new, gone) = if self.sessions_read.is_none_or(|at| at.elapsed() >= ALL_SESSIONS_EVERY) {
            let sessions = self.database.load_active_sessions(read_ms)?;
            if self.sessions_read.is_none() {
                self.database.purge_sessions(read_ms)?;
            }
            self.sessions_read = Some(Instant::now());
            self.sessions.lock().sync(sessions, read_ms)
        } else {
            let sessions = self.database.load_recent_sessions(behind)?;
            self.sessions.lock().update(sessions, read_ms)
        };
        // With a database from before the account service there is nothing to read, and no need to ask every two seconds.
        if self.suspended_read.is_none_or(|at| at.elapsed() >= SUSPENDED_AGAIN) {
            match self.database.suspended_accounts()? {
                Some(accounts) => {
                    let gone = self.core.lock().set_suspended(accounts);
                    if gone > 0 {
                        info!("{gone} player(s) of suspended accounts had to go");
                    }
                }
                None => self.suspended_read = Some(Instant::now()),
            }
        }
        let rows = self.database.load_recent_characters(behind)?;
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
        let asked = core.take_asked_owners();
        self.lost_names.extend(core.take_lost_names());
        drop(core);
        // Somebody wanted a name that another account has: is that one still there?
        if !asked.is_empty() {
            let rows = self.database.load_characters_of(&asked)?;
            self.core.lock().owners_looked_up(&asked, rows);
        }
        if !self.lost_names.is_empty() {
            let rows = self.database.load_characters_of(&self.lost_names)?;
            self.core.lock().names_lost(&std::mem::take(&mut self.lost_names), rows);
        }
        if new + gone + changed + sent_off > 0 {
            info!(
                "other servers: {new} new session(s), {gone} ended, {changed} character(s) updated, {} account(s) online there",
                others.len()
            );
        }
        self.last_good = Instant::now();
        Ok(())
    }

    /// Writes who came and who left since the last round, and renews the rest
    /// every few seconds in one statement.
    fn announce(&mut self, now: u64) -> Result<()> {
        if self.renewed.is_none() {
            self.database.clear_online(&self.shard, now)?;
            self.announced.clear();
        }
        let came: Vec<(u64, u64)> = self
            .since
            .iter()
            .filter(|(account, since)| self.announced.get(account) != Some(since))
            .map(|(account, since)| (*account, *since))
            .collect();
        let left: Vec<u64> = self
            .announced
            .keys()
            .filter(|account| !self.since.contains_key(account))
            .copied()
            .collect();
        self.database.announce_changes(&self.shard, &came, &left, now)?;
        self.announced = self.since.clone();
        if self.renewed.is_none_or(|at| at.elapsed() >= RENEW_EVERY) {
            let rows = self.database.renew_online(&self.shard, now)?;
            // Someone emptied the table (a restored backup): write it all again
            // in the next round.
            self.renewed = (rows as usize >= self.announced.len()).then(Instant::now);
        }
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

/// Reads what other servers did to sessions, every two seconds, for as long as
/// the process runs. For a gateway: it has accounts and no characters.
pub fn follow_sessions(database: Database, sessions: Arc<Mutex<SessionCache>>) -> Result<()> {
    thread::Builder::new().name("session-sync".into()).spawn(move || {
        let mut all_read = Instant::now();
        let mut last_good = Instant::now();
        let mut failing = false;
        loop {
            thread::sleep(INTERVAL);
            let read_ms = now_ms();
            let whole = all_read.elapsed() >= ALL_SESSIONS_EVERY;
            let rows = if whole {
                database.load_active_sessions(read_ms)
            } else {
                database.load_recent_sessions(last_good.elapsed().as_secs() + OVERLAP_SECONDS)
            };
            match rows {
                Ok(rows) if whole => {
                    sessions.lock().sync(rows, read_ms);
                    all_read = Instant::now();
                    last_good = all_read;
                    failing = false;
                }
                Ok(rows) => {
                    sessions.lock().update(rows, read_ms);
                    last_good = Instant::now();
                    failing = false;
                }
                Err(error) => {
                    if !std::mem::replace(&mut failing, true) {
                        warn!("sessions could not be read: {error:#}");
                    }
                }
            }
        }
    })?;
    Ok(())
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
            announced: HashMap::new(),
            renewed: None,
            sessions_read: None,
            suspended_read: None,
            lost_names: Vec::new(),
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
            if let Err(error) = round.database.clear_online(&round.shard, now_ms()) {
                warn!("could not sign the players off: {error:#}");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::charstore::CharacterStore;
    use crate::database::CharacterSave;
    use crate::protocol::Vec3;

    /// Two servers on one database: a name that somebody chooses on one is his on the other, a name that both give away in the same
    /// moment stays with the first one and nobody loses anything, and the name of a deleted account is free.
    #[test]
    fn names_on_two_servers() {
        let Ok(url) = std::env::var("PRAETOR_TEST_DATABASE_URL") else {
            return;
        };
        let database = Database::connect(&url).expect("connect");
        let stamp = now_ms() % 10_000_000;
        let first = 4_000_000_000 + stamp * 10;
        let who = |n: u64| crate::auth::Identity { account_id: first + n, username: format!("u{stamp}n{n}"), display_name: String::new() };
        let name = |text: &str| format!("{text}{stamp}");
        let server = |shard: &str| {
            let mut core = Core::new(shard, 7);
            core.set_character_store(database.load_all_characters().expect("load"), CharacterStore::start(database.clone()));
            Round {
                database: database.clone(),
                core: Arc::new(Mutex::new(core)),
                sessions: Arc::new(Mutex::new(SessionCache::from_stored(Vec::new()))),
                shard: format!("{shard}{stamp}"),
                cluster_group: None,
                since: HashMap::new(),
                announced: HashMap::new(),
                renewed: None,
                sessions_read: None,
                suspended_read: None,
                lost_names: Vec::new(),
                last_good: Instant::now(),
                failing: false,
            }
        };
        // Joins, earns something, and leaves. What he is called, and what he had.
        let play = |round: &Round, n: u64, wanted: &str, earns: i64| {
            let mut core = round.core.lock();
            let (id, profile, _) = core.join_as(wanted, Some(&who(n)), false).unwrap_or_else(|error| panic!("{n} as {wanted}: {error}"));
            core.economy_grant(id, earns);
            core.leave(id);
            (profile.name, profile.balance)
        };
        let settle = |rounds: &mut [&mut Round]| {
            for _ in 0..3 {
                for round in rounds.iter_mut() {
                    while round.core.lock().accounts_here().values().any(|player| *player == 0) {
                        thread::sleep(Duration::from_millis(5));
                    }
                    round.sync().expect("a round");
                }
            }
        };
        let (mut one, mut two) = (server("one"), server("two"));
        settle(&mut [&mut one, &mut two]);

        assert_eq!(play(&one, 1, &name("Ann"), 100), (name("Ann"), 7));
        settle(&mut [&mut one, &mut two]);
        assert_eq!(play(&two, 1, &name("Beth"), 10), (name("Beth"), 107));
        settle(&mut [&mut one, &mut two]);
        let row = database.load_character_for_account(first + 1).unwrap().unwrap();
        assert_eq!((row.name, row.balance), (name("Beth"), 117), "the database has the new name");
        assert_eq!(play(&one, 1, &name("Beth"), 0), (name("Beth"), 117));
        // Her old name is free on both, and her new one on neither.
        assert_eq!(play(&two, 2, &name("Ann"), 1), (name("Ann"), 7));
        settle(&mut [&mut one, &mut two]);
        assert_ne!(play(&one, 3, &name("Beth"), 0).0, name("Beth"));

        // The same name on both servers before either has heard of the other: for two new players, and for one who has something to lose.
        assert_eq!(play(&one, 4, &name("Cleo"), 40), (name("Cleo"), 7));
        assert_eq!(play(&two, 5, &name("Cleo"), 50), (name("Cleo"), 7), "the other one cannot know it yet");
        settle(&mut [&mut one, &mut two]);
        let stored = |n: u64| database.load_character_for_account(first + n).unwrap().map(|row| (row.name, row.balance)).unwrap();
        let (four, five) = (stored(4), stored(5));
        assert_eq!((four.1, five.1), (47, 57), "nobody loses anything");
        assert!((four.0 == name("Cleo")) != (five.0 == name("Cleo")), "{four:?} {five:?}");
        assert_eq!(play(&one, 1, &name("Dora"), 0).0, name("Dora"));
        assert_eq!(play(&two, 2, &name("Dora"), 5).0, name("Dora"));
        settle(&mut [&mut one, &mut two]);
        let (rich, other) = (stored(1), stored(2));
        assert_eq!((rich.1, other.1), (117, 13));
        assert!((rich.0 == name("Dora")) != (other.0 == name("Dora")), "{rich:?} {other:?}");
        // From then on both servers agree about who is who.
        for round in [&one, &two] {
            for n in [1, 2, 4, 5] {
                let (is, has) = stored(n);
                assert_eq!(play(round, n, &is, 0), (is, has), "player {n}");
            }
        }
        settle(&mut [&mut one, &mut two]);

        // Letters that the database takes for the same: until 0.6.0 nothing of the second one was ever saved.
        assert_eq!(play(&one, 6, &name("Jose"), 0).0, name("Jose"));
        settle(&mut [&mut one, &mut two]);
        play(&two, 7, &name("José"), 70);
        settle(&mut [&mut one, &mut two]);
        assert_eq!(stored(7).1, 77);

        // The account service deletes an account: the name is free as soon as somebody has asked for it.
        database.delete_character_for_test(first + 6);
        assert_ne!(play(&one, 8, &name("Jose"), 0).0, name("Jose"));
        settle(&mut [&mut one, &mut two]);
        let (is, _) = play(&one, 8, &name("Jose"), 0);
        settle(&mut [&mut one, &mut two]);
        assert_eq!(stored(8).0, is);
        assert_eq!(is, name("Jose"));
        for n in 1..9 {
            database.delete_character_for_test(first + n);
        }
    }

    /// How the database copes with a full cluster. Not part of the normal run:
    /// `PRAETOR_TEST_DATABASE_URL=... PNET_DB_PLAYERS=60000 cargo test --release
    /// -p pnet-server --bin pnet-server -- --ignored database_with_a_full_cluster --nocapture`
    #[test]
    #[ignore]
    fn database_with_a_full_cluster() {
        let Ok(url) = std::env::var("PRAETOR_TEST_DATABASE_URL") else {
            return;
        };
        let players: u64 = std::env::var("PNET_DB_PLAYERS")
            .ok()
            .and_then(|text| text.parse().ok())
            .unwrap_or(60_000);
        let zones: u64 = 16;
        let database = Database::connect(&url).expect("connect");
        let first = 3_000_000_000_u64;
        let row = |n: u64, saved_ms| CharacterSave {
            account_id: first + n,
            name: format!("Bench{n}"),
            xp: n as u32,
            level: 1,
            balance: saved_ms as i64,
            character_hash: 1,
            model: 2,
            position: Vec3::new(n as f32, 2.0, 3.0),
            health: 100.0,
            armor: 0.0,
            saved_ms,
            named: false,
        };
        let drain = |store: &CharacterStore| {
            while !store.unsaved().is_empty() {
                thread::sleep(Duration::from_millis(5));
            }
        };
        let store = CharacterStore::start(database.clone());
        for round in 0..3 {
            let started = Instant::now();
            for n in 0..players {
                store.save(row(n, now_ms()));
            }
            let queued = started.elapsed();
            drain(&store);
            println!(
                "round {round}: {players} characters queued in {:.0} ms, saved in {:.2} s ({:.0}/s)",
                queued.as_secs_f64() * 1e3,
                started.elapsed().as_secs_f64(),
                players as f64 / started.elapsed().as_secs_f64()
            );
        }
        let some = players.min(5_000);
        let started = Instant::now();
        for n in 0..some {
            database.save(&row(n, now_ms())).expect("save");
        }
        let each = started.elapsed().as_secs_f64() / some as f64;
        println!(
            "0.10.8, one commit per character: {:.2} ms each, {players} take {:.0} s",
            each * 1e3,
            each * players as f64
        );

        // Every zone announces its players and reads the others', as in play.
        let mut slowest = [Duration::ZERO; 3];
        for zone in 0..zones {
            let shard = format!("bench/zone{zone}");
            let mine: Vec<(u64, u64)> = (0..players)
                .filter(|n| n % zones == zone)
                .map(|n| (first + n, 1))
                .collect();
            let started = Instant::now();
            database.clear_online(&shard, now_ms()).expect("clear");
            database.announce_changes(&shard, &mine, &[], now_ms()).expect("announce");
            slowest[0] = slowest[0].max(started.elapsed());
        }
        for zone in 0..zones {
            let shard = format!("bench/zone{zone}");
            let started = Instant::now();
            let come = [(first + players + zone, 1)];
            database.announce_changes(&shard, &come, &[first + zone], now_ms()).expect("announce");
            database.renew_online(&shard, now_ms()).expect("renew");
            slowest[1] = slowest[1].max(started.elapsed());
            let started = Instant::now();
            let others = database.online_elsewhere(&shard, now_ms() - SILENT_MS).expect("others");
            let online = started.elapsed();
            let rows = database.load_recent_characters(7).expect("recent characters");
            database.load_recent_sessions(7).expect("recent sessions");
            slowest[2] = slowest[2].max(started.elapsed());
            if zone == 0 {
                println!(
                    "one round reads {} accounts elsewhere in {:.0} ms and {} recent characters in {:.0} ms",
                    others.len(),
                    online.as_secs_f64() * 1e3,
                    rows.len(),
                    (started.elapsed() - online).as_secs_f64() * 1e3
                );
            }
        }
        println!(
            "{zones} zones: first announcement {:.0} ms, later ones {:.0} ms, reading {:.0} ms (slowest zone)",
            slowest[0].as_secs_f64() * 1e3,
            slowest[1].as_secs_f64() * 1e3,
            slowest[2].as_secs_f64() * 1e3
        );
        for zone in 0..zones {
            database.clear_online(&format!("bench/zone{zone}"), now_ms()).expect("clear");
        }
    }
}
