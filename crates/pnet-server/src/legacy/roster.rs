//! Who may run the server: the owners (`--owners`, set by the operator), and
//! the admins they add on the website, whether those play right now or not.
//!
//! The list is part of the moderation file (`NamePolicy::admins`), so the
//! zones of a cluster get it with the bans, and it outlives a restart. An
//! admin is an account: a player name alone could be taken by somebody else.
//! Only a server without accounts goes by name.
//!
//! Rank decides who changes whom. An owner changes everybody. A super admin
//! changes admins and moderators, gives only rights he has himself, and never
//! changes his own. Nobody else changes anybody.

use std::collections::BTreeMap;
use std::path::Path;

use serde_json::{json, Value};
use tiny_http::Method;

use crate::admin::{audit_entries, Realm};
use crate::auth::Identity;
use crate::database::Database;
use crate::extensions::rights;
use crate::state::{now_ms, AdminEntry, AdminRole, Core};

pub const RANK_OWNER: u8 = 4;
const MAX_ADMINS: usize = 500;
const MAX_NOTE: usize = 200;
/// The newest lines of the audit log that count for "what he did last".
const AUDIT_LINES: usize = 4_000;

/// Every right with what the Owners page says about it.
const RIGHTS: [(u16, &str, &str, &str); 11] = [
    (rights::PLAYERS, "players", "Kick and ban", "Disconnect players, and keep a name from joining again."),
    (rights::JOINS, "joins", "Who may join", "Allowlist mode, allowed names and blocked names."),
    (rights::MONEY, "money", "Money", "Give money to players and take it away."),
    (rights::VEHICLES, "vehicles", "Vehicles", "Spawn and remove vehicles on the server."),
    (rights::WORLD, "world", "World", "Time and weather, and which maps stand in the city."),
    (rights::RESOURCES, "resources", "Resources", "Start, stop and restart the server's scripts."),
    (rights::TOOLS, "tools", "F4 menu in the game", "The admin menu in the game, with Eagle Eye's tools: fly, teleport, spawn."),
    (rights::CONSOLE, "console", "Owners page", "Sign in here with their own account. They see what their rights allow."),
    (rights::LOGS, "logs", "Logs", "Read the server log and what admins did."),
    (rights::POWER, "power", "Restart and stop", "Restart, stop and start the server. Everybody online is disconnected."),
    (rights::ADMINS, "admins", "Manage admins", "Add, change and remove admins and moderators. Super admins only."),
];

const MODERATOR: u16 = rights::PLAYERS | rights::JOINS | rights::CONSOLE;
const ADMIN: u16 = (rights::IN_GAME & !rights::POWER) | rights::CONSOLE | rights::LOGS;

fn rank_of(role: AdminRole) -> u8 {
    match role {
        AdminRole::Moderator => 1,
        AdminRole::Admin => 2,
        AdminRole::Super => 3,
    }
}

fn role_name(role: AdminRole) -> &'static str {
    match role {
        AdminRole::Moderator => "moderator",
        AdminRole::Admin => "admin",
        AdminRole::Super => "super",
    }
}

fn names_of(bits: u16) -> Vec<&'static str> {
    RIGHTS.iter().filter(|right| bits & right.0 != 0).map(|right| right.1).collect()
}

fn bits_of(value: &Value) -> Result<u16, String> {
    let mut bits = 0;
    for name in value.as_array().ok_or("rights must be a list of names")? {
        let name = name.as_str().unwrap_or("");
        bits |= RIGHTS
            .iter()
            .find(|right| right.1 == name)
            .ok_or_else(|| format!("there is no right {name:?}"))?
            .0;
    }
    Ok(bits)
}

/// Who is asking, and what he may do.
#[derive(Clone, Debug)]
pub struct Access {
    /// For the audit log.
    pub actor: String,
    pub account_id: u64,
    pub role: &'static str,
    pub rank: u8,
    pub rights: u16,
}

impl Access {
    /// The operator's own token: tools on the machine, pnet-mcp.
    pub fn server() -> Self {
        Self {
            actor: "admin".into(),
            account_id: 0,
            role: "owner",
            rank: RANK_OWNER,
            rights: rights::ALL,
        }
    }

