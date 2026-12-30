//! Loopback-only, bearer-token admin API.
//!
//! The API never returns or logs player IP addresses. The server is authoritative
//! for every kick, ban, join policy change and economy mutation.

use crate::auth;
use crate::companion::{self, VoiceError, VoiceRoom};
use crate::database::{CharacterRow, Database};
use crate::lines::LogLine;
use crate::protocol::{Vec3, VehicleSnapshot, WorldSnapshot};
use crate::roster::{self, Access};
use crate::state::{AdminEntry, CompanionChatEntry, Core, NamePolicy, PlayerAdminView};
use parking_lot::Mutex;
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::{create_dir_all, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::PathBuf;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tiny_http::{Header, Method, Request, Response, Server};

#[derive(Clone, Debug)]
pub struct AdminConfig {
    pub bind: String,
    pub port: u16,
    pub token: String,
    pub audit_path: PathBuf,
    /// Server name reported while the shard is stopped or starting.
    pub server_name: String,
    /// Account usernames that may manage this server from the owner panel
    /// (`--owners`). Display names and player names are never matched: anyone
    /// can choose a display name at registration and a player name at join.
    pub owners: Vec<String>,
    /// How many players may be on at once.
    pub places: usize,
}

#[derive(Serialize)]
struct AuditEntry {
    timestamp_ms: u64,
    action: String,
    target: String,
    reason: String,
}

pub fn start(
    core: Arc<Mutex<Core>>,
    config: AdminConfig,
    auth_db: Option<Database>,
    session_cache: Option<Arc<Mutex<auth::SessionCache>>>,
    backend: Arc<Mutex<Option<Arc<crate::backend::PraetorBackend>>>>,
) -> std::io::Result<thread::JoinHandle<()>> {
    start_realm(Arc::new(LocalRealm { core, backend }), config, auth_db, session_cache)
}

/// The same API for any realm: the gateway of a cluster uses this.
pub fn start_realm(
    realm: Arc<dyn Realm>,
    config: AdminConfig,
    auth_db: Option<Database>,
    session_cache: Option<Arc<Mutex<auth::SessionCache>>>,
) -> std::io::Result<thread::JoinHandle<()>> {
    // A connection keeps a thread while it is open; the pages that wait for news hold theirs for a while.
    let threads = tiny_http::PoolConfig { max_threads: 512, max_queue: 1024, ..Default::default() };
    let server = Server::http_with_pool(format!("{}:{}", config.bind, config.port), threads)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::AddrInUse, e.to_string()))?;
    tracing::info!(
        "admin API listening on http://{}:{} (loopback/bearer-token)",
        config.bind,
        config.port
    );
    Ok(thread::spawn(move || {
        let mut auth_attempts: HashMap<String, (Instant, u32)> = HashMap::new();
        let mut chat_attempts: HashMap<u64, (Instant, u32)> = HashMap::new();
        let mut signal_attempts: HashMap<u64, (Instant, u32)> = HashMap::new();
        let mut companion_voice = VoiceRoom::new();
        for request in server.incoming_requests() {
            handle(
                request,
                realm.as_ref(),
                &config,
                auth_db.as_ref(),
                session_cache.as_ref(),
                &mut auth_attempts,
                &mut chat_attempts,
                &mut signal_attempts,
                &mut companion_voice,
            );
        }
    }))
}

/// Names of each kind that `/v1/joins` lists.
const NAMES_SHOWN: usize = 500;

/// Numbers for `/v1/health` and `/v1/status`.
#[derive(Default)]
pub struct Overview {
    pub server: String,
    pub players: usize,
    pub vehicles: usize,
    pub tick: u64,
    pub npcs: usize,
    pub npc: Value,
    pub anticheat: Value,
    pub allowlist_only: bool,
    /// Why nobody new gets in for now; empty: everybody does.
    pub paused: String,
    pub allowed: usize,
    pub blocked: usize,
    pub admins: usize,
    pub world: WorldSnapshot,
    /// How full a cluster is: stage, zones and how busy they are. Null for one
    /// process.
    pub load: Value,
}

/// The running game behind this API: the one `Core` of a single process, or
/// all the zones of a cluster. The routes are the same for both.
pub trait Realm: Send + Sync {
    fn overview(&self) -> Overview;
    fn players(&self) -> Result<Vec<PlayerAdminView>, String>;
    fn player_names(&self) -> Vec<String>;
    fn characters(&self) -> Result<Vec<CharacterRow>, String>;
    fn vehicles(&self) -> Vec<VehicleSnapshot>;
    /// Running resources, and the ones on disk.
    fn resources(&self) -> (Vec<String>, Vec<String>);
    /// One operation of the in-game admin menu. `Err` with the status to send.
    fn op(&self, op: &str, args: &[Value]) -> Result<Value, (u16, String)>;
    fn kick(&self, player_id: u64, reason: &str) -> Result<bool, String>;
    fn ban(&self, player_id: u64) -> Result<bool, String>;
    fn allow(&self, name: &str) -> bool;
    fn block(&self, name: &str) -> bool;
    /// Takes a ban or a block back.
    fn lift(&self, name: &str) -> bool;
    /// Who is let in and who is not.
    fn policy(&self) -> NamePolicy;
    fn set_allowlist(&self, on: bool);
    /// Nobody new gets in for now, and why. Empty: the door is open again.
    fn set_paused(&self, why: &str);
    fn spawn_vehicle(&self, model: u64, at: Vec3) -> Option<VehicleSnapshot>;
    fn grant(&self, player_id: u64, amount: i64) -> bool;
    fn transfer(&self, from: u64, to: u64, amount: i64) -> bool;
    /// Chat lines newer than `after`, and the newest id.
    fn chat_since(&self, after: u64) -> (Vec<CompanionChatEntry>, u64);
    fn chat_post(&self, name: &str, text: &str) -> Option<CompanionChatEntry>;
    /// The admins added on the website, and the names of `--admins`.
    fn admins(&self) -> (BTreeMap<String, AdminEntry>, Vec<String>);
    /// Changes the first list, everywhere and in its file. False: not running.
    fn change_admins(&self, change: &mut dyn FnMut(&mut BTreeMap<String, AdminEntry>)) -> bool;
    /// Log lines after `cursor` (empty: the newest) with the process that
    /// wrote them, and the cursor for the next question.
    fn log_since(&self, cursor: &str, limit: usize) -> (Vec<(String, LogLine)>, String);
}

/// `name:id,name:id`: how far each process's log was read.
pub fn log_cursor(text: &str) -> HashMap<String, u64> {
    text.split(',')
        .filter_map(|part| part.split_once(':'))
        .filter_map(|(name, id)| Some((name.to_string(), id.parse().ok()?)))
        .collect()
}

/// One process with one `Core`.
struct LocalRealm {
    core: Arc<Mutex<Core>>,
    /// The game backend of the current run; none while the shard is stopped.
    backend: Arc<Mutex<Option<Arc<crate::backend::PraetorBackend>>>>,
}

impl Realm for LocalRealm {
    fn overview(&self) -> Overview {
        let core = self.core.lock();
        Overview {
            server: core.server_name.clone(),
            players: core.player_count(),
            vehicles: core.vehicle_count(),
            tick: core.current_tick(),
            npcs: core.npc_count(),
            npc: json!(core.npc_stats()),
            anticheat: json!(core.stats()),
            allowlist_only: core.allowlist_only(),
            paused: core.policy().paused.clone(),
            allowed: core.allowed_name_count(),
            blocked: core.blocked_name_count(),
            admins: core.admin_names(),
            world: core.world_snapshot(),
            load: Value::Null,
        }
    }

