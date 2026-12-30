//! MariaDB/MySQL character store.
//!
//! The server keeps `progression.json` as a timestamped backup. When
//! `--database-url` (or `PRAETOR_DATABASE_URL`) is set, characters live in
//! MariaDB. The schema is created on startup; a server with no database keeps
//! using the JSON file exactly as before.
//!
//! The table is deliberately one row per character, keyed by the case-folded
//! player name. It can be read from other tools (website, admin panel) without
//! touching the game protocol.

use crate::protocol::Vec3;
use anyhow::{bail, Context, Result};
use mysql::prelude::*;
use mysql::{Opts, Pool};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
#[cfg(test)]
use std::time::{SystemTime, UNIX_EPOCH};
use tracing::info;

/// Each migration runs once. Keep them in order; never edit an old one.
const MIGRATIONS: &[(i32, &str)] = &[
    (
        1,
        r#"CREATE TABLE IF NOT EXISTS characters (
            id BIGINT UNSIGNED NOT NULL AUTO_INCREMENT,
            name VARCHAR(24) NOT NULL,
            name_key VARCHAR(24) NOT NULL,
            xp INT UNSIGNED NOT NULL DEFAULT 0,
            level SMALLINT UNSIGNED NOT NULL DEFAULT 1,
            balance BIGINT NOT NULL DEFAULT 0,
            character_hash INT UNSIGNED NOT NULL DEFAULT 0,
            model BIGINT UNSIGNED NOT NULL DEFAULT 0,
            position_x DOUBLE NOT NULL DEFAULT 0,
            position_y DOUBLE NOT NULL DEFAULT 0,
            position_z DOUBLE NOT NULL DEFAULT 0,
            health FLOAT NOT NULL DEFAULT 100,
            armor FLOAT NOT NULL DEFAULT 0,
            metadata JSON NULL,
            created_at TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP,
            last_seen TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP ON UPDATE CURRENT_TIMESTAMP,
            PRIMARY KEY (id),
            UNIQUE KEY characters_name_key (name_key),
            KEY characters_last_seen (last_seen)
        ) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_unicode_ci"#,
    ),
    // A 24-character name can expand when case-folded (for example a capital
    // dotted I becomes two code points), so the key column is wider than the
    // display name.
    (
        2,
        "ALTER TABLE characters MODIFY name_key VARCHAR(64) NOT NULL",
    ),
    // Millisecond timestamp for last-write-wins reconciliation with the JSON
    // backup. The TIMESTAMP column only has one-second resolution.
    (
        3,
        "ALTER TABLE characters ADD COLUMN last_seen_ms BIGINT UNSIGNED NOT NULL DEFAULT 0",
    ),
    (
        4,
        r#"CREATE TABLE IF NOT EXISTS accounts (
            id BIGINT UNSIGNED NOT NULL AUTO_INCREMENT,
            username VARCHAR(32) NOT NULL,
            username_key VARCHAR(32) NOT NULL,
            display_name VARCHAR(48) NOT NULL,
            password_hash VARCHAR(255) NOT NULL,
            created_at TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP,
            last_login TIMESTAMP NULL,
            PRIMARY KEY (id),
            UNIQUE KEY accounts_username_key (username_key)
        ) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_unicode_ci"#,
    ),
    (
        5,
        r#"CREATE TABLE IF NOT EXISTS sessions (
            token_hash CHAR(64) NOT NULL,
            account_id BIGINT UNSIGNED NOT NULL,
            created_at TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP,
            expires_at_ms BIGINT UNSIGNED NOT NULL,
            last_seen TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP ON UPDATE CURRENT_TIMESTAMP,
            PRIMARY KEY (token_hash),
            KEY sessions_account (account_id)
        ) ENGINE=InnoDB DEFAULT CHARSET=ascii COLLATE=ascii_bin"#,
    ),
    (
        6,
        "ALTER TABLE characters ADD COLUMN account_id BIGINT UNSIGNED NULL, ADD UNIQUE KEY characters_account (account_id)",
    ),
    // Which account plays on which server right now, renewed every two seconds
    // (shard_sync.rs). It keeps one account from playing on two servers at once.
    (
        7,
        r#"CREATE TABLE IF NOT EXISTS online_accounts (
            shard VARCHAR(96) NOT NULL,
            account_id BIGINT UNSIGNED NOT NULL,
            since_ms BIGINT UNSIGNED NOT NULL,
            seen_ms BIGINT UNSIGNED NOT NULL,
            PRIMARY KEY (shard, account_id),
            KEY online_accounts_seen (seen_ms)
        ) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin"#,
    ),
    // Servers read each other's new sessions every two seconds (0.10.9: only
    // the recent ones, no longer the whole table).
    (8, "ALTER TABLE sessions ADD KEY sessions_last_seen (last_seen)"),
];

/// Rows in one multi-row statement.
const ROWS_PER_STATEMENT: usize = 250;

/// An account with its character, for the list of people an owner picks from.
#[derive(Clone, Debug)]
pub struct Person {
    pub account_id: u64,
    pub username: String,
    pub display_name: String,
    /// Empty: the account has not played yet.
    pub character: String,
    pub level: u16,
    pub last_seen_ms: u64,
}

/// One server account. `password_hash` is an Argon2 string and never leaves
/// the server through a public response.
#[derive(Clone, Debug)]
pub struct AccountRecord {
    pub id: u64,
    pub username: String,
    pub display_name: String,
    pub password_hash: String,
}