    pub fn owner(identity: &Identity) -> Self {
        Self {
            actor: format!("owner {}", identity.username),
            account_id: identity.account_id,
            ..Self::server()
        }
    }

    /// An admin with the right to use the Owners page.
    pub fn admin(identity: &Identity, admins: &BTreeMap<String, AdminEntry>) -> Option<Self> {
        let entry = admins.get(&AdminEntry::key(identity.account_id, ""))?;
        let bits = entry.rights_at(now_ms());
        (bits & rights::CONSOLE != 0).then(|| Self {
            actor: format!("{} {}", role_name(entry.role), identity.username),
            account_id: identity.account_id,
            role: role_name(entry.role),
            rank: rank_of(entry.role),
            rights: bits,
        })
    }

    pub fn describe(&self) -> Value {
        json!({ "role": self.role, "rank": self.rank, "rights": names_of(self.rights) })
    }

    /// Whether this request is allowed; if not, the right that is missing.
    pub fn check(&self, method: &Method, path: &str) -> Result<(), &'static str> {
        let needed = needed(method, path);
        if self.rights & needed == needed {
            return Ok(());
        }
        Err(RIGHTS.iter().find(|right| needed & right.0 != 0).map_or("this", |right| right.2))
    }
}

/// The right a route of the admin API needs. Reading what the page shows needs
/// only the page; everything that is not named here is the owners' alone.
fn needed(method: &Method, path: &str) -> u16 {
    let part = path.strip_prefix("/v1/").unwrap_or("").split('/').next().unwrap_or("");
    if *method == Method::Get {
        return match part {
            "health" | "status" | "joins" | "players" | "characters" | "vehicles" | "resources" | "world" => rights::CONSOLE,
            "audit" | "logs" => rights::LOGS,
            "admins" | "people" => rights::ADMINS,
            _ => rights::ALL,
        };
    }
    match part {
        "players" if path.ends_with("/grant") => rights::MONEY,
        "players" => rights::PLAYERS,
        "joins" => rights::JOINS,
        "announce" => rights::PLAYERS,
        "economy" => rights::MONEY,
        "world" => rights::WORLD,
        "vehicles" => rights::VEHICLES,
        "resources" => rights::RESOURCES,
        "server" => rights::POWER,
        "admins" => rights::ADMINS,
        _ => rights::ALL,
    }
}

type Answer = (u16, Value);

fn refuse(status: u16, error: impl Into<String>) -> Answer {
    (status, json!({ "ok": false, "error": error.into() }))
}

fn text(value: &Value, field: &str, limit: usize) -> String {
    value
        .get(field)
        .and_then(Value::as_str)
        .unwrap_or("")
        .chars()
        .filter(|c| !c.is_control())
        .take(limit)
        .collect::<String>()
        .trim()
        .to_string()
}