    fn players(&self) -> Result<Vec<PlayerAdminView>, String> {
        Ok(self.core.lock().players_view())
    }

    fn player_names(&self) -> Vec<String> {
        self.core.lock().companion_players()
    }

    fn characters(&self) -> Result<Vec<CharacterRow>, String> {
        self.core.lock().character_rows(200)
    }

    fn vehicles(&self) -> Vec<VehicleSnapshot> {
        self.core.lock().vehicle_snapshots()
    }

    fn resources(&self) -> (Vec<String>, Vec<String>) {
        self.backend
            .lock()
            .as_ref()
            .map(|backend| backend.resource_lists())
            .unwrap_or_default()
    }

    fn op(&self, op: &str, args: &[Value]) -> Result<Value, (u16, String)> {
        let backend = self.backend.lock().clone();
        let Some(backend) = backend else {
            return Err((503, "the game backend is not running".into()));
        };
        backend.admin_op(op, args).map_err(|error| (409, error))
    }

    fn kick(&self, player_id: u64, reason: &str) -> Result<bool, String> {
        Ok(self.core.lock().kick_with_reason(player_id, reason))
    }

    fn ban(&self, player_id: u64) -> Result<bool, String> {
        Ok(self.core.lock().admin_ban(player_id))
    }

    fn allow(&self, name: &str) -> bool {
        self.core.lock().admin_allow(name)
    }

    fn block(&self, name: &str) -> bool {
        self.core.lock().admin_block(name)
    }

    fn lift(&self, name: &str) -> bool {
        self.core.lock().admin_lift(name)
    }

    fn policy(&self) -> NamePolicy {
        self.core.lock().policy().clone()
    }

    fn set_allowlist(&self, on: bool) {
        self.core.lock().set_allowlist_only(on);
    }

    fn set_paused(&self, why: &str) {
        self.core.lock().set_paused(why);
    }

    fn spawn_vehicle(&self, model: u64, at: Vec3) -> Option<VehicleSnapshot> {
        self.core.lock().spawn_vehicle(model, at)
    }

    fn grant(&self, player_id: u64, amount: i64) -> bool {
        self.core.lock().economy_grant(player_id, amount)
    }

    fn transfer(&self, from: u64, to: u64, amount: i64) -> bool {
        self.core.lock().economy_transfer(from, to, amount)
    }

    fn chat_since(&self, after: u64) -> (Vec<CompanionChatEntry>, u64) {
        let core = self.core.lock();
        (core.companion_chat_since(after), core.companion_chat_latest_id())
    }

    fn chat_post(&self, name: &str, text: &str) -> Option<CompanionChatEntry> {
        self.core.lock().companion_chat_post(name, text)
    }

    fn admins(&self) -> (BTreeMap<String, AdminEntry>, Vec<String>) {
        let core = self.core.lock();
        (core.policy().admins.clone(), core.admin_name_list())
    }

    fn change_admins(&self, change: &mut dyn FnMut(&mut BTreeMap<String, AdminEntry>)) -> bool {
        let Some(backend) = self.backend.lock().clone() else {
            return false;
        };
        backend.change_admins(change);
        true
    }

    fn log_since(&self, cursor: &str, limit: usize) -> (Vec<(String, LogLine)>, String) {
        let after = log_cursor(cursor).get("server").copied().unwrap_or(0);
        let lines = crate::lines::since(after, limit);
        let last = lines.last().map_or(after, |line| line.id);
        (lines.into_iter().map(|line| ("server".to_string(), line)).collect(), format!("server:{last}"))
    }
}

#[allow(clippy::too_many_arguments)]
fn handle(
    mut request: Request,
    realm: &dyn Realm,
    config: &AdminConfig,
    auth_db: Option<&Database>,
    session_cache: Option<&Arc<Mutex<auth::SessionCache>>>,
    auth_attempts: &mut HashMap<String, (Instant, u32)>,
    chat_attempts: &mut HashMap<u64, (Instant, u32)>,
    signal_attempts: &mut HashMap<u64, (Instant, u32)>,
    companion_voice: &mut VoiceRoom,
) {
    let method = request.method().clone();
    let request_url = request.url().to_string();
    let path = request_url.split('?').next().unwrap_or("").to_string();

    // Public account routes. The admin token is not needed here, but the
    // server must have a database and each IP gets a small attempt budget.
    if method == Method::Post
        && matches!(
            path.as_str(),
            "/v1/auth/register"
                | "/v1/auth/login"
                | "/v1/auth/refresh"
                | "/v1/auth/check"
        )
    {
        let (Some(database), Some(session_cache)) = (auth_db, session_cache) else {
            respond(
                request,
                503,
                json!({"ok": false, "error": "account storage is not configured"}),
            );
            return;
        };
        let client = client_ip(&request);
        if !auth_allowed(auth_attempts, &client) {
            respond(
                request,
                429,
                json!({"ok": false, "error": "too many attempts; wait a minute"}),
            );
            return;
        }
        let mut body = String::new();
        if request
            .as_reader()
            .take(8192)
            .read_to_string(&mut body)
            .is_err()
        {
            respond(request, 400, json!({"ok": false, "error": "invalid body"}));
            return;
        }
        let value: Value = if body.trim().is_empty() {
            json!({})
        } else {
            match serde_json::from_str(&body) {
                Ok(value) => value,
                Err(_) => {
                    respond(request, 400, json!({"ok": false, "error": "invalid json"}));
                    return;
                }
            }
        };
        let old_token = if matches!(path.as_str(), "/v1/auth/refresh" | "/v1/auth/check") {
            bearer_token(&request)
        } else {
            None
        };
        let result = match path.as_str() {
            "/v1/auth/register" => {
                let username = value.get("username").and_then(Value::as_str).unwrap_or("");
                let password = value.get("password").and_then(Value::as_str).unwrap_or("");
                let display = value
                    .get("displayName")
                    .and_then(Value::as_str)
                    .filter(|name| !name.trim().is_empty())
                    .unwrap_or(username);
                auth::register(database, username, password, display)
            }
            "/v1/auth/login" => {
                let username = value.get("username").and_then(Value::as_str).unwrap_or("");
                let password = value.get("password").and_then(Value::as_str).unwrap_or("");
                auth::login(database, username, password)
            }
            "/v1/auth/check" => match old_token.clone() {
                Some(token) => auth::check(database, &token),
                None => {
                    respond(
                        request,
                        401,
                        json!({"ok": false, "error": "missing session token"}),
                    );
                    return;
                }
            },
            _ => match old_token.clone() {
                Some(token) => auth::refresh(database, &token),
                None => {
                    respond(
                        request,
                        401,
                        json!({"ok": false, "error": "missing session token"}),
                    );
                    return;
                }
            },
        };
        match result {
            Ok(session) => {
                {
                    let mut cache = session_cache.lock();
                    if path == "/v1/auth/refresh" {
                        if let Some(old_token) = &old_token {
                            cache.remove(old_token);
                        }
                    }
                    cache.insert(&session);
                }
                respond(
                    request,
                    200,
                    json!({
                        "ok": true,
                        "token": session.token,
                        "username": session.username,
                        "displayName": session.display_name,
                        "expiresAt": session.expires_at_ms,
                    }),
                )
            }
            Err(error) => respond(
                request,
                error.status(),
                json!({"ok": false, "error": error.message()}),
            ),
        }
        return;
    }

    // Companion routes use their own session checks (or none for public
    // reads) and never accept the admin token.
    if path.starts_with("/v1/companion/") {
        handle_companion(
            request,
            method,
            realm,
            session_cache,
            chat_attempts,
            signal_attempts,
            companion_voice,
        );
        return;
    }

    if path.starts_with("/v1/owner/") {
        handle_owner(
            request,
            method,
            &request_url,
            &path,
            realm,
            config,
            auth_db,
            session_cache,
            auth_attempts,
        );
        return;
    }

    if !request_authorized(&request, &config.token) {
        respond(request, 401, json!({"ok": false, "error": "unauthorized"}));
        return;
    }
    let value = match read_admin_json(&mut request, method == Method::Post) {
        Ok(value) => value,
        Err((status, error)) => {
            respond(request, status, json!({"ok": false, "error": error}));
            return;
        }
    };
    let (status, body) = admin_route(
        &method, &path, &request_url, &value, &Access::server(), realm, config, auth_db,
    );
    respond(request, status, body);
}