/// The account behind a valid session token.
#[derive(Clone, Debug)]
pub struct SessionAccount {
    pub account_id: u64,
    pub username: String,
    pub display_name: String,
}

/// One unexpired session row, loaded into the in-memory auth cache at startup.
#[derive(Clone, Debug)]
pub struct StoredSession {
    pub token_hash: String,
    pub account_id: u64,
    pub username: String,
    pub display_name: String,
    pub expires_at_ms: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CharacterRow {
    pub id: u64,
    /// None for a row created before accounts. Such a row reserves its name.
    pub account_id: Option<u64>,
    pub name: String,
    pub xp: u32,
    pub level: u16,
    pub balance: i64,
    pub character_hash: u32,
    pub model: u64,
    pub position: Vec3,
    pub health: f32,
    pub armor: f32,
    pub last_seen_ms: u64,
}

/// The values the game loop hands to the writer on leave and every 30 seconds.
#[derive(Clone, Debug)]
pub struct CharacterSave {
    pub account_id: u64,
    pub name: String,
    pub xp: u32,
    pub level: u16,
    pub balance: i64,
    pub character_hash: u32,
    pub model: u64,
    pub position: Vec3,
    pub health: f32,
    pub armor: f32,
    /// When the game loop took these values. The newest one wins in the
    /// database, whichever server wrote it.
    pub saved_ms: u64,
    /// The database does not know the character under this name yet: it is new, or it is called something else there.
    pub named: bool,
}

/// What became of a character that was to be saved.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Saved {
    /// The database holds these values: written now, or the same ones already.
    Stored,
    /// It holds a newer state of this character, which another server or zone wrote.
    Newer,
    /// Another character has the name (of this account, or of none). Nothing was kept.
    NameTaken(Option<u64>),
    /// Nothing was kept, and neither of these is why.
    Refused,
}

/// The 13 selected columns. A struct is used because mysql implements
/// `FromRow` for tuples only up to 12 values. Field order matches the SELECT.
#[derive(mysql::prelude::FromRow)]
struct CharacterDbRow {
    id: u64,
    name: String,
    xp: u32,
    level: u16,
    balance: i64,
    character_hash: u32,
    model: u64,
    position_x: f64,
    position_y: f64,
    position_z: f64,
    health: f32,
    armor: f32,
    last_seen_ms: u64,
    account_id: Option<u64>,
}

impl CharacterDbRow {
    fn into_row(self) -> CharacterRow {
        CharacterRow {
            id: self.id,
            account_id: self.account_id,
            name: self.name,
            xp: self.xp,
            level: self.level,
            balance: self.balance,
            character_hash: self.character_hash,
            model: self.model,
            position: Vec3::new(
                self.position_x as f32,
                self.position_y as f32,
                self.position_z as f32,
            ),
            health: self.health,
            armor: self.armor,
            last_seen_ms: self.last_seen_ms,
        }
    }
}

#[derive(Clone)]
pub struct Database {
    pool: Pool,
    label: String,
}

/// The upsert behind `Database::save`, for `rows` characters. `last_seen_ms` is
/// set last: every line above it compares with the old value.
fn upsert_characters(rows: usize) -> String {
    const GUARD: &str = "characters.account_id <=> VALUES(account_id) AND VALUES(last_seen_ms) >= characters.last_seen_ms";
    const VALUES: &str = "(?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, CURRENT_TIMESTAMP, ?)";
    let columns = [
        "xp", "level", "balance", "character_hash", "model", "position_x", "position_y", "position_z", "health",
        "armor",
    ];
    let mut updates: Vec<String> = columns
        .iter()
        .map(|column| format!("{column} = IF({GUARD}, VALUES({column}), {column})"))
        .collect();
    updates.push(format!("last_seen = IF({GUARD}, CURRENT_TIMESTAMP, last_seen)"));
    updates.push(format!("last_seen_ms = IF({GUARD}, VALUES(last_seen_ms), last_seen_ms)"));
    format!(
        "INSERT INTO characters
            (name, name_key, account_id, xp, level, balance, character_hash, model,
             position_x, position_y, position_z, health, armor, last_seen, last_seen_ms)
         VALUES {}
         ON DUPLICATE KEY UPDATE {}",
        vec![VALUES; rows].join(", "),
        updates.join(", ")
    )
}

fn character_values(saves: &[CharacterSave]) -> Vec<mysql::Value> {
    let mut values: Vec<mysql::Value> = Vec::with_capacity(saves.len() * 14);
    for save in saves {
        values.push(save.name.as_str().into());
        values.push(save.name.trim().to_lowercase().into());
        values.push(save.account_id.into());
        values.push(save.xp.into());
        values.push(save.level.into());
        values.push(save.balance.into());
        values.push(save.character_hash.into());
        values.push(save.model.into());
        values.push(f64::from(save.position.x).into());
        values.push(f64::from(save.position.y).into());
        values.push(f64::from(save.position.z).into());
        values.push(save.health.into());
        values.push(save.armor.into());
        values.push(save.saved_ms.into());
    }
    values
}