/// `GET /v1/admins`: the whole list with who is online and what each did last.
pub fn list(realm: &dyn Realm, access: &Access, owners: &[String], audit_log: &Path) -> Answer {
    let (admins, fixed) = realm.admins();
    let now = now_ms();
    let online = realm.players().unwrap_or_default();
    let audit = audit_entries(audit_log, AUDIT_LINES);
    let history = |names: [&str; 2]| {
        let mut count = 0;
        let mut last = Value::Null;
        for entry in &audit {
            let by = entry["reason"].as_str().and_then(|reason| Some(&reason[reason.rfind('[')? + 1..reason.rfind(']')?]));
            let Some(by) = by else {
                continue;
            };
            let who = by.strip_prefix("in the game: ").or_else(|| by.split_once(' ').map(|(_, who)| who)).unwrap_or(by);
            if names.iter().any(|name| !name.is_empty() && name.eq_ignore_ascii_case(who)) {
                count += 1;
                last = json!({ "action": entry["action"], "target": entry["target"], "at": entry["timestamp_ms"] });
            }
        }
        (count, last)
    };
    let rows: Vec<Value> = admins
        .iter()
        .map(|(key, entry)| {
            let player = online.iter().find(|player| is_player(entry, player.account_id, &player.name));
            let (actions, last) = history([&entry.username, &entry.name]);
            json!({
                "key": key,
                "account_id": entry.account_id,
                "username": entry.username,
                "name": entry.name,
                "role": role_name(entry.role),
                "rights": names_of(entry.rights),
                "active": entry.active(now),
                "suspended": entry.suspended,
                "until_ms": entry.until_ms,
                "note": entry.note,
                "added_by": entry.added_by,
                "added_ms": entry.added_ms,
                "changed_by": entry.changed_by,
                "changed_ms": entry.changed_ms,
                "online": player.is_some(),
                "player_id": player.map(|player| player.id),
                "actions": actions,
                "last_action": last,
                "can_change": may_change(access, entry).is_ok(),
            })
        })
        .collect();
    let fixed: Vec<Value> = fixed
        .iter()
        .filter(|name| !admins.values().any(|entry| Core::normalized_name(&entry.name) == **name))
        .map(|name| {
            let online = online.iter().any(|player| Core::normalized_name(&player.name) == *name);
            json!({ "name": name, "online": online, "rights": names_of(rights::IN_GAME) })
        })
        .collect();
    let all: Vec<Value> = RIGHTS
        .iter()
        .map(|(bit, name, label, about)| json!({ "name": name, "label": label, "about": about, "yours": access.rights & bit != 0 }))
        .collect();
    (
        200,
        json!({
            "ok": true,
            "admins": rows,
            "owners": owners,
            "fixed": fixed,
            "rights": all,
            "roles": {
                "moderator": names_of(MODERATOR),
                "admin": names_of(ADMIN),
                "super": names_of(rights::ALL),
            },
            "you": access.describe(),
            "now_ms": now,
        }),
    )
}

fn is_player(entry: &AdminEntry, account_id: u64, name: &str) -> bool {
    if entry.account_id != 0 {
        entry.account_id == account_id
    } else {
        Core::normalized_name(&entry.name) == Core::normalized_name(name)
    }
}

/// `GET /v1/people?q=`: accounts and characters by name, online or not. An
/// empty question gives the people who were here last.
pub fn people(realm: &dyn Realm, database: Option<&Database>, owners: &[String], url: &str) -> Answer {
    let query = url
        .split_once("q=")
        .map(|(_, rest)| decode(rest.split('&').next().unwrap_or("")))
        .unwrap_or_default();
    let query: String = query.chars().filter(|c| !c.is_control()).take(48).collect();
    let query = query.trim();
    let (admins, _) = realm.admins();
    let online = realm.players().unwrap_or_default();
    let people: Vec<Value> = if let Some(database) = database {
        match database.find_people(query, 20) {
            Ok(rows) => rows
                .into_iter()
                .map(|person| {
                    let player = online.iter().find(|player| player.account_id == person.account_id);
                    json!({
                        "account_id": person.account_id,
                        "username": person.username,
                        "display_name": person.display_name,
                        "name": person.character,
                        "level": person.level,
                        "last_seen_ms": person.last_seen_ms,
                        "online": player.is_some(),
                        "admin": admins.contains_key(&AdminEntry::key(person.account_id, "")),
                        "owner": is_owner(owners, &person.username),
                    })
                })
                .collect(),
            Err(error) => return refuse(503, format!("the accounts could not be searched: {error}")),
        }
    } else {
        let wanted = Core::normalized_name(query);
        online
            .iter()
            .filter(|player| wanted.is_empty() || Core::normalized_name(&player.name).contains(&wanted))
            .take(20)
            .map(|player| {
                json!({
                    "account_id": 0,
                    "username": "",
                    "display_name": "",
                    "name": player.name,
                    "level": player.level,
                    "last_seen_ms": now_ms(),
                    "online": true,
                    "admin": admins.contains_key(&AdminEntry::key(0, &player.name)),
                })
            })
            .collect()
    };
    (200, json!({ "ok": true, "people": people, "accounts": database.is_some() }))
}