/// Who is asking for the owner panel: a signed-in account whose username is
/// in the owner list (--owners), or an admin the owners gave the right to use
/// the page (`roster.rs`), who can do there what his rights allow. Failed session
/// checks use a per-IP attempt budget so a public client cannot force a
/// database lookup on every request.
#[allow(clippy::too_many_arguments)]
fn handle_owner(
    mut request: Request,
    method: Method,
    url: &str,
    path: &str,
    realm: &dyn Realm,
    config: &AdminConfig,
    auth_db: Option<&Database>,
    session_cache: Option<&Arc<Mutex<auth::SessionCache>>>,
    auth_attempts: &mut HashMap<String, (Instant, u32)>,
) {
    let client = client_ip(&request);
    if !attempt_budget_open(auth_attempts, &client) {
        respond(
            request,
            429,
            json!({"ok": false, "error": "too many attempts; wait a minute"}),
        );
        return;
    }
    let identity = match owner_auth(&request, session_cache, auth_db) {
        Ok(identity) => identity,
        Err((status, error)) => {
            note_failed_attempt(auth_attempts, &client);
            respond(request, status, json!({"ok": false, "error": error}));
            return;
        }
    };
    let access = if is_owner(&identity, &config.owners) {
        Some(Access::owner(&identity))
    } else {
        Access::admin(&identity, &realm.admins().0)
    };
    let Some(access) = access else {
        respond(
            request,
            403,
            json!({
                "ok": false,
                "owner": false,
                "error": "this account may not manage the server; an owner can add it under Admins, with the right to use this page"
            }),
        );
        return;
    };
    if method == Method::Get && path == "/v1/owner/me" {
        respond(
            request,
            200,
            json!({
                "ok": true,
                "owner": true,
                "username": identity.username,
                "displayName": identity.display_name,
                "access": access.describe(),
                "version": env!("CARGO_PKG_VERSION"),
                "server": config.server_name,
                "state": crate::lifecycle::state().as_str(),
            }),
        );
        return;
    }
    let value = match read_admin_json(&mut request, method == Method::Post) {
        Ok(value) => value,
        Err((status, error)) => {
            respond(request, status, json!({"ok": false, "error": error}));
            return;
        }
    };
    // /v1/owner/players -> /v1/players: the same operations the admin API
    // and the in-game admin menu carry out.
    let inner = format!("/v1/{}", path.trim_start_matches("/v1/owner/"));
    let inner_url = match url.split_once('?') {
        Some((_, query)) => format!("{inner}?{query}"),
        None => inner.clone(),
    };
    let (status, mut body) = admin_route(
        &method, &inner, &inner_url, &value, &access, realm, config, auth_db,
    );
    if let Some(object) = body.as_object_mut() {
        object.insert("owner".to_string(), json!(identity.username));
    }
    respond(request, status, body);
}

fn owner_auth(
    request: &Request,
    session_cache: Option<&Arc<Mutex<auth::SessionCache>>>,
    auth_db: Option<&Database>,
) -> Result<auth::Identity, (u16, String)> {
    let Some(token) = bearer_token(request) else {
        return Err((401, "sign in with a LeonidaMP account to manage the server".to_string()));
    };
    if let Some(cache) = session_cache {
        if let Ok(identity) = cache.lock().verify(&token) {
            return Ok(identity);
        }
    }
    // The session cache is refreshed by the shard sync thread; while the shard
    // is stopped a token issued elsewhere is checked against the database.
    if let Some(database) = auth_db {
        if let Ok(identity) = auth::verify(database, &token) {
            return Ok(identity);
        }
    }
    Err((401, "The session is missing, expired or revoked.".to_string()))
}

fn is_owner(identity: &auth::Identity, owners: &[String]) -> bool {
    // Account usernames only. Display names are chosen by the account holder
    // and are not unique, so matching them would let anyone register the
    // operator's display name and take the server over.
    roster::is_owner(owners, identity.username.trim())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn identity(username: &str, display: &str) -> auth::Identity {
        auth::Identity {
            account_id: 7,
            username: username.to_string(),
            display_name: display.to_string(),
        }
    }

    #[test]
    fn a_cookie_only_counts_on_our_own_pages() {
        let cookies = Some("theme=dark; __Host-lmp=abc; x=y");
        let of = |authorization, cookies, ours, site| session_of(authorization, cookies, ours, site);
        assert_eq!(of(None, cookies, Some("web"), Some("same-origin")).as_deref(), Some("abc"));
        assert_eq!(of(None, cookies, Some("web"), None).as_deref(), Some("abc"));
        assert_eq!(of(Some("Bearer t"), cookies, None, Some("cross-site")).as_deref(), Some("t"));
        assert_eq!(of(None, cookies, None, Some("same-origin")), None);
        assert_eq!(of(None, cookies, Some(""), None), None);
        assert_eq!(of(None, cookies, Some("web"), Some("cross-site")), None);
        assert_eq!(of(None, Some("other=abc; __Host-lmp="), Some("web"), None), None);
        assert_eq!(of(Some("Basic x"), None, Some("web"), None), None);
    }

    #[test]
    fn owner_matches_the_account_username_only() {
        let owners = vec!["Undisclosedstoner710".to_string()];
        assert!(is_owner(&identity("undisclosedstoner710", "Someone Else"), &owners));
        // Anyone can pick a display name at registration: it never grants owner rights.
        assert!(!is_owner(&identity("impostor", "Undisclosedstoner710"), &owners));
        assert!(!is_owner(&identity("", "Undisclosedstoner710"), &owners));
        assert!(!is_owner(&identity("impostor", "Undisclosedstoner710"), &[]));
    }
}

fn valid_resource_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 32
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
}