impl Database {
    /// Connect, create the schema and verify the connection.
    pub fn connect(url: &str) -> Result<Self> {
        let opts = Opts::from_url(url).context("invalid database URL")?;
        let pool = Pool::new(opts).context("could not open the database pool")?;
        let database = Self {
            pool,
            label: redact_url(url),
        };
        database.migrate()?;
        // Fail fast when the server cannot really read the schema.
        let mut conn = database
            .pool
            .get_conn()
            .context("could not connect to the database")?;
        conn.query_drop("SELECT 1").context("database ping")?;
        Ok(database)
    }

    /// The URL with the password removed, for logs.
    pub fn label(&self) -> &str {
        &self.label
    }

    fn migrate(&self) -> Result<()> {
        let mut conn = self.pool.get_conn()?;
        // The zones of a cluster start together on one database.
        let locked: Option<Option<i32>> = conn.query_first("SELECT GET_LOCK('leonidamp_schema', 60)")?;
        if locked.flatten() != Some(1) {
            bail!("another server is still changing the database schema");
        }
        let result = Self::migrate_locked(&mut conn);
        conn.query_drop("DO RELEASE_LOCK('leonidamp_schema')")?;
        result
    }

    fn migrate_locked(conn: &mut mysql::PooledConn) -> Result<()> {
        conn.query_drop(
            r#"CREATE TABLE IF NOT EXISTS schema_migrations (
                version INT NOT NULL PRIMARY KEY,
                applied_at TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP
            ) ENGINE=InnoDB"#,
        )?;
        for (version, sql) in MIGRATIONS {
            let applied: Option<i32> = conn.exec_first(
                "SELECT version FROM schema_migrations WHERE version = ?",
                (*version,),
            )?;
            if applied.is_some() {
                continue;
            }
            conn.query_drop(*sql)?;
            conn.exec_drop(
                "INSERT INTO schema_migrations (version) VALUES (?)",
                (*version,),
            )?;
            info!("character database: applied schema version {version}");
        }
        Ok(())
    }

    /// Upsert one account-owned character. Called on the writer thread, never
    /// on the game loop. If the row is missing (database restored or wiped),
    /// this recreates it. The guard stops a save from writing stats into a
    /// legacy row that happens to hold the same name, and from replacing newer
    /// values that another server wrote. `last_seen_ms` is set last: every line
    /// above it compares with the old value.
    pub fn save(&self, save: &CharacterSave) -> Result<Saved> {
        let mut conn = self.pool.get_conn()?;
        conn.exec_drop(upsert_characters(1), character_values(std::slice::from_ref(save)))?;
        if conn.affected_rows() > 0 {
            return Ok(Saved::Stored);
        }
        // No row was changed. The database says the same for a row that holds
        // exactly these values already: the zones of a cluster save what they
        // have just loaded, all in the same moment.
        let stored: Option<u64> =
            conn.exec_first("SELECT last_seen_ms FROM characters WHERE account_id = ?", (save.account_id,))?;
        match stored {
            Some(at) if at > save.saved_ms => return Ok(Saved::Newer),
            Some(at) if at == save.saved_ms => return Ok(Saved::Stored),
            _ => {}
        }
        let holder: Option<Option<u64>> =
            conn.exec_first("SELECT account_id FROM characters WHERE name_key = ?", (save.name.trim().to_lowercase(),))?;
        Ok(match holder {
            Some(account) if account != Some(save.account_id) => Saved::NameTaken(account),
            _ => Saved::Refused,
        })
    }

    /// Gives a character another name. Nothing happens to one that is not there, and when another character has the name.
    pub fn rename_character(&self, account_id: u64, name: &str) -> Result<()> {
        let mut conn = self.pool.get_conn()?;
        conn.exec_drop(
            "UPDATE IGNORE characters SET name = ?, name_key = ?, last_seen = CURRENT_TIMESTAMP WHERE account_id = ? AND BINARY name <> ?",
            (name, name.trim().to_lowercase(), account_id, name),
        )?;
        Ok(())
    }

    /// What the characters of these accounts are called here.
    pub fn character_names(&self, accounts: &[u64]) -> Result<HashMap<u64, String>> {
        let mut conn = self.pool.get_conn()?;
        let mut names = HashMap::with_capacity(accounts.len());
        for part in accounts.chunks(ROWS_PER_STATEMENT) {
            let marks = vec!["?"; part.len()].join(", ");
            let rows: Vec<(u64, String)> =
                conn.exec(format!("SELECT account_id, name FROM characters WHERE account_id IN ({marks})"), part.to_vec())?;
            names.extend(rows);
        }
        Ok(names)
    }

    /// Many characters in one transaction: one commit (one disk flush) for a
    /// thousand players instead of a thousand. The same guards as `save`, per
    /// row. All or nothing: after an error every row may be sent again.
    pub fn save_many(&self, saves: &[CharacterSave]) -> Result<()> {
        let mut conn = self.pool.get_conn()?;
        let mut transaction = conn.start_transaction(mysql::TxOpts::default())?;
        for part in saves.chunks(ROWS_PER_STATEMENT) {
            transaction.exec_drop(upsert_characters(part.len()), character_values(part))?;
        }
        transaction.commit()?;
        Ok(())
    }

    /// Test-only: remove a character row to exercise the upsert recovery path.
    #[cfg(test)]
    pub fn delete_character_for_test(&self, account_id: u64) {
        let Ok(mut conn) = self.pool.get_conn() else {
            return;
        };
        let _ = conn.exec_drop("DELETE FROM characters WHERE account_id = ?", (account_id,));
    }

    /// Every character, loaded once at startup. The game loop keeps them in
    /// memory so a slow database cannot stall a tick or a join.
    pub fn load_all_characters(&self) -> Result<Vec<CharacterRow>> {
        let mut conn = self.pool.get_conn()?;
        let rows: Vec<CharacterDbRow> = conn.exec(
            "SELECT id, name, xp, level, balance, character_hash, model,
                    position_x, position_y, position_z, health, armor, last_seen_ms, account_id
             FROM characters",
            (),
        )?;
        Ok(rows.into_iter().map(CharacterDbRow::into_row).collect())
    }

    /// The accounts that the owners of the account service have closed. None: this database is older than that service.
    pub fn suspended_accounts(&self) -> Result<Option<HashSet<u64>>> {
        let mut conn = self.pool.get_conn()?;
        match conn.query("SELECT id FROM accounts WHERE suspended_ms > 0") {
            Ok(rows) => Ok(Some(rows.into_iter().collect())),
            Err(mysql::Error::MySqlError(error)) if error.code == 1054 => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    /// Characters that some server wrote in the last `seconds`, by the clock of
    /// the database.
    pub fn load_recent_characters(&self, seconds: u64) -> Result<Vec<CharacterRow>> {
        let mut conn = self.pool.get_conn()?;
        let rows: Vec<CharacterDbRow> = conn.exec(
            "SELECT id, name, xp, level, balance, character_hash, model,
                    position_x, position_y, position_z, health, armor, last_seen_ms, account_id
             FROM characters WHERE last_seen >= NOW() - INTERVAL ? SECOND",
            (seconds,),
        )?;
        Ok(rows.into_iter().map(CharacterDbRow::into_row).collect())
    }

    /// The characters of these accounts, of those that have one.
    pub fn load_characters_of(&self, accounts: &[u64]) -> Result<Vec<CharacterRow>> {
        let mut conn = self.pool.get_conn()?;
        let mut rows = Vec::with_capacity(accounts.len());
        for part in accounts.chunks(ROWS_PER_STATEMENT) {
            let marks = vec!["?"; part.len()].join(", ");
            let found: Vec<CharacterDbRow> = conn.exec(
                format!(
                    "SELECT id, name, xp, level, balance, character_hash, model,
                            position_x, position_y, position_z, health, armor, last_seen_ms, account_id
                     FROM characters WHERE account_id IN ({marks})"
                ),
                part.to_vec(),
            )?;
            rows.extend(found.into_iter().map(CharacterDbRow::into_row));
        }
        Ok(rows)
    }

    /// Say which accounts came to this server and which left since the last
    /// call: (account, since when). With 60,000 players online, 0.10.8 wrote
    /// 60,000 rows every two seconds; this writes the few that changed.
    pub fn announce_changes(&self, shard: &str, came: &[(u64, u64)], left: &[u64], now_ms: u64) -> Result<()> {
        if came.is_empty() && left.is_empty() {
            return Ok(());
        }
        let mut conn = self.pool.get_conn()?;
        for part in came.chunks(500) {
            let marks = vec!["(?, ?, ?, ?)"; part.len()].join(", ");
            let mut values: Vec<mysql::Value> = Vec::with_capacity(part.len() * 4);
            for (account_id, since_ms) in part {
                values.push(shard.into());
                values.push((*account_id).into());
                values.push((*since_ms).into());
                values.push(now_ms.into());
            }
            conn.exec_drop(
                format!(
                    "INSERT INTO online_accounts (shard, account_id, since_ms, seen_ms)
                     VALUES {marks}
                     ON DUPLICATE KEY UPDATE since_ms = VALUES(since_ms), seen_ms = VALUES(seen_ms)"
                ),
                values,
            )?;
        }
        for part in left.chunks(500) {
            let marks = vec!["?"; part.len()].join(", ");
            let mut values: Vec<mysql::Value> = vec![shard.into()];
            values.extend(part.iter().map(|account| mysql::Value::from(*account)));
            conn.exec_drop(
                format!("DELETE FROM online_accounts WHERE shard = ? AND account_id IN ({marks})"),
                values,
            )?;
        }
        Ok(())
    }

    /// This server is still there, with everybody it announced. One statement
    /// for all its rows. Returns how many rows there were.
    pub fn renew_online(&self, shard: &str, now_ms: u64) -> Result<u64> {
        let mut conn = self.pool.get_conn()?;
        conn.exec_drop(
            "UPDATE online_accounts SET seen_ms = ? WHERE shard = ?",
            (now_ms, shard),
        )?;
        Ok(conn.affected_rows())
    }

    /// Start over: nobody is on this server. Rows of servers that died an hour
    /// ago go too.
    pub fn clear_online(&self, shard: &str, now_ms: u64) -> Result<()> {
        let mut conn = self.pool.get_conn()?;
        conn.exec_drop(
            "DELETE FROM online_accounts WHERE shard = ? OR seen_ms < ?",
            (shard, now_ms.saturating_sub(3_600_000)),
        )?;
        Ok(())
    }

    /// Accounts that other servers announced at or after `since_ms`:
    /// (account, shard, since when).
    pub fn online_elsewhere(&self, shard: &str, since_ms: u64) -> Result<Vec<(u64, String, u64)>> {
        let mut conn = self.pool.get_conn()?;
        Ok(conn.exec(
            "SELECT account_id, shard, since_ms FROM online_accounts
             WHERE shard <> ? AND seen_ms >= ?",
            (shard, since_ms),
        )?)
    }

    /// Unexpired sessions, loaded at startup into an in-memory cache and every
    /// two seconds after that. A join never queries the database.
    pub fn load_active_sessions(&self, now_ms: u64) -> Result<Vec<StoredSession>> {
        self.sessions_where("s.expires_at_ms > ?", (now_ms,))
    }

    /// Sessions issued, used or ended in the last `seconds`, by the clock of
    /// the database. An ended one has `expires_at_ms` 0.
    pub fn load_recent_sessions(&self, seconds: u64) -> Result<Vec<StoredSession>> {
        self.sessions_where("s.last_seen >= NOW() - INTERVAL ? SECOND", (seconds,))
    }

    /// Remove sessions that ended or expired and were not used for a day.
    pub fn purge_sessions(&self, now_ms: u64) -> Result<u64> {
        let mut conn = self.pool.get_conn()?;
        conn.exec_drop(
            "DELETE FROM sessions
             WHERE last_seen < NOW() - INTERVAL 1 DAY AND expires_at_ms < ? LIMIT 5000",
            (now_ms,),
        )?;
        Ok(conn.affected_rows())
    }

    fn sessions_where(&self, filter: &str, values: impl Into<mysql::Params>) -> Result<Vec<StoredSession>> {
        let mut conn = self.pool.get_conn()?;
        let rows: Vec<(String, u64, String, String, u64)> = conn.exec(
            format!(
                "SELECT s.token_hash, s.account_id, a.username, a.display_name, s.expires_at_ms
                 FROM sessions s JOIN accounts a ON a.id = s.account_id
                 WHERE {filter}"
            ),
            values,
        )?;
        Ok(rows
            .into_iter()
            .map(
                |(token_hash, account_id, username, display_name, expires_at_ms)| StoredSession {
                    token_hash,
                    account_id,
                    username,
                    display_name,
                    expires_at_ms,
                },
            )
            .collect())
    }

    // ---- Accounts and sessions (protocol 8) ----

    pub fn create_account(
        &self,
        username: &str,
        username_key: &str,
        display_name: &str,
        password_hash: &str,
    ) -> Result<AccountRecord> {
        let mut conn = self.pool.get_conn()?;
        conn.exec_drop(
            "INSERT INTO accounts (username, username_key, display_name, password_hash)
             VALUES (?, ?, ?, ?)",
            (username, username_key, display_name, password_hash),
        )?;
        Ok(AccountRecord {
            id: conn.last_insert_id(),
            username: username.to_string(),
            display_name: display_name.to_string(),
            password_hash: password_hash.to_string(),
        })
    }

    pub fn find_account(&self, username_key: &str) -> Result<Option<AccountRecord>> {
        let mut conn = self.pool.get_conn()?;
        let row: Option<(u64, String, String, String)> = conn.exec_first(
            "SELECT id, username, display_name, password_hash
             FROM accounts WHERE username_key = ?",
            (username_key,),
        )?;
        Ok(row.map(
            |(id, username, display_name, password_hash)| AccountRecord {
                id,
                username,
                display_name,
                password_hash,
            },
        ))
    }

    /// Accounts whose username, display name or character starts with (or
    /// contains) `query`, the ones seen last first.
    pub fn find_people(&self, query: &str, limit: usize) -> Result<Vec<Person>> {
        let plain = query.replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_");
        self.people(
            "WHERE a.username LIKE ? OR a.display_name LIKE ? OR c.name LIKE ?",
            vec![format!("%{plain}%").into(), format!("%{plain}%").into(), format!("%{plain}%").into()],
            limit,
        )
    }

    /// One account by its id, or by its username.
    pub fn person(&self, account_id: u64, username: &str) -> Result<Option<Person>> {
        let found = if account_id != 0 {
            self.people("WHERE a.id = ?", vec![account_id.into()], 1)?
        } else {
            self.people("WHERE a.username_key = ?", vec![username.trim().to_lowercase().into()], 1)?
        };
        Ok(found.into_iter().next())
    }

    fn people(&self, filter: &str, params: Vec<mysql::Value>, limit: usize) -> Result<Vec<Person>> {
        let mut conn = self.pool.get_conn()?;
        type Row = (u64, String, String, Option<String>, Option<u16>, Option<u64>);
        let rows: Vec<Row> = conn.exec(
            format!(
                "SELECT a.id, a.username, a.display_name, c.name, c.level,
                        CAST(UNIX_TIMESTAMP(COALESCE(c.last_seen, a.last_login, a.created_at)) AS UNSIGNED)
                 FROM accounts a LEFT JOIN characters c ON c.account_id = a.id
                 {filter}
                 ORDER BY COALESCE(c.last_seen, a.last_login, a.created_at) DESC
                 LIMIT {limit}"
            ),
            params,
        )?;
        Ok(rows
            .into_iter()
            .map(|(account_id, username, display_name, character, level, seen)| Person {
                account_id,
                username,
                display_name,
                character: character.unwrap_or_default(),
                level: level.unwrap_or(0),
                last_seen_ms: seen.unwrap_or(0) * 1_000,
            })
            .collect())
    }

    pub fn touch_account_login(&self, account_id: u64) -> Result<()> {
        let mut conn = self.pool.get_conn()?;
        conn.exec_drop(
            "UPDATE accounts SET last_login = CURRENT_TIMESTAMP WHERE id = ?",
            (account_id,),
        )?;
        Ok(())
    }

    pub fn create_session(
        &self,
        token_hash: &str,
        account_id: u64,
        expires_at_ms: u64,
    ) -> Result<()> {
        let mut conn = self.pool.get_conn()?;
        conn.exec_drop(
            "INSERT INTO sessions (token_hash, account_id, expires_at_ms) VALUES (?, ?, ?)",
            (token_hash, account_id, expires_at_ms),
        )?;
        Ok(())
    }

    pub fn resolve_session(&self, token_hash: &str, now_ms: u64) -> Result<Option<SessionAccount>> {
        let mut conn = self.pool.get_conn()?;
        let row: Option<(u64, String, String)> = conn.exec_first(
            "SELECT a.id, a.username, a.display_name
             FROM sessions s JOIN accounts a ON a.id = s.account_id
             WHERE s.token_hash = ? AND s.expires_at_ms > ?",
            (token_hash, now_ms),
        )?;
        if let Some((account_id, ref username, ref display_name)) = row {
            let _ = conn.exec_drop(
                "UPDATE sessions SET last_seen = CURRENT_TIMESTAMP WHERE token_hash = ?",
                (token_hash,),
            );
            return Ok(Some(SessionAccount {
                account_id,
                username: username.clone(),
                display_name: display_name.clone(),
            }));
        }
        Ok(None)
    }

    /// Extend a live session without rotating its token. The launcher and the
    /// companion share one token, so a rotation would sign the other out.
    pub fn extend_session(&self, token_hash: &str, expires_at_ms: u64) -> Result<()> {
        let mut conn = self.pool.get_conn()?;
        conn.exec_drop(
            "UPDATE sessions SET expires_at_ms = ?, last_seen = CURRENT_TIMESTAMP
             WHERE token_hash = ? AND expires_at_ms > 0",
            (expires_at_ms, token_hash),
        )?;
        Ok(())
    }

    /// Replace an old token with a new one for the same account. The old one
    /// ends, so a stolen old token stops working after a refresh.
    pub fn rotate_session(
        &self,
        old_hash: &str,
        new_hash: &str,
        account_id: u64,
        expires_at_ms: u64,
    ) -> Result<bool> {
        let mut conn = self.pool.get_conn()?;
        // The row stays for a day, marked as ended (expires_at_ms 0), so the
        // other servers read that it ended with the next round of recent rows.
        conn.exec_drop(
            "UPDATE sessions SET expires_at_ms = 0, last_seen = CURRENT_TIMESTAMP
             WHERE token_hash = ? AND expires_at_ms > 0",
            (old_hash,),
        )?;
        // Two concurrent refreshes both resolve the old token. Only the one
        // that actually ended it may mint a replacement.
        if conn.affected_rows() == 0 {
            return Ok(false);
        }
        conn.exec_drop(
            "INSERT INTO sessions (token_hash, account_id, expires_at_ms) VALUES (?, ?, ?)",
            (new_hash, account_id, expires_at_ms),
        )?;
        Ok(true)
    }

    /// One character per account. The name is ignored when a character exists,
    /// so a client cannot choose a different character by changing its name.
    #[cfg(test)]
    pub fn load_character_for_account(&self, account_id: u64) -> Result<Option<CharacterRow>> {
        let mut conn = self.pool.get_conn()?;
        let row: Option<CharacterDbRow> = conn.exec_first(
            "SELECT id, name, xp, level, balance, character_hash, model,
                    position_x, position_y, position_z, health, armor, last_seen_ms, account_id
             FROM characters WHERE account_id = ? LIMIT 1",
            (account_id,),
        )?;
        Ok(row.map(CharacterDbRow::into_row))
    }

    /// The account that owns a name, if any. Used to reject a second account
    /// that asks for the same character name.
    #[cfg(test)]
    pub fn character_owner(&self, name_key: &str) -> Result<Option<u64>> {
        let mut conn = self.pool.get_conn()?;
        let row: Option<Option<u64>> = conn.exec_first(
            "SELECT account_id FROM characters WHERE name_key = ?",
            (name_key,),
        )?;
        Ok(row.flatten())
    }

    #[cfg(test)]
    pub fn create_character_for_account(
        &self,
        account_id: u64,
        name: &str,
        name_key: &str,
        seed_xp: u32,
        seed_level: u16,
        seed_balance: i64,
        seed_last_seen_ms: u64,
    ) -> Result<CharacterRow> {
        let mut conn = self.pool.get_conn()?;
        conn.exec_drop(
            "INSERT INTO characters
                (name, name_key, account_id, xp, level, balance, last_seen_ms)
             VALUES (?, ?, ?, ?, ?, ?, ?)",
            (
                name,
                name_key,
                account_id,
                seed_xp,
                seed_level,
                seed_balance,
                seed_last_seen_ms,
            ),
        )?;
        let row: Option<CharacterDbRow> = conn.exec_first(
            "SELECT id, name, xp, level, balance, character_hash, model,
                    position_x, position_y, position_z, health, armor, last_seen_ms, account_id
             FROM characters WHERE account_id = ? LIMIT 1",
            (account_id,),
        )?;
        row.map(CharacterDbRow::into_row)
            .ok_or_else(|| anyhow::anyhow!("character row vanished after insert"))
    }

    /// Attach an unowned pre-protocol-8 character to an account. Used by the
    /// one-time migration for characters created before accounts existed.
    #[allow(dead_code)]
    pub fn bind_character_to_account(&self, account_id: u64, name_key: &str) -> Result<bool> {
        let mut conn = self.pool.get_conn()?;
        conn.exec_drop(
            "UPDATE characters SET account_id = ? WHERE name_key = ? AND account_id IS NULL",
            (account_id, name_key),
        )?;
        Ok(conn.affected_rows() > 0)
    }

    /// Test cleanup for one account: sessions, characters and the account.
    #[cfg(test)]
    pub fn delete_account_for_test(&self, username_key: &str) {
        let Ok(mut conn) = self.pool.get_conn() else {
            return;
        };
        let id: Option<u64> = conn
            .exec_first(
                "SELECT id FROM accounts WHERE username_key = ?",
                (username_key,),
            )
            .ok()
            .flatten();
        if let Some(id) = id {
            let _ = conn.exec_drop("DELETE FROM sessions WHERE account_id = ?", (id,));
            let _ = conn.exec_drop("DELETE FROM characters WHERE account_id = ?", (id,));
            let _ = conn.exec_drop("DELETE FROM accounts WHERE id = ?", (id,));
        }
    }
}

#[cfg(test)]
fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

/// Hide the password in `mysql://user:secret@host/db` before logging it.
fn redact_url(url: &str) -> String {
    let Some(scheme) = url.find("://") else {
        return "database".to_string();
    };
    let rest = &url[scheme + 3..];
    let Some(at) = rest.find('@') else {
        return url.to_string();
    };
    let user = rest[..at].split(':').next().unwrap_or("");
    format!("{}://{}:***@{}", &url[..scheme], user, &rest[at + 1..])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn database_url_is_redacted_for_logs() {
        let redacted = redact_url("mysql://praetor:sup3r-secret@127.0.0.1:3306/praetor");
        assert_eq!(redacted, "mysql://praetor:***@127.0.0.1:3306/praetor");
        assert!(!redacted.contains("sup3r-secret"));
        assert_eq!(redact_url("not a url"), "database");
    }

    /// Real MariaDB round trip. Skipped unless a test database URL is set:
    /// `PRAETOR_TEST_DATABASE_URL=mysql://user:pass@127.0.0.1:3306/praetor_test`.
    #[test]
    fn roundtrip_with_test_database() {
        let Ok(url) = std::env::var("PRAETOR_TEST_DATABASE_URL") else {
            return;
        };
        let database = Database::connect(&url).expect("connect test database");
        let stamp = now_ms() % 100_000_000;
        let name = format!("DbT{stamp}");
        let key = name.to_lowercase();
        let username = format!("dbu{stamp}");
        let user_key = username.to_lowercase();
        let account = database
            .create_account(&username, &user_key, "Db Test", "not-a-real-hash")
            .expect("create test account");
        let created = database
            .create_character_for_account(account.id, &name, &key, 11, 2, 33, 1_000)
            .expect("create test character");
        assert_eq!(created.xp, 11);
        assert_eq!(created.balance, 33);
        assert_eq!(created.account_id, Some(account.id));

        let saved = database
            .save(&CharacterSave {
                account_id: account.id,
                name: name.clone(),
                xp: 4321,
                level: 7,
                balance: 99,
                character_hash: 12,
                model: 34,
                position: Vec3::new(1.0, 2.0, 3.0),
                health: 88.0,
                armor: 12.0,
                saved_ms: now_ms(),
                named: false,
            })
            .expect("save test character");
        assert_eq!(saved, Saved::Stored);

        let rows = database.load_all_characters().expect("load characters");
        let reloaded = rows
            .iter()
            .find(|row| row.account_id == Some(account.id))
            .expect("reload test character");
        assert_eq!(reloaded.xp, 4321);
        assert_eq!(reloaded.level, 7);
        assert_eq!(reloaded.balance, 99);
        assert_eq!(reloaded.character_hash, 12);
        assert_eq!(reloaded.model, 34);
        assert!((reloaded.position.x - 1.0).abs() < 0.01);
        assert!((reloaded.armor - 12.0).abs() < 0.01);

        // A missing row is recreated by the next save from memory.
        database.delete_character_for_test(account.id);
        let recreated = database
            .save(&CharacterSave {
                account_id: account.id,
                name: name.clone(),
                xp: 77,
                level: 4,
                balance: 123,
                character_hash: 3,
                model: 5,
                position: Vec3::new(4.0, 5.0, 6.0),
                health: 70.0,
                armor: 30.0,
                saved_ms: now_ms(),
                named: false,
            })
            .expect("recreate test character");
        assert_eq!(recreated, Saved::Stored);
        let rows = database.load_all_characters().expect("load characters");
        let recreated = rows
            .iter()
            .find(|row| row.account_id == Some(account.id))
            .expect("recreated test character");
        assert_eq!(recreated.xp, 77);
        assert_eq!(recreated.balance, 123);

        let token = format!("{:064x}", stamp);
        database
            .create_session(&token, account.id, now_ms() + 60_000)
            .expect("create test session");
        let sessions = database
            .load_active_sessions(now_ms())
            .expect("load sessions");
        assert!(sessions
            .iter()
            .any(|session| session.account_id == account.id));

        database.delete_account_for_test(&user_key);
    }

    /// Two servers on one database: the newest save wins, whoever writes it.
    #[test]
    fn newest_save_wins_and_online_accounts_are_per_shard() {
        let Ok(url) = std::env::var("PRAETOR_TEST_DATABASE_URL") else {
            return;
        };
        let database = Database::connect(&url).expect("connect test database");
        let stamp = now_ms() % 100_000_000 + 1;
        let name = format!("Shd{stamp}");
        let username = format!("shu{stamp}");
        let account = database
            .create_account(&username, &username, "Shard Test", "not-a-real-hash")
            .expect("create test account");
        let mut save = CharacterSave {
            account_id: account.id,
            name: name.clone(),
            xp: 10,
            level: 1,
            balance: 500,
            character_hash: 1,
            model: 1,
            position: Vec3::new(0.0, 0.0, 0.0),
            health: 100.0,
            armor: 0.0,
            saved_ms: 2_000,
            named: false,
        };
        assert_eq!(database.save(&save).expect("first save"), Saved::Stored);
        // The zones of a cluster load a character together and save it together: the same values once more are no loss.
        assert_eq!(database.save(&save).expect("the same once more"), Saved::Stored);
        save.balance = 900;
        save.saved_ms = 1_000;
        assert_eq!(database.save(&save).expect("a late save of older values"), Saved::Newer);
        let row = |database: &Database| {
            database
                .load_character_for_account(account.id)
                .expect("load")
                .expect("row")
        };
        assert_eq!((row(&database).balance, row(&database).last_seen_ms), (500, 2_000));
        save.balance = 700;
        save.saved_ms = 3_000;
        assert_eq!(database.save(&save).expect("a newer save"), Saved::Stored);
        let mut thief = save.clone();
        thief.account_id = account.id + 500_000;
        thief.saved_ms = 9_000;
        assert_eq!(database.save(&thief).expect("the name of another account"), Saved::NameTaken(Some(account.id)));
        assert_eq!((row(&database).balance, row(&database).last_seen_ms), (700, 3_000));
        // Read by the time of writing, not by the age of the values.
        assert!(database
            .load_recent_characters(5)
            .expect("recent")
            .iter()
            .any(|row| row.account_id == Some(account.id) && row.balance == 700));

        let (a, b) = (format!("a{stamp}"), format!("b{stamp}"));
        let many: Vec<(u64, u64)> = (0..1_200).map(|n| (1_000_000_000 + n, 5)).collect();
        database.announce_changes(&a, &many, &[], 10_000).expect("announce");
        database
            .announce_changes(&b, &[(account.id, 7)], &[], 10_001)
            .expect("announce");
        let seen = |shard: &str, since| {
            database
                .online_elsewhere(shard, since)
                .expect("elsewhere")
                .into_iter()
                .filter(|(_, shard, _)| *shard == a || *shard == b)
                .collect::<Vec<_>>()
        };
        assert_eq!(seen(&b, 10_000).len(), 1_200);
        assert_eq!(seen(&a, 10_000), vec![(account.id, b.clone(), 7)]);
        assert!(seen(&a, 10_002).is_empty());
        assert_eq!(database.renew_online(&a, 11_000).expect("renew"), 1_200);
        assert_eq!(seen(&b, 11_000).len(), 1_200);
        let left: Vec<u64> = many[1..].iter().map(|(account, _)| *account).collect();
        database.announce_changes(&a, &[], &left, 12_000).expect("announce");
        assert_eq!(seen(&b, 0).len(), 1);
        database.clear_online(&a, 13_000).expect("clear");
        database.clear_online(&b, 13_000).expect("clear");
        assert!(seen("x", 0).is_empty());
        database.delete_account_for_test(&username);
    }

    /// A thousand characters in one transaction, with the guards of a single
    /// save: older values and another account's name change nothing.
    #[test]
    fn many_characters_in_one_transaction() {
        let Ok(url) = std::env::var("PRAETOR_TEST_DATABASE_URL") else {
            return;
        };
        let database = Database::connect(&url).expect("connect test database");
        let stamp = now_ms() % 100_000_000;
        let first = 2_000_000_000 + stamp * 1_000;
        let mut saves: Vec<CharacterSave> = (0..600)
            .map(|n| CharacterSave {
                account_id: first + n,
                name: format!("M{stamp}x{n}"),
                xp: n as u32,
                level: 1,
                balance: n as i64,
                character_hash: 1,
                model: 2,
                position: Vec3::new(1.0, 2.0, 3.0),
                health: 100.0,
                armor: 0.0,
                saved_ms: 5_000,
                named: false,
            })
            .collect();
        database.save_many(&saves).expect("a new batch");
        for save in &mut saves {
            save.balance += 1_000;
            save.saved_ms = 6_000;
        }
        saves[3].saved_ms = 4_000;
        saves[4].account_id = first + 100_000;
        database.save_many(&saves).expect("a second batch");
        let balance = |n: u64| {
            database
                .load_character_for_account(first + n)
                .expect("load")
                .map(|row| row.balance)
        };
        assert_eq!(balance(599), Some(1_599));
        assert_eq!(balance(3), Some(3), "older values must not win");
        assert_eq!(balance(4), Some(4), "the name belongs to another account");
        assert_eq!(balance(100_000), None);
        for save in &saves {
            database.delete_character_for_test(save.account_id);
        }
        database.delete_character_for_test(first + 4);
    }
}