/// Whether an account belongs to an owner (`--owners`).
pub fn is_owner(owners: &[String], username: &str) -> bool {
    !username.is_empty() && owners.iter().any(|owner| owner.trim().eq_ignore_ascii_case(username))
}

/// The day a time falls on (UTC), as 2027-01-21.
fn day(ms: u64) -> String {
    // Days to a date in the Gregorian calendar, with years that begin in March.
    let days = ms / 86_400_000 + 719_468;
    let era = days / 146_097;
    let of_era = days % 146_097;
    let year = (of_era - of_era / 1_460 + of_era / 36_524 - of_era / 146_096) / 365;
    let of_year = of_era - (365 * year + year / 4 - year / 100);
    let month = (5 * of_year + 2) / 153;
    let date = of_year - (153 * month + 2) / 5 + 1;
    let (month, next) = if month < 10 { (month + 3, 0) } else { (month - 9, 1) };
    format!("{:04}-{month:02}-{date:02}", era * 400 + year + next)
}

fn may_change(access: &Access, entry: &AdminEntry) -> Result<(), String> {
    if access.rank >= RANK_OWNER {
        return Ok(());
    }
    if access.account_id != 0 && access.account_id == entry.account_id {
        return Err("your own rights are changed by an owner".into());
    }
    if rank_of(entry.role) >= access.rank {
        return Err("only an owner can change a super admin".into());
    }
    Ok(())
}

/// `POST /v1/admins/save`: add an admin, or change one. Returns what goes into
/// the audit log: who, and what he has now.
pub fn save(
    realm: &dyn Realm,
    access: &Access,
    database: Option<&Database>,
    owners: &[String],
    value: &Value,
) -> Result<(String, String, Value), Answer> {
    let (admins, _) = realm.admins();
    let key = text(value, "key", 80);
    let known = admins.get(&key).cloned();
    if !key.is_empty() && known.is_none() {
        return Err(refuse(404, "that admin is not in the list any more"));
    }
    let new = known.is_none();
    let mut entry = match known {
        Some(entry) => entry,
        None => {
            if admins.len() >= MAX_ADMINS {
                return Err(refuse(409, format!("the list is full ({MAX_ADMINS})")));
            }
            who(realm, database, value)?
        }
    };
    let key = AdminEntry::key(entry.account_id, &entry.name);
    if new && admins.contains_key(&key) {
        return Err(refuse(409, "this person is in the list already"));
    }
    if new && is_owner(owners, &entry.username) {
        return Err(refuse(409, "this person is an owner, who has every right already"));
    }
    if !new || access.rank < RANK_OWNER {
        may_change(access, &entry).map_err(|error| refuse(403, error))?;
    }
    let before = entry.clone();
    if let Some(role) = value.get("role") {
        entry.role = match role.as_str() {
            Some("moderator") => AdminRole::Moderator,
            Some("admin") => AdminRole::Admin,
            Some("super") => AdminRole::Super,
            _ => return Err(refuse(400, "role must be moderator, admin or super")),
        };
        entry.rights = match entry.role {
            AdminRole::Moderator => MODERATOR,
            AdminRole::Admin => ADMIN,
            AdminRole::Super => rights::ALL,
        };
    } else if new {
        entry.rights = MODERATOR;
    }
    if rank_of(entry.role) >= access.rank {
        return Err(refuse(403, "only an owner can make somebody a super admin"));
    }
    if let Some(wanted) = value.get("rights") {
        entry.rights = bits_of(wanted).map_err(|error| refuse(400, error))?;
    }
    // Managing admins is what makes a super admin, and he needs the page for it.
    if entry.role == AdminRole::Super {
        entry.rights |= rights::ADMINS | rights::CONSOLE;
    } else {
        entry.rights &= !rights::ADMINS;
    }
    let given = entry.rights & !before.rights;
    if given & !access.rights != 0 {
        let missing = names_of(given & !access.rights).join(", ");
        return Err(refuse(403, format!("you can only give rights you have yourself (missing: {missing})")));
    }
    if entry.rights == 0 {
        return Err(refuse(400, "choose at least one right, or remove the admin"));
    }
    if value.get("note").is_some() {
        entry.note = text(value, "note", MAX_NOTE);
    }
    if let Some(until) = value.get("until_ms") {
        entry.until_ms = until.as_u64().ok_or_else(|| refuse(400, "until_ms must be a time in milliseconds, or 0"))?;
        if entry.until_ms != 0 && entry.until_ms != before.until_ms && entry.until_ms <= now_ms() {
            return Err(refuse(400, "the end must be in the future"));
        }
    }
    if let Some(suspended) = value.get("suspended").and_then(Value::as_bool) {
        entry.suspended = suspended;
    }
    let by = access.actor.clone();
    if new {
        entry.added_by = by.clone();
        entry.added_ms = now_ms();
    }
    entry.changed_by = by;
    entry.changed_ms = now_ms();
    if !realm.change_admins(&mut |admins| {
        admins.insert(key.clone(), entry.clone());
    }) {
        return Err(refuse(503, "the server is stopped"));
    }
    tell(realm, &entry);
    let who = if entry.name.is_empty() { entry.username.clone() } else { entry.name.clone() };
    let mut what = format!("{}: {}", role_name(entry.role), names_of(entry.rights).join(", "));
    if entry.suspended {
        what.push_str("; suspended");
    }
    if entry.until_ms != 0 {
        what.push_str(&format!("; until {}", day(entry.until_ms)));
    }
    Ok((who, what, json!({ "ok": true, "key": key, "new": new })))
}