/// Carry out one administrative operation. Shared by the bearer-token admin
/// API (agents, pnet-mcp, the in-game tools) and by signed-in server owners on
/// the website. `access` says who it is, for the audit log, and what he may do.
#[allow(clippy::too_many_arguments)]
fn admin_route(
    method: &Method,
    path: &str,
    url: &str,
    value: &Value,
    access: &Access,
    realm: &dyn Realm,
    config: &AdminConfig,
    auth_db: Option<&Database>,
) -> (u16, Value) {
    use crate::lifecycle::{self, State};

    let actor = access.actor.as_str();
    if let Err(missing) = access.check(method, path) {
        return (
            403,
            json!({ "ok": false, "error": format!("you do not have the right to do this ({missing}); an owner can give it to you") }),
        );
    }

    let note = |action: &str, target: String, reason: &str| {
        audit(config, action, target, &format!("{reason} [{actor}]"));
    };
    let state = lifecycle::state();
    let running = state == State::Running;

    // Answers that work while the shard is stopped or starting.
    if *method == Method::Get && path == "/v1/health" {
        let mut body = json!({
            "ok": running,
            "state": state.as_str(),
            "server": config.server_name,
        });
        if running {
            let now = realm.overview();
            body["players"] = json!(now.players);
            body["vehicles"] = json!(now.vehicles);
            body["tick"] = json!(now.tick);
            body["protocol"] = json!(crate::protocol::PROTOCOL_VERSION);
            body["npcs"] = json!(now.npcs);
            body["npc"] = now.npc;
            body["anticheat"] = now.anticheat;
            body["load"] = now.load;
        }
        return (200, body);
    }
    if *method == Method::Get && path == "/v1/status" {
        if !running {
            return (
                200,
                json!({ "ok": false, "state": state.as_str(), "server": config.server_name }),
            );
        }
        let now = realm.overview();
        let (resources_running, resources_available) = realm.resources();
        return (
            200,
            json!({
                "ok": true,
                "state": state.as_str(),
                "server": now.server,
                "version": env!("CARGO_PKG_VERSION"),
                "protocol": crate::protocol::PROTOCOL_VERSION,
                "uptime": lifecycle::uptime().as_secs(),
                "places": config.places,
                "paused": now.paused,
                "players": now.players,
                "vehicles": now.vehicles,
                "tick": now.tick,
                "npcs": now.npcs,
                "allowlist_only": now.allowlist_only,
                "allowed": now.allowed,
                "blocked": now.blocked,
                "admins": now.admins,
                "resources": { "running": resources_running, "available": resources_available },
                "world": {
                    "day": now.world.day,
                    "clock": now.world.clock_seconds,
                    "weather": now.world.weather,
                    "revision": now.world.revision,
                },
                "anticheat": now.anticheat,
                "load": now.load,
            }),
        );
    }
    // The log is most needed when something does not start.
    if *method == Method::Get && path == "/v1/logs" {
        let query = |name: &str| {
            url.split_once('?')
                .and_then(|(_, query)| query.split('&').find_map(|part| part.strip_prefix(name)?.strip_prefix('=')))
                .unwrap_or("")
        };
        let limit = query("limit").parse::<usize>().unwrap_or(400).clamp(1, 1_000);
        let (lines, cursor) = realm.log_since(&roster::decode(query("after")), limit);
        let lines: Vec<Value> = lines
            .into_iter()
            .map(|(source, line)| {
                json!({
                    "source": source,
                    "id": line.id,
                    "at": line.at,
                    "level": line.level,
                    "from": line.from,
                    "text": roster::clean_log(&line.text),
                })
            })
            .collect();
        return (200, json!({ "ok": true, "lines": lines, "cursor": cursor }));
    }
    if *method == Method::Post && path.starts_with("/v1/server/") {
        return server_lifecycle(path.trim_start_matches("/v1/server/"), actor, config);
    }
    if !running {
        let error = if state == State::Starting {
            "the server is starting"
        } else {
            "the server is stopped"
        };
        return (
            503,
            json!({ "ok": false, "state": state.as_str(), "error": error }),
        );
    }

    // Run one admin-menu operation in the game backend (resources, world,
    // vehicles, grants, kicks). Frames it makes go out with the next tick.
    let admin_op = |op: &str, args: &[Value]| -> Result<Value, (u16, Value)> {
        realm
            .op(op, args)
            .map_err(|(status, error)| (status, json!({ "ok": false, "error": error })))
    };

    if *method == Method::Get {
        match path {
            "/v1/joins" => {
                let policy = realm.policy();
                let some = |names: &BTreeSet<String>| names.iter().take(NAMES_SHOWN).cloned().collect::<Vec<_>>();
                return (
                    200,
                    json!({
                        "ok": true,
                        "allowlist_only": policy.allowlist_only,
                        "paused": policy.paused,
                        "allowed": policy.allowed.len(),
                        "blocked": policy.blocked.len(),
                        "banned": policy.banned.len(),
                        "names": {
                            "allowed": some(&policy.allowed),
                            "blocked": some(&policy.blocked),
                            "banned": some(&policy.banned),
                        },
                    }),
                );
            }
            "/v1/admins" => return roster::list(realm, access, &config.owners, &config.audit_path),
            "/v1/people" => return roster::people(realm, auth_db, &config.owners, url),
            "/v1/audit" => {
                let limit = url
                    .split_once("lines=")
                    .and_then(|(_, value)| value.split('&').next())
                    .and_then(|value| value.parse::<usize>().ok())
                    .unwrap_or(50)
                    .clamp(1, 200);
                return (
                    200,
                    json!({ "ok": true, "entries": audit_entries(&config.audit_path, limit) }),
                );
            }
            "/v1/players" => {
                return match realm.players() {
                    Ok(players) => (200, json!({ "ok": true, "players": players })),
                    Err(error) => (503, json!({ "ok": false, "error": error })),
                };
            }
            "/v1/characters" => {
                return match realm.characters() {
                    Ok(characters) => (200, json!({ "ok": true, "characters": characters })),
                    Err(error) => (503, json!({ "ok": false, "error": error })),
                };
            }
            "/v1/vehicles" => {
                return (200, json!({ "ok": true, "vehicles": realm.vehicles() }));
            }
            "/v1/resources" => {
                let (running_resources, available) = realm.resources();
                return (
                    200,
                    json!({
                        "ok": true,
                        "running": running_resources,
                        "available": available,
                    }),
                );
            }
            "/v1/world" => {
                return match admin_op("world", &[]) {
                    Ok(world) => (200, json!({ "ok": true, "world": world })),
                    Err((status, body)) => (status, body),
                };
            }
            _ => {}
        }
    }

    if *method == Method::Post {
        if let Some(id) = player_action_id(path, "/kick") {
            let reason = reason_from(value);
            let result = realm.kick(id, &kick_text(&reason));
            note("kick", id.to_string(), &reason);
            return match result {
                Ok(true) => (200, json!({ "ok": true, "kicked": id })),
                Ok(false) => (404, json!({ "ok": false, "error": "that player is not online" })),
                Err(error) => (503, json!({ "ok": false, "error": error })),
            };
        }
        if let Some(id) = player_action_id(path, "/ban") {
            let reason = reason_from(value);
            let result = realm.ban(id);
            note("ban", id.to_string(), &reason);
            return match result {
                Ok(true) => (200, json!({ "ok": true, "banned": id })),
                Ok(false) => (404, json!({ "ok": false, "error": "that player is not online" })),
                Err(error) => (503, json!({ "ok": false, "error": error })),
            };
        }
        if let Some(id) = player_action_id(path, "/grant") {
            let amount = value.get("amount").and_then(Value::as_i64).unwrap_or(0);
            if amount == 0 || !(-1_000_000..=1_000_000).contains(&amount) {
                return (
                    400,
                    json!({ "ok": false, "error": "amount must be between -1000000 and 1000000" }),
                );
            }
            return match admin_op("grant", &[json!(id), json!(amount)]) {
                Ok(data) => {
                    note("grant", id.to_string(), &format!("amount {amount}"));
                    (200, json!({ "ok": true, "player": id, "amount": amount, "data": data }))
                }
                Err((status, body)) => (status, body),
            };
        }
        if path == "/v1/admins/save" {
            return match roster::save(realm, access, auth_db, &config.owners, value) {
                Ok((who, what, body)) => {
                    note(if body["new"] == true { "admin_add" } else { "admin_change" }, who, &what);
                    (200, body)
                }
                Err(answer) => answer,
            };
        }
        if path == "/v1/admins/remove" {
            return match roster::remove(realm, access, value) {
                Ok((who, body)) => {
                    note("admin_remove", who, &reason_from(value));
                    (200, body)
                }
                Err(answer) => answer,
            };
        }
        if path == "/v1/joins/allow" || path == "/v1/joins/block" {
            let Some(name) = value.get("name").and_then(Value::as_str) else {
                return (400, json!({ "ok": false, "error": "name required" }));
            };
            let allowed = path.ends_with("allow");
            let ok = if allowed {
                realm.allow(name)
            } else {
                realm.block(name)
            };
            note(
                if allowed { "join_allow" } else { "join_block" },
                name.to_string(),
                &reason_from(value),
            );
            return if ok {
                (
                    200,
                    json!({ "ok": true, "name": name, "allowed": allowed }),
                )
            } else {
                (400, json!({ "ok": false, "error": "the server refused that name" }))
            };
        }
        if path == "/v1/joins/lift" {
            let Some(name) = value.get("name").and_then(Value::as_str) else {
                return (400, json!({ "ok": false, "error": "name required" }));
            };
            let lifted = realm.lift(name);
            note("join_lift", name.to_string(), &reason_from(value));
            return (200, json!({ "ok": true, "name": name, "lifted": lifted }));
        }
        if path == "/v1/joins/allowlist-mode" {
            let enabled = value
                .get("enabled")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            realm.set_allowlist(enabled);
            note("allowlist_mode", enabled.to_string(), "admin toggle");
            return (200, json!({ "ok": true, "enabled": enabled }));
        }
        // Whoever is on stays; nobody else gets in until this is taken back or
        // the server restarts. Their games keep trying. Admins always get in.
        if path == "/v1/joins/pause" {
            let on = value.get("on").and_then(Value::as_bool).unwrap_or(true);
            let why = match (on, line_from(value, "reason", 120)) {
                (false, _) => String::new(),
                (true, why) if why.is_empty() => "the server is being updated".to_string(),
                (true, why) => why,
            };
            realm.set_paused(&why);
            note("joins_pause", on.to_string(), &why);
            return (200, json!({ "ok": true, "paused": why }));
        }
        // One line on every player's screen.
        if path == "/v1/announce" {
            let text = line_from(value, "text", 200);
            if text.is_empty() {
                return (400, json!({ "ok": false, "error": "text required" }));
            }
            return match admin_op("announce", &[json!(text)]) {
                Ok(_) => {
                    note("announce", "everybody".to_string(), &text);
                    (200, json!({ "ok": true, "text": text, "players": realm.player_names().len() }))
                }
                Err((status, body)) => (status, body),
            };
        }
        if path == "/v1/world/time" {
            let hour = value.get("hour").and_then(Value::as_u64).unwrap_or(99);
            let minute = value.get("minute").and_then(Value::as_u64).unwrap_or(0);
            if hour > 23 || minute > 59 {
                return (
                    400,
                    json!({ "ok": false, "error": "time must be hour 0-23 and minute 0-59" }),
                );
            }
            return match admin_op("set_time", &[json!(hour), json!(minute)]) {
                Ok(world) => {
                    note("world_time", format!("{hour:02}:{minute:02}"), "admin clock");
                    (200, json!({ "ok": true, "hour": hour, "minute": minute, "world": world }))
                }
                Err((status, body)) => (status, body),
            };
        }
        if path == "/v1/world/weather" {
            let index = value.get("index").and_then(Value::as_u64).unwrap_or(99);
            if index > 8 {
                return (400, json!({ "ok": false, "error": "weather must be 0-8" }));
            }
            return match admin_op("set_weather", &[json!(index)]) {
                Ok(world) => {
                    note("world_weather", index.to_string(), "admin weather");
                    (200, json!({ "ok": true, "index": index, "world": world }))
                }
                Err((status, body)) => (status, body),
            };
        }
        if path == "/v1/vehicles/spawn" {
            let model = value
                .get("model")
                .and_then(|model| {
                    model
                        .as_u64()
                        .or_else(|| model.as_str().and_then(crate::protocol::parse_model_key))
                })
                .unwrap_or(0);
            let position = match value.get("position") {
                Some(p) => {
                    let mut out = Vec3::default();
                    for (axis, slot) in [("x", &mut out.x), ("y", &mut out.y), ("z", &mut out.z)] {
                        if let Some(number) = p.get(axis) {
                            let Some(number) = number
                                .as_f64()
                                .filter(|number| number.is_finite() && number.abs() <= 100_000.0)
                            else {
                                return (
                                    400,
                                    json!({
                                        "ok": false,
                                        "error": format!("{axis} must be a number between -100000 and 100000"),
                                    }),
                                );
                            };
                            *slot = number as f32;
                        }
                    }
                    out
                }
                None => Vec3::default(),
            };
            let vehicle = realm.spawn_vehicle(model, position);
            let ok = vehicle.is_some();
            if let Some(vehicle) = &vehicle {
                note(
                    "vehicle_spawn",
                    vehicle.id.to_string(),
                    &format!("model {model:016x}"),
                );
            }
            return (
                if ok { 200 } else { 409 },
                json!({ "ok": ok, "vehicle": vehicle }),
            );
        }
        if let Some(id) = vehicle_remove_id(path) {
            return match admin_op("remove_vehicle", &[json!(id)]) {
                Ok(data) => {
                    note("vehicle_remove", id.to_string(), "admin removal");
                    (200, json!({ "ok": true, "removed": id, "data": data }))
                }
                Err((status, body)) => {
                    // A vehicle that is already gone is a 404, like a player
                    // who is not online for kick and ban.
                    let missing = body
                        .get("error")
                        .and_then(Value::as_str)
                        .map(|error| error.contains("no such vehicle"))
                        .unwrap_or(false);
                    (if missing { 404 } else { status }, body)
                }
            };
        }
        if let Some(rest) = path.strip_prefix("/v1/resources/") {
            let Some((name, action)) = rest.rsplit_once('/') else {
                return (404, json!({ "ok": false, "error": "not found" }));
            };
            if !valid_resource_name(name) {
                return (400, json!({ "ok": false, "error": "invalid resource name" }));
            }
            if !matches!(action, "start" | "stop" | "restart") {
                return (
                    400,
                    json!({ "ok": false, "error": "resource action must be start, stop or restart" }),
                );
            }
            return match admin_op("resource", &[json!(action), json!(name)]) {
                Ok(data) => {
                    note(&format!("resource_{action}"), name.to_string(), "admin resource");
                    (200, json!({ "ok": true, "resource": name, "action": action, "data": data }))
                }
                Err((status, body)) => (status, body),
            };
        }
        if path == "/v1/economy/grant" {
            let Some(player_id) = value.get("playerId").and_then(Value::as_u64) else {
                return (400, json!({ "ok": false, "error": "playerId required" }));
            };
            let amount = value.get("amount").and_then(Value::as_i64).unwrap_or(0);
            if amount == 0 || !(-1_000_000..=1_000_000).contains(&amount) {
                return (
                    400,
                    json!({ "ok": false, "error": "amount must be between -1000000 and 1000000" }),
                );
            }
            let ok = realm.grant(player_id, amount);
            note(
                "economy_grant",
                player_id.to_string(),
                &format!("amount {amount}"),
            );
            return if ok {
                (200, json!({ "ok": true }))
            } else {
                (400, json!({ "ok": false, "error": "that player is not online or the amount is zero" }))
            };
        }
        if path == "/v1/economy/transfer" {
            let from = value.get("from").and_then(Value::as_u64).unwrap_or(0);
            let to = value.get("to").and_then(Value::as_u64).unwrap_or(0);
            let amount = value.get("amount").and_then(Value::as_i64).unwrap_or(0);
            if amount <= 0 || amount > 1_000_000 {
                return (
                    400,
                    json!({ "ok": false, "error": "amount must be between 1 and 1000000" }),
                );
            }
            let ok = realm.transfer(from, to, amount);
            note(
                "economy_transfer",
                format!("{from}->{to}"),
                &format!("amount {amount}"),
            );
            return if ok {
                (200, json!({ "ok": true }))
            } else {
                (400, json!({ "ok": false, "error": "the transfer was refused" }))
            };
        }
    }

    (404, json!({ "ok": false, "error": "not found" }))
}