/// The person a new entry is about. With accounts it has to be an account.
fn who(realm: &dyn Realm, database: Option<&Database>, value: &Value) -> Result<AdminEntry, Answer> {
    if let Some(database) = database {
        let id = value.get("account_id").and_then(Value::as_u64).unwrap_or(0);
        let username = text(value, "username", 32);
        let person = database
            .person(id, &username)
            .map_err(|error| refuse(503, format!("the accounts could not be read: {error}")))?
            .ok_or_else(|| refuse(404, "there is no such account; the person has to create one first (launcher or companion page)"))?;
        return Ok(AdminEntry {
            account_id: person.account_id,
            username: person.username,
            name: if person.character.is_empty() { person.display_name } else { person.character },
            ..AdminEntry::default()
        });
    }
    let name = Core::clean_name(&text(value, "name", 64)).ok_or_else(|| refuse(400, "write the player's name"))?;
    // As the player writes it, when he is here.
    let name = realm
        .players()
        .unwrap_or_default()
        .into_iter()
        .map(|player| player.name)
        .find(|online| Core::normalized_name(online) == Core::normalized_name(&name))
        .unwrap_or(name);
    Ok(AdminEntry { name, ..AdminEntry::default() })
}

/// `POST /v1/admins/remove`.
pub fn remove(realm: &dyn Realm, access: &Access, value: &Value) -> Result<(String, Value), Answer> {
    let key = text(value, "key", 80);
    let (admins, _) = realm.admins();
    let entry = admins.get(&key).cloned().ok_or_else(|| refuse(404, "that admin is not in the list any more"))?;
    may_change(access, &entry).map_err(|error| refuse(403, error))?;
    if !realm.change_admins(&mut |admins| {
        admins.remove(&key);
    }) {
        return Err(refuse(503, "the server is stopped"));
    }
    tell(realm, &entry);
    let who = if entry.name.is_empty() { entry.username } else { entry.name };
    Ok((who, json!({ "ok": true, "removed": key })))
}

/// The person's game hears at once what changed.
fn tell(realm: &dyn Realm, entry: &AdminEntry) {
    for player in realm.players().unwrap_or_default() {
        if is_player(entry, player.account_id, &player.name) {
            let _ = realm.op("_rights", &[json!(player.id)]);
        }
    }
}