/// One line of text out of a request: no control characters, not too long.
fn line_from(value: &Value, field: &str, limit: usize) -> String {
    let text = value.get(field).and_then(Value::as_str).unwrap_or("");
    let text: String = text.chars().map(|c| if c.is_control() { ' ' } else { c }).take(limit).collect();
    text.trim().to_string()
}

fn vehicle_remove_id(path: &str) -> Option<u64> {
    path.strip_prefix("/v1/vehicles/")?
        .strip_suffix("/remove")?
        .parse::<u64>()
        .ok()
}

/// Stop, start and restart the shard. The process and its admin listener stay
/// up while the shard is stopped, so the website can start it again.
fn server_lifecycle(action: &str, actor: &str, config: &AdminConfig) -> (u16, Value) {
    use crate::lifecycle;
    let timeout = Duration::from_secs(15);
    match action {
        "restart" => {
            let before = lifecycle::runs();
            if !lifecycle::request_restart() {
                return (
                    409,
                    json!({
                        "ok": false,
                        "state": lifecycle::state().as_str(),
                        "error": "the server is not running",
                    }),
                );
            }
            audit(
                config,
                "server_restart",
                "server".into(),
                &format!("restart requested [{actor}]"),
            );
            let done = lifecycle::wait_new_run(before, timeout);
            let state = lifecycle::state();
            (
                if done { 200 } else { 202 },
                json!({ "ok": true, "state": state.as_str(), "restarted": done }),
            )
        }
        "stop" => {
            if !lifecycle::request_stop() {
                return (
                    409,
                    json!({
                        "ok": false,
                        "state": lifecycle::state().as_str(),
                        "error": "the server is not running",
                    }),
                );
            }
            audit(
                config,
                "server_stop",
                "server".into(),
                &format!("stop requested [{actor}]"),
            );
            let state = lifecycle::wait_stopped(timeout);
            if state == lifecycle::State::Stopped {
                (200, json!({ "ok": true, "state": "stopped" }))
            } else {
                (202, json!({ "ok": true, "state": state.as_str() }))
            }
        }
        "start" => match lifecycle::start(timeout) {
            Ok(started) => {
                audit(
                    config,
                    "server_start",
                    "server".into(),
                    &format!("start requested [{actor}]"),
                );
                (
                    200,
                    json!({
                        "ok": true,
                        "state": lifecycle::state().as_str(),
                        "started": started,
                    }),
                )
            }
            Err(error) => (
                409,
                json!({
                    "ok": false,
                    "state": lifecycle::state().as_str(),
                    "error": error,
                }),
            ),
        },
        _ => (404, json!({ "ok": false, "error": "not found" })),
    }
}

const COMPANION_CHAT_BURST: u32 = 8;
const COMPANION_CHAT_WINDOW: Duration = Duration::from_secs(10);
const COMPANION_SIGNAL_BURST: u32 = 120;
const COMPANION_SIGNAL_WINDOW: Duration = Duration::from_secs(10);
const COMPANION_BODY_LIMIT: usize = 4 * 1024;
const COMPANION_SIGNAL_LIMIT: usize = 48 * 1024;

/// Public and session-authenticated endpoints for the separate companion web
/// client. The admin bearer token is never accepted here. These routes never
/// touch the game process; they read the shared chat log and carry WebRTC
/// voice signals between companion browsers.
fn handle_companion(
    mut request: Request,
    method: Method,
    realm: &dyn Realm,
    session_cache: Option<&Arc<Mutex<auth::SessionCache>>>,
    chat_attempts: &mut HashMap<u64, (Instant, u32)>,
    signal_attempts: &mut HashMap<u64, (Instant, u32)>,
    voice: &mut VoiceRoom,
) {
    let url = request.url().to_string();
    let path = url.split('?').next().unwrap_or("").to_string();

    if method == Method::Get && path == "/v1/companion/status" {
        let players = realm.player_names();
        respond(
            request,
            200,
            json!({
                "ok": true,
                "server": realm.overview().server,
                "playerCount": players.len(),
                "players": players,
            }),
        );
        return;
    }

    if method == Method::Get && path == "/v1/companion/chat" {
        let after = query_param(&url, "after")
            .and_then(|value| value.parse::<u64>().ok())
            .unwrap_or(0);
        let now = realm.overview();
        let (messages, latest_id) = realm.chat_since(after);
        respond(
            request,
            200,
            json!({
                "ok": true,
                "server": now.server,
                "playerCount": now.players,
                "messages": messages,
                "latestId": latest_id,
            }),
        );
        return;
    }

    if method == Method::Get && path == "/v1/companion/voice/config" {
        respond(
            request,
            200,
            json!({
                "ok": true,
                "iceServers": companion::ice_servers(),
                "maxParticipants": companion::MAX_VOICE_PEERS,
                "ttlSeconds": companion::VOICE_TTL_MS / 1_000,
            }),
        );
        return;
    }

    if method == Method::Get && path == "/v1/companion/me" {
        let identity = match companion_auth(&request, session_cache) {
            Ok(identity) => identity,
            Err((status, error)) => {
                respond(request, status, json!({"ok": false, "error": error}));
                return;
            }
        };
        respond(
            request,
            200,
            json!({
                "ok": true,
                "username": identity.username,
                "displayName": identity.display_name,
            }),
        );
        return;
    }

    if method == Method::Post && path == "/v1/companion/chat" {
        let identity = match companion_auth(&request, session_cache) {
            Ok(identity) => identity,
            Err((status, error)) => {
                respond(request, status, json!({"ok": false, "error": error}));
                return;
            }
        };
        let value = match read_companion_json(&mut request, COMPANION_BODY_LIMIT) {
            Ok(value) => value,
            Err((status, error)) => {
                respond(request, status, json!({"ok": false, "error": error}));
                return;
            }
        };
        let text = value.get("text").and_then(Value::as_str).unwrap_or("");
        if !companion_rate_allowed(
            chat_attempts,
            identity.account_id,
            COMPANION_CHAT_BURST,
            COMPANION_CHAT_WINDOW,
        ) {
            respond(
                request,
                429,
                json!({"ok": false, "error": "too many messages; wait a few seconds"}),
            );
            return;
        }
        let entry = realm.chat_post(&identity.display_name, text);
        match entry {
            Some(message) => respond(request, 200, json!({"ok": true, "message": message})),
            None => respond(
                request,
                400,
                json!({"ok": false, "error": "message is empty or too long"}),
            ),
        }
        return;
    }

    if method == Method::Post && path == "/v1/companion/voice/join" {
        let identity = match companion_auth(&request, session_cache) {
            Ok(identity) => identity,
            Err((status, error)) => {
                respond(request, status, json!({"ok": false, "error": error}));
                return;
            }
        };
        let value = match read_companion_json(&mut request, COMPANION_BODY_LIMIT) {
            Ok(value) => value,
            Err((status, error)) => {
                respond(request, status, json!({"ok": false, "error": error}));
                return;
            }
        };
        let conn_id = value.get("connId").and_then(Value::as_str).unwrap_or("");
        let muted = value.get("muted").and_then(Value::as_bool).unwrap_or(false);
        let display = if identity.display_name.trim().is_empty() {
            &identity.username
        } else {
            &identity.display_name
        };
        match voice.join(
            conn_id,
            identity.account_id,
            display,
            muted,
            companion::now_ms(),
        ) {
            Ok(outcome) => respond(
                request,
                200,
                json!({
                    "ok": true,
                    "connId": conn_id,
                    "peers": outcome.peers,
                    "after": outcome.after,
                    "iceServers": companion::ice_servers(),
                    "maxParticipants": companion::MAX_VOICE_PEERS,
                }),
            ),
            Err(error) => {
                let (status, message) = voice_error(error);
                respond(request, status, json!({"ok": false, "error": message}));
            }
        }
        return;
    }

    if method == Method::Get && path == "/v1/companion/voice/poll" {
        let identity = match companion_auth(&request, session_cache) {
            Ok(identity) => identity,
            Err((status, error)) => {
                respond(request, status, json!({"ok": false, "error": error}));
                return;
            }
        };
        let conn_id = query_param(&url, "connId").unwrap_or_default();
        let after = query_param(&url, "after")
            .and_then(|value| value.parse::<u64>().ok())
            .unwrap_or(0);
        match voice.poll(&conn_id, identity.account_id, after, companion::now_ms()) {
            Ok(outcome) => respond(
                request,
                200,
                json!({
                    "ok": true,
                    "peers": outcome.peers,
                    "signals": outcome.signals,
                    "after": outcome.after,
                }),
            ),
            Err(error) => {
                let (status, message) = voice_error(error);
                respond(request, status, json!({"ok": false, "error": message}));
            }
        }
        return;
    }

    if method == Method::Post && path == "/v1/companion/voice/update" {
        let identity = match companion_auth(&request, session_cache) {
            Ok(identity) => identity,
            Err((status, error)) => {
                respond(request, status, json!({"ok": false, "error": error}));
                return;
            }
        };
        let value = match read_companion_json(&mut request, COMPANION_BODY_LIMIT) {
            Ok(value) => value,
            Err((status, error)) => {
                respond(request, status, json!({"ok": false, "error": error}));
                return;
            }
        };
        let conn_id = value.get("connId").and_then(Value::as_str).unwrap_or("");
        let muted = value.get("muted").and_then(Value::as_bool).unwrap_or(false);
        match voice.set_muted(conn_id, identity.account_id, muted, companion::now_ms()) {
            Ok(()) => respond(request, 200, json!({"ok": true, "muted": muted})),
            Err(error) => {
                let (status, message) = voice_error(error);
                respond(request, status, json!({"ok": false, "error": message}));
            }
        }
        return;
    }

    if method == Method::Post && path == "/v1/companion/voice/signal" {
        let identity = match companion_auth(&request, session_cache) {
            Ok(identity) => identity,
            Err((status, error)) => {
                respond(request, status, json!({"ok": false, "error": error}));
                return;
            }
        };
        if !companion_rate_allowed(
            signal_attempts,
            identity.account_id,
            COMPANION_SIGNAL_BURST,
            COMPANION_SIGNAL_WINDOW,
        ) {
            respond(
                request,
                429,
                json!({"ok": false, "error": "too many voice signals; wait a second"}),
            );
            return;
        }
        let value = match read_companion_json(&mut request, COMPANION_SIGNAL_LIMIT) {
            Ok(value) => value,
            Err((status, error)) => {
                respond(request, status, json!({"ok": false, "error": error}));
                return;
            }
        };
        let conn_id = value.get("connId").and_then(Value::as_str).unwrap_or("");
        let to = value.get("to").and_then(Value::as_str).unwrap_or("");
        let kind = value.get("kind").and_then(Value::as_str).unwrap_or("");
        let Some(data) = value.get("data").cloned() else {
            respond(
                request,
                400,
                json!({"ok": false, "error": "invalid voice signal"}),
            );
            return;
        };
        match voice.signal(
            conn_id,
            identity.account_id,
            to,
            kind,
            data,
            companion::now_ms(),
        ) {
            Ok(id) => respond(request, 200, json!({"ok": true, "id": id})),
            Err(VoiceError::NotFound) => respond(
                request,
                404,
                json!({"ok": false, "error": "voice peer has left"}),
            ),
            Err(error) => {
                let (status, message) = voice_error(error);
                respond(request, status, json!({"ok": false, "error": message}));
            }
        }
        return;
    }

    if method == Method::Post && path == "/v1/companion/voice/leave" {
        let identity = match companion_auth(&request, session_cache) {
            Ok(identity) => identity,
            Err((status, error)) => {
                respond(request, status, json!({"ok": false, "error": error}));
                return;
            }
        };
        let value = match read_companion_json(&mut request, COMPANION_BODY_LIMIT) {
            Ok(value) => value,
            Err((status, error)) => {
                respond(request, status, json!({"ok": false, "error": error}));
                return;
            }
        };
        let conn_id = value.get("connId").and_then(Value::as_str).unwrap_or("");
        voice.leave(conn_id, identity.account_id);
        respond(request, 200, json!({"ok": true}));
        return;
    }

    respond(
        request,
        404,
        json!({"ok": false, "error": "not found"}),
    );
}