pub fn decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        let hex = (bytes[at] == b'%').then(|| text.get(at + 1..at + 3)).flatten();
        match hex.and_then(|hex| u8::from_str_radix(hex, 16).ok()) {
            Some(byte) => {
                out.push(byte);
                at += 3;
            }
            None => {
                out.push(if bytes[at] == b'+' { b' ' } else { bytes[at] });
                at += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// A log line for the website. The admin API never gives out player addresses,
/// so they are shortened here too, and long hex words (keys, tokens) are cut.
pub fn clean_log(text: &str) -> String {
    let word = |c: char| c.is_ascii_alphanumeric() || c == '.' || c == ':';
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while !rest.is_empty() {
        let end = rest.find(|c: char| !word(c)).unwrap_or(rest.len());
        let (token, more) = rest.split_at(end);
        let address = token.split(':').next().unwrap_or("");
        if token.len() >= 40 && token.bytes().all(|b| b.is_ascii_hexdigit()) {
            out.push_str(&token[..6]);
            out.push('…');
        } else if address.parse::<std::net::Ipv4Addr>().is_ok_and(|ip| !ip.is_loopback() && !ip.is_unspecified()) {
            let mut parts = address.split('.');
            out.push_str(&format!("{}.{}.x.x", parts.next().unwrap_or(""), parts.next().unwrap_or("")));
        } else {
            out.push_str(token);
        }
        let next = more.chars().next().map_or(0, char::len_utf8);
        out.push_str(&more[..next]);
        rest = &more[next..];
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::{CompanionChatEntry, NamePolicy, PlayerAdminView};
    use parking_lot::Mutex;

    /// Only what this module uses.
    struct Fake {
        core: Mutex<Core>,
        told: Mutex<Vec<Value>>,
    }

    impl Realm for Fake {
        fn overview(&self) -> crate::admin::Overview {
            Default::default()
        }
        fn players(&self) -> Result<Vec<PlayerAdminView>, String> {
            Ok(self.core.lock().players_view())
        }
        fn player_names(&self) -> Vec<String> {
            Vec::new()
        }
        fn characters(&self) -> Result<Vec<crate::database::CharacterRow>, String> {
            Ok(Vec::new())
        }
        fn vehicles(&self) -> Vec<crate::protocol::VehicleSnapshot> {
            Vec::new()
        }
        fn resources(&self) -> (Vec<String>, Vec<String>) {
            Default::default()
        }
        fn op(&self, op: &str, args: &[Value]) -> Result<Value, (u16, String)> {
            assert_eq!(op, "_rights");
            self.told.lock().push(args[0].clone());
            Ok(Value::Null)
        }
        fn kick(&self, _: u64, _: &str) -> Result<bool, String> {
            Ok(false)
        }
        fn ban(&self, _: u64) -> Result<bool, String> {
            Ok(false)
        }
        fn allow(&self, _: &str) -> bool {
            false
        }
        fn block(&self, _: &str) -> bool {
            false
        }
        fn lift(&self, _: &str) -> bool {
            false
        }
        fn policy(&self) -> crate::state::NamePolicy {
            self.core.lock().policy().clone()
        }
        fn set_allowlist(&self, _: bool) {}
        fn set_paused(&self, _: &str) {}
        fn spawn_vehicle(&self, _: u64, _: crate::protocol::Vec3) -> Option<crate::protocol::VehicleSnapshot> {
            None
        }
        fn grant(&self, _: u64, _: i64) -> bool {
            false
        }
        fn transfer(&self, _: u64, _: u64, _: i64) -> bool {
            false
        }
        fn chat_since(&self, _: u64) -> (Vec<CompanionChatEntry>, u64) {
            Default::default()
        }
        fn chat_post(&self, _: &str, _: &str) -> Option<CompanionChatEntry> {
            None
        }
        fn admins(&self) -> (BTreeMap<String, AdminEntry>, Vec<String>) {
            let core = self.core.lock();
            (core.policy().admins.clone(), core.admin_name_list())
        }
        fn change_admins(&self, change: &mut dyn FnMut(&mut BTreeMap<String, AdminEntry>)) -> bool {
            self.core.lock().change_admins(|admins| change(admins));
            true
        }
        fn log_since(&self, _: &str, _: usize) -> (Vec<(String, crate::lines::LogLine)>, String) {
            Default::default()
        }
    }

    fn realm() -> Fake {
        let mut core = Core::new("test", 0);
        core.set_admins("Boss");
        Fake {
            core: Mutex::new(core),
            told: Mutex::new(Vec::new()),
        }
    }

    fn by(role: AdminRole, bits: u16) -> Access {
        Access {
            actor: format!("{} Somebody", role_name(role)),
            account_id: 77,
            role: role_name(role),
            rank: rank_of(role),
            rights: bits,
        }
    }

    #[test]
    fn an_owner_adds_changes_and_removes_an_admin_who_is_not_online() {
        let realm = realm();
        let owner = Access::server();
        let (who, what, answer) = save(&realm, &owner, None, &[], &json!({"name": "Alice", "role": "admin", "note": "nights"})).unwrap();
        assert_eq!((who.as_str(), answer["new"].as_bool()), ("Alice", Some(true)));
        assert!(what.starts_with("admin: "), "{what}");
        // Offline until now: the rights are there when she joins.
        let (alice, profile) = realm.core.lock().join("alice").unwrap();
        assert!(profile.admin);
        assert_eq!(realm.core.lock().player_rights(alice), ADMIN);
        // Taken away for a while, while she plays: at once, and her game hears it.
        save(&realm, &owner, None, &[], &json!({"key": "name:alice", "suspended": true})).unwrap();
        assert_eq!(realm.core.lock().player_rights(alice), 0);
        assert_eq!(realm.told.lock().len(), 1);
        save(&realm, &owner, None, &[], &json!({"key": "name:alice", "suspended": false, "rights": ["players"]})).unwrap();
        assert_eq!(realm.core.lock().player_rights(alice), rights::PLAYERS);
        // The note was not part of the change.
        assert_eq!(realm.admins().0["name:alice"].note, "nights");
        remove(&realm, &owner, &json!({"key": "name:alice"})).unwrap();
        assert_eq!(realm.core.lock().player_rights(alice), 0);
        assert!(remove(&realm, &owner, &json!({"key": "name:alice"})).is_err());
    }

    #[test]
    fn a_super_admin_manages_the_others_but_no_super_admin_and_not_himself() {
        let realm = realm();
        let owner = Access::server();
        let boss = by(AdminRole::Super, rights::ALL);
        for (name, role) in [("Sue", "super"), ("Adam", "admin")] {
            save(&realm, &owner, None, &[], &json!({"name": name, "role": role})).unwrap();
        }
        save(&realm, &boss, None, &[], &json!({"name": "Mod", "role": "moderator"})).unwrap();
        save(&realm, &boss, None, &[], &json!({"key": "name:adam", "rights": ["players"]})).unwrap();
        for refused in [json!({"name": "New", "role": "super"}), json!({"key": "name:sue", "note": "x"}), json!({"key": "name:adam", "role": "super"})] {
            assert_eq!(save(&realm, &boss, None, &[], &refused).unwrap_err().0, 403, "{refused}");
        }
        assert_eq!(remove(&realm, &boss, &json!({"key": "name:sue"})).unwrap_err().0, 403);
        // Himself: the entry with his account.
        realm.core.lock().change_admins(|admins| {
            admins.insert("account:77".into(), AdminEntry { account_id: 77, role: AdminRole::Admin, rights: 2, ..Default::default() });
        });
        assert_eq!(save(&realm, &boss, None, &[], &json!({"key": "account:77", "role": "admin"})).unwrap_err().0, 403);
        // Rights he does not have himself.
        let less = by(AdminRole::Super, rights::ALL & !rights::POWER);
        let error = save(&realm, &less, None, &[], &json!({"key": "name:adam", "rights": ["players", "power"]})).unwrap_err();
        assert!(error.0 == 403 && error.1["error"].as_str().unwrap().contains("power"), "{error:?}");
        // An admin who has more from before keeps it.
        save(&realm, &owner, None, &[], &json!({"key": "name:adam", "rights": ["players", "power"]})).unwrap();
        save(&realm, &less, None, &[], &json!({"key": "name:adam", "note": "ok"})).unwrap();
        assert!(realm.admins().0["name:adam"].rights & rights::POWER != 0);
    }

    #[test]
    fn an_entry_decides_over_the_command_line() {
        let realm = realm();
        let (boss, _) = realm.core.lock().join("boss").unwrap();
        assert_eq!(realm.core.lock().player_rights(boss), rights::IN_GAME);
        save(&realm, &Access::server(), None, &[], &json!({"name": "Boss", "suspended": true})).unwrap();
        assert_eq!(realm.core.lock().player_rights(boss), 0);
        remove(&realm, &Access::server(), &json!({"key": "name:boss"})).unwrap();
        assert_eq!(realm.core.lock().player_rights(boss), rights::IN_GAME);
    }

    #[test]
    fn rights_end_on_their_day_and_outlive_a_restart() {
        let mut entry = AdminEntry { rights: 2, until_ms: 1_000, ..Default::default() };
        assert_eq!((entry.rights_at(999), entry.rights_at(1_000)), (2, 0));
        entry.until_ms = 0;
        assert_eq!(entry.rights_at(u64::MAX), 2);
        let realm = realm();
        assert_eq!(day(1_800_563_523_125), "2027-01-21");
        assert_eq!(day(1_709_164_800_000), "2024-02-29");
        assert!(is_owner(&["Boss".to_string()], "boss") && !is_owner(&["".to_string()], ""));
        let past = save(&realm, &Access::server(), None, &[], &json!({"name": "Late", "until_ms": 5})).unwrap_err();
        assert_eq!(past.0, 400);
        save(&realm, &Access::server(), None, &[], &json!({"name": "Alice", "role": "admin"})).unwrap();
        let dir = std::env::temp_dir().join(format!("pnet-roster-{}", std::process::id()));
        let path = dir.join("moderation.json");
        realm.core.lock().policy().save(&path).unwrap();
        let back = NamePolicy::load(&path).unwrap();
        assert_eq!(&back, realm.core.lock().policy());
        // A file from before 0.10.9 has no admins.
        std::fs::write(&path, r#"{"banned":["mallory"]}"#).unwrap();
        assert!(NamePolicy::load(&path).unwrap().admins.is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn every_route_needs_its_right() {
        let moderator = by(AdminRole::Moderator, MODERATOR);
        let may = |method: Method, path: &str| moderator.check(&method, path).is_ok();
        assert!(may(Method::Get, "/v1/status") && may(Method::Get, "/v1/players"));
        assert!(may(Method::Post, "/v1/players/5/kick") && may(Method::Post, "/v1/joins/block"));
        for path in [
            "/v1/players/5/grant",
            "/v1/economy/grant",
            "/v1/world/time",
            "/v1/vehicles/spawn",
            "/v1/resources/x/stop",
            "/v1/server/stop",
            "/v1/admins/save",
            "/v1/something/new",
        ] {
            assert!(!may(Method::Post, path), "{path}");
        }
        for path in ["/v1/logs", "/v1/audit", "/v1/admins", "/v1/people", "/v1/new"] {
            assert!(!may(Method::Get, path), "{path}");
        }
        assert!(Access::server().check(&Method::Post, "/v1/something/new").is_ok());
    }

    #[test]
    fn the_log_shows_no_keys_and_no_whole_addresses() {
        let line = "session 5 from 81.12.7.9:5123 closed; key 0123456789abcdef0123456789abcdef0123456789abcdef model=65a46d35b8a9cfad é";
        assert_eq!(
            clean_log(line),
            "session 5 from 81.12.x.x closed; key 012345… model=65a46d35b8a9cfad é"
        );
        assert_eq!(clean_log("127.0.0.1:41101 v0.10.9 12:30:01.5"), "127.0.0.1:41101 v0.10.9 12:30:01.5");
    }

    #[test]
    fn a_question_is_decoded() {
        assert_eq!(decode("Al%20B%C3%A9+x%"), "Al Bé x%");
    }
}