fn companion_auth(
    request: &Request,
    session_cache: Option<&Arc<Mutex<auth::SessionCache>>>,
) -> Result<auth::Identity, (u16, String)> {
    let Some(cache) = session_cache else {
        return Err((
            503,
            "account storage is not configured".to_string(),
        ));
    };
    let Some(token) = bearer_token(request) else {
        return Err((401, "sign in to use this feature".to_string()));
    };
    cache
        .lock()
        .verify(&token)
        .map_err(|error| (error.status(), error.message()))
}

fn read_companion_json(
    request: &mut Request,
    limit: usize,
) -> Result<Value, (u16, &'static str)> {
    let mut body = String::new();
    request
        .as_reader()
        .take(limit as u64 + 1)
        .read_to_string(&mut body)
        .map_err(|_| (400, "invalid body"))?;
    if body.len() > limit {
        return Err((413, "request is too large"));
    }
    if body.trim().is_empty() {
        return Ok(json!({}));
    }
    serde_json::from_str(&body).map_err(|_| (400, "invalid json"))
}

fn companion_rate_allowed(
    attempts: &mut HashMap<u64, (Instant, u32)>,
    account_id: u64,
    burst: u32,
    window: Duration,
) -> bool {
    let now = Instant::now();
    make_room(attempts);
    let entry = attempts.entry(account_id).or_insert((now, 0));
    if now.duration_since(entry.0) >= window {
        *entry = (now, 0);
    }
    entry.1 += 1;
    entry.1 <= burst
}

fn voice_error(error: VoiceError) -> (u16, &'static str) {
    match error {
        VoiceError::Invalid => (400, "invalid voice request"),
        VoiceError::NotFound => (410, "voice session ended"),
        VoiceError::AlreadyJoined => (
            409,
            "voice is already open in another tab or still closing; wait a few seconds",
        ),
        VoiceError::Full => (409, "the voice room is full"),
        VoiceError::TooLarge => (413, "voice signal is too large"),
    }
}

fn query_param(url: &str, key: &str) -> Option<String> {
    let (_, query) = url.split_once('?')?;
    query.split('&').find_map(|pair| {
        let (name, value) = pair.split_once('=')?;
        (name == key).then(|| value.to_string())
    })
}

fn request_authorized(request: &Request, token: &str) -> bool {
    request.headers().iter().any(|header| {
        header.field.equiv("Authorization")
            && header
                .value
                .as_str()
                .strip_prefix("Bearer ")
                .is_some_and(|got| secret_eq(got, token))
    })
}

/// Makes room in an attempt map once it holds more than 4096 clients: entries
/// older than a minute go first, then only the oldest live entry. A flood of
/// fresh addresses must not reset another client's budget.
fn make_room<K: Eq + std::hash::Hash + Clone>(attempts: &mut HashMap<K, (Instant, u32)>) {
    if attempts.len() <= 4096 {
        return;
    }
    attempts.retain(|_, (since, _)| since.elapsed().as_secs() < 60);
    if attempts.len() > 4096 {
        if let Some(oldest) = attempts
            .iter()
            .min_by_key(|(_, (since, _))| *since)
            .map(|(key, _)| key.clone())
        {
            attempts.remove(&oldest);
        }
    }
}

fn read_admin_json(request: &mut Request, read_body: bool) -> Result<Value, (u16, &'static str)> {
    const ADMIN_BODY_LIMIT: usize = 64 * 1024;
    let mut body = String::new();
    if read_body {
        let mut limited = request.as_reader().take(ADMIN_BODY_LIMIT as u64 + 1);
        if limited.read_to_string(&mut body).is_err() {
            return Err((400, "invalid body"));
        }
        if body.len() > ADMIN_BODY_LIMIT {
            return Err((413, "request is too large"));
        }
    }
    if body.trim().is_empty() {
        return Ok(json!({}));
    }
    serde_json::from_str(&body).map_err(|_| (400, "invalid json"))
}

fn player_action_id(path: &str, action: &str) -> Option<u64> {
    path.strip_prefix("/v1/players/")
        .and_then(|rest| rest.strip_suffix(action))
        .and_then(|id| id.parse::<u64>().ok())
}

/// The session behind a request: a bearer token, or the cookie of a page of leonidamp.org (docs/ACCOUNTS.md). A browser adds
/// that cookie to every request, also to one that a foreign page causes, so it only counts together with a header that a
/// foreign page cannot send.
fn bearer_token(request: &Request) -> Option<String> {
    let header = |name: &'static str| {
        request
            .headers()
            .iter()
            .find(|header| header.field.equiv(name))
            .map(|header| header.value.as_str().trim())
    };
    session_of(header("Authorization"), header("Cookie"), header("X-LeonidaMP"), header("Sec-Fetch-Site"))
}

fn session_of(authorization: Option<&str>, cookies: Option<&str>, ours: Option<&str>, fetch_site: Option<&str>) -> Option<String> {
    if let Some(token) = authorization.and_then(|value| value.strip_prefix("Bearer ")) {
        return Some(token.trim().to_string()).filter(|token| !token.is_empty());
    }
    if ours.is_none_or(str::is_empty) || !fetch_site.is_none_or(|site| matches!(site, "same-origin" | "none")) {
        return None;
    }
    cookies?
        .split(';')
        .filter_map(|cookie| cookie.trim().split_once('='))
        .find(|(name, _)| matches!(*name, "__Host-lmp" | "lmp"))
        .map(|(_, token)| token.to_string())
        .filter(|token| !token.is_empty())
}

/// The client address used for per-IP attempt budgets. The admin listener is
/// loopback-only; nginx supplies the real address in X-Real-IP.
fn client_ip(request: &Request) -> String {
    request
        .headers()
        .iter()
        .find(|header| header.field.equiv("X-Real-IP"))
        .map(|header| header.value.as_str().to_string())
        .or_else(|| {
            request
                .remote_addr()
                .map(|address| address.ip().to_string())
        })
        .unwrap_or_else(|| "unknown".to_string())
}

/// True while the client has fewer than 20 failed owner authentications this
/// minute. A valid owner session is never counted, so the console can poll.
fn attempt_budget_open(attempts: &mut HashMap<String, (Instant, u32)>, client: &str) -> bool {
    let now = Instant::now();
    make_room(attempts);
    match attempts.get(client) {
        Some(&(since, count)) => now.duration_since(since).as_secs() >= 60 || count < 20,
        None => true,
    }
}

fn note_failed_attempt(attempts: &mut HashMap<String, (Instant, u32)>, client: &str) {
    let now = Instant::now();
    make_room(attempts);
    let entry = attempts.entry(client.to_string()).or_insert((now, 0));
    if now.duration_since(entry.0).as_secs() >= 60 {
        *entry = (now, 0);
    }
    entry.1 += 1;
}

/// Twenty account requests per minute per client address. The game server's
/// auth port is loopback-only; nginx supplies the real address in X-Real-IP.
fn auth_allowed(attempts: &mut HashMap<String, (Instant, u32)>, client: &str) -> bool {
    let now = Instant::now();
    make_room(attempts);
    let entry = attempts.entry(client.to_string()).or_insert((now, 0));
    if now.duration_since(entry.0).as_secs() >= 60 {
        *entry = (now, 0);
    }
    entry.1 += 1;
    entry.1 <= 20
}

/// What a player who is kicked through the admin API reads: that an administrator did it, and the reason if one was
/// given. The game tells a kick from a ban or a lost connection by the first words (`mod/eagle-eye-kick.hpp`).
fn kick_text(reason: &str) -> String {
    let reason = reason.trim();
    if reason.is_empty() || reason == NO_REASON {
        "kicked by a server administrator".to_string()
    } else {
        format!("kicked by a server administrator: {reason}")
    }
}

const NO_REASON: &str = "admin action";

fn reason_from(value: &Value) -> String {
    value
        .get("reason")
        .and_then(Value::as_str)
        .unwrap_or(NO_REASON)
        .chars()
        .filter(|c| !c.is_control())
        .take(200)
        .collect()
}

fn respond(request: Request, status: u16, value: Value) {
    let body = value.to_string();
    let content_type =
        Header::from_bytes(&b"Content-Type"[..], &b"application/json"[..]).expect("static header");
    let cache = Header::from_bytes(&b"Cache-Control"[..], &b"no-store"[..]).expect("static header");
    let nosniff = Header::from_bytes(&b"X-Content-Type-Options"[..], &b"nosniff"[..])
        .expect("static header");
    let response = Response::from_string(body)
        .with_status_code(status)
        .with_header(content_type)
        .with_header(cache)
        .with_header(nosniff);
    let _ = request.respond(response);
}

/// The newest entries, oldest first. Only the end of the file is read: it
/// grows for ever, and the Owners page asks every few seconds.
pub fn audit_entries(path: &std::path::Path, limit: usize) -> Vec<Value> {
    const END: u64 = 1024 * 1024;
    let mut bytes = Vec::new();
    if let Ok(mut file) = std::fs::File::open(path) {
        let size = file.metadata().map_or(0, |about| about.len());
        let _ = file.seek(SeekFrom::Start(size.saturating_sub(END)));
        let _ = file.read_to_end(&mut bytes);
    }
    let text = String::from_utf8_lossy(&bytes);
    let mut entries: Vec<Value> = text
        .lines()
        .rev()
        .take(limit)
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect();
    entries.reverse();
    entries
}

fn audit(config: &AdminConfig, action: &str, target: String, reason: &str) {
    let line = format!("admin {}: {target} ({reason})", action.replace('_', " "));
    println!("{}", roster::clean_log(&line.replace(|c: char| c.is_control(), " ")));
    let entry = AuditEntry {
        timestamp_ms: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0),
        action: action.to_string(),
        target,
        reason: reason.to_string(),
    };
    if let Some(parent) = config.audit_path.parent() {
        let _ = create_dir_all(parent);
    }
    if let Ok(line) = serde_json::to_string(&entry) {
        if let Ok(mut file) = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&config.audit_path)
        {
            let _ = writeln!(file, "{line}");
        }
    }
}

/// Constant-time comparison of a presented secret with the expected one (no early exit on the first
/// differing byte, so response timing does not reveal how much of a guess was right).
fn secret_eq(got: &str, expected: &str) -> bool {
    let (a, b) = (got.as_bytes(), expected.as_bytes());
    let mut diff = (a.len() ^ b.len()) as u8 | u8::from(a.len() != b.len());
    for i in 0..a.len().max(b.len()) {
        diff |= a.get(i).copied().unwrap_or(0) ^ b.get(i).copied().unwrap_or(0xff);
    }
    diff == 0
}
