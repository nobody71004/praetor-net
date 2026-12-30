//! Protocol 9 features of the reference game server: every player's full appearance, player
//! versus player damage checked by the server, and Lua/JavaScript resources.
//!
//! Each server keeps its own `Core`; this module only needs the small `World`
//! view of it and returns the messages to send as `Out`. Everything it does is
//! logged with the `ext` target so a session can be followed from the log.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use pnet_script::{CommandInfo, Host, Level, Runtime, ScriptFile, Side, Value};
use serde::{Deserialize, Serialize};
use tracing::{debug, info, warn};

use crate::protocol::{
    fnv1a64, Appearance, ClientEvent, ClientMessage, DamageReport, Quat, ServerMessage, Vec3, VehicleSnapshot,
    WorldEvent, WorldSnapshot, FLAG_DEAD, MAX_APPEARANCE_ITEMS, MAX_CLIENT_SCRIPT_BYTES, MAX_RESOURCE_NAME,
    MAX_SCRIPT_EVENT_NAME, MAX_SCRIPT_PAYLOAD, RESOURCE_CHUNK_BYTES,
};

#[path = "mapkit.rs"]
pub mod mapkit;
use mapkit::{MapCall, MapKit, MapNews, Spot, MAP_EVENT};
#[path = "multimap.rs"]
pub mod multimap;
use multimap::{Maps, MapsCall, MapsNews, MAPS_EVENT};
#[path = "carlooks.rs"]
pub mod carlooks;
use carlooks::{CarLooks, VEHICLE_LOOKS_EVENT, VEHICLE_LOOK_EVENT};
#[path = "npcabout.rs"]
pub mod npcabout;
use npcabout::{NpcAbout, NPC_ABOUT_EVENT, NPC_WHO_EVENT};
#[path = "hotreload.rs"]
pub mod hotreload;
use hotreload::Watcher;

/// The admin menu's request event (Eagle Eye, admins only). Its payload is a
/// JSON array `[request_id, "op", ...args]`; the answer goes only to the
/// sender as `ADMIN_REPLY_EVENT`: `{"id":N,"ok":true,"data":...}` or
/// `{"id":N,"ok":false,"error":"..."}`. Every answer fits one script-event
/// payload (`MAX_SCRIPT_PAYLOAD` bytes). The server stays authoritative: the
/// client asks, the core decides, and every accepted or refused request is
/// logged with the admin's player id and name.
pub const ADMIN_EVENT: &str = "leonida:admin";
pub const ADMIN_REPLY_EVENT: &str = "leonida:admin:reply";
/// `{"rights": bits, "changed": bool}` to one player: see `rights`.
pub const ADMIN_RIGHTS_EVENT: &str = "leonida:admin:rights";
/// To a player an admin takes to himself: `{"x":..,"y":..,"z":..,"by":"name"}`.
pub const ADMIN_BRING_EVENT: &str = "leonida:admin:bring";
/// Rows per page of the admin player list (an answer must fit 760 bytes).
pub const ADMIN_PAGE: usize = 8;
/// Rows per page of the admin vehicle list.
pub const ADMIN_VEHICLE_PAGE: usize = 6;
const ADMIN_BUCKET: f32 = 40.0;
const ADMIN_REFILL_PER_SEC: f32 = 20.0;
/// Largest single money grant the admin menu may ask for.
pub const ADMIN_MAX_GRANT: i64 = 1_000_000;

/// What an admin may do. The menu in the game, the admin API and the Owners
/// page of the website all check these.
pub mod rights {
    /// The F4 menu in the game, with Eagle Eye's tools: fly, teleport, spawn.
    pub const TOOLS: u16 = 1;
    /// Kick and ban.
    pub const PLAYERS: u16 = 1 << 1;
    /// The allowlist, and blocked names.
    pub const JOINS: u16 = 1 << 2;
    pub const MONEY: u16 = 1 << 3;
    pub const VEHICLES: u16 = 1 << 4;
    /// Time and weather, and which maps stand in the city.
    pub const WORLD: u16 = 1 << 5;
    pub const RESOURCES: u16 = 1 << 6;
    /// Restart, stop and start the server.
    pub const POWER: u16 = 1 << 7;
    /// Sign in on the Owners page of the website.
    pub const CONSOLE: u16 = 1 << 8;
    /// The server log and the list of what admins did.
    pub const LOGS: u16 = 1 << 9;
    /// Add, change and remove admins.
    pub const ADMINS: u16 = 1 << 10;

    /// What `--admins` always gave: everything in the game.
    pub const IN_GAME: u16 = 0xff;
    pub const ALL: u16 = 0x7ff;

    /// The right an operation of the admin menu needs. `None`: any admin.
    pub fn needed(op: &str) -> Option<u16> {
        Some(match op {
            "where" => TOOLS,
            "kick" | "ban" | "bring" | "announce" => PLAYERS,
            "allow" | "block" | "allowlist" => JOINS,
            "grant" => MONEY,
            "spawn_vehicle" | "remove_vehicle" | "tidy_vehicles" => VEHICLES,
            "set_time" | "set_weather" | "hold_time" | "hold_weather" => WORLD,
            "resource" => RESOURCES,
            "restart" | "stop" => POWER,
            _ => return None,
        })
    }
}

/// What an admin holds of the world: a clock that stands, a weather that stays
/// (`hold_time`, `hold_weather`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct WorldHold {
    pub clock: bool,
    pub weather: bool,
}

/// What the extensions see of one player in the server's core.
#[derive(Clone, Debug)]
pub struct WorldPlayer {
    pub id: u64,
    pub name: String,
    /// The account that somebody has signed in with. 0: none.
    pub account: u64,
    /// Has any of the rights in the game.
    pub admin: bool,
    /// `rights`.
    pub rights: u16,
    pub position: Vec3,
    pub health: f32,
    pub flags: u32,
}

/// One row of the admin menu's player list, as the core sees it.
#[derive(Clone, Debug, Default)]
pub struct AdminPlayer {
    pub id: u64,
    pub name: String,
    pub admin: bool,
    pub health: f32,
    pub armor: f32,
    pub vehicle: u64,
    pub seat: u8,
    pub balance: i64,
}

/// The server core, as the extensions use it.
/// Where a vehicle that nobody drives is now, by the game that moves it
/// (`VEHICLE_MOVED_EVENT`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct EmptyMove {
    pub vehicle: u64,
    /// The number of this state, as the states of a driver have one.
    pub seq: u32,
    pub position: Vec3,
    pub rotation: Quat,
    pub velocity: Vec3,
}

pub trait World {
    /// A copy of everybody. It costs a millisecond on a full server, so use
    /// `player` for one of them.
    fn players(&self) -> Vec<WorldPlayer>;
    fn player(&self, id: u64) -> Option<WorldPlayer>;
    /// Where everybody is and what they sit in, for the map: no names, no
    /// rights, so it is cheap for a full server too.
    fn spots(&self, each: &mut dyn FnMut(Spot)) {
        for player in self.players() {
            each(Spot { id: player.id, position: player.position, ..Spot::default() });
        }
    }
    fn spot(&self, id: u64) -> Option<Spot> {
        let mut found = None;
        self.spots(&mut |spot| {
            if spot.id == id {
                found = Some(spot);
            }
        });
        found
    }
    fn kick(&mut self, player: u64, reason: &str);
    /// The player's own game deleted a vehicle it had claimed.
    fn discard_vehicle(&mut self, _player: u64, _vehicle: u64) -> Result<(), &'static str> {
        Err("vehicles are not handled here")
    }
    /// The player's own game reports damage to a vehicle it runs.
    fn vehicle_damage(&mut self, _player: u64, _vehicle: u64, _flags: u32, _health: f32) -> Result<(), &'static str> {
        Err("vehicles are not handled here")
    }
    /// The player's own game moves a vehicle that nobody drives.
    fn vehicle_moved(&mut self, _player: u64, _moved: &EmptyMove) -> Result<(), &'static str> {
        Err("vehicles are not handled here")
    }
    /// The player fights, aims at or ran into these shared NPCs: they move to
    /// its game. Returns how many moved.
    fn npc_engage(&mut self, _player: u64, _ids: &[u32]) -> Result<usize, &'static str> {
        Err("NPCs are not handled here")
    }
    /// The player whose game runs this one of the shared people and cars.
    fn npc_owner(&self, _id: u32) -> Option<u64> {
        None
    }
    // ---- Admin menu (`ADMIN_EVENT`). Only called after the admin flag check.
    /// Server name for the overview.
    fn admin_server_name(&self) -> String {
        String::new()
    }
    /// Everybody online, with the fields the admin menu shows.
    fn admin_players(&self) -> Vec<AdminPlayer> {
        self.players()
            .into_iter()
            .map(|p| AdminPlayer {
                id: p.id,
                name: p.name,
                admin: p.admin,
                health: p.health,
                ..Default::default()
            })
            .collect()
    }
    /// Ban an online player (the core also removes them from the world).
    fn admin_ban(&mut self, _player: u64) -> bool {
        false
    }
    /// Allowlist / blocklist by player name.
    /// This player's game will say in a moment that he stands here: an admin
    /// takes him there.
    fn admin_expect_at(&mut self, _player: u64, _at: Vec3) {}
    fn admin_allow(&mut self, _name: &str) -> bool {
        false
    }
    fn admin_block(&mut self, _name: &str) -> bool {
        false
    }
    /// Join policy: only allowlisted names may join.
    fn admin_allowlist(&self) -> bool {
        false
    }
    fn admin_set_allowlist(&mut self, _on: bool) {}
    /// Server-authoritative world time and weather.
    fn admin_world(&self) -> WorldSnapshot {
        WorldSnapshot::default()
    }
    fn admin_set_time(&mut self, _hour: u32, _minute: u32) -> bool {
        false
    }
    fn admin_set_weather(&mut self, _weather: u8) -> bool {
        false
    }
    fn admin_held(&self) -> WorldHold {
        WorldHold::default()
    }
    fn admin_hold(&mut self, _hold: WorldHold) -> bool {
        false
    }
    /// Every vehicle on the server.
    fn admin_vehicles(&self) -> Vec<VehicleSnapshot> {
        Vec::new()
    }
    /// Spawn a server-owned vehicle (it belongs to nobody and stays until an
    /// admin removes it).
    fn admin_spawn_vehicle(&mut self, _model: u64, _at: Vec3) -> Option<VehicleSnapshot> {
        None
    }
    /// Put a vehicle of this admin's at a place, for everybody; `yaw` in
    /// degrees. Unless `keep`, their empty ones from before go.
    fn admin_spawn_vehicle_here(
        &mut self,
        _by: u64,
        _model: u64,
        _at: Vec3,
        _yaw: f32,
        _keep: bool,
    ) -> Option<VehicleSnapshot> {
        None
    }
    /// Take this admin's empty vehicles from `admin_spawn_vehicle_here` away;
    /// how many that were.
    fn admin_tidy_vehicles(&mut self, _by: u64) -> usize {
        0
    }
    /// Take any vehicle off the server; its occupants end up on foot.
    fn admin_remove_vehicle(&mut self, _vehicle: u64) -> bool {
        false
    }
    /// Add or remove money from an online player's balance.
    fn admin_grant(&mut self, _player: u64, _amount: i64) -> bool {
        false
    }
    /// Server tick counter and the number of shared NPCs.
    fn admin_tick(&self) -> u64 {
        0
    }
    fn admin_npcs(&self) -> usize {
        0
    }
    /// Rebuild the whole shard: everyone is disconnected and a fresh world
    /// starts. Servers that cannot restart themselves return false.
    fn admin_restart(&mut self) -> bool {
        false
    }
    /// Stop the shard and wait for a later start.
    fn admin_stop(&mut self) -> bool {
        false
    }
}

/// Sent by the game client (0.10.2) when the freeroam menu took away a vehicle
/// it had spawned: `[vehicle id]`. The server answers it itself; scripts never
/// see it. Older servers ignore it and drop the empty vehicle after ten minutes.
pub const VEHICLE_REMOVE_EVENT: &str = "leonida:vehicle:remove";
/// Sent by the game client (0.10.2) when a vehicle it drove last is damaged
/// with nobody at the wheel: `[vehicle id, damage bits, health]`. While it
/// drives, the same goes with its position. The server answers it itself.
pub const VEHICLE_DAMAGE_EVENT: &str = "leonida:vehicle:damage";
/// Sent by the game client (0.13.0) that moves a vehicle nobody drives: its
/// player's own car pushes it, or it rolls on after he jumped out. `[vehicle
/// id, number, x, y, z, qx, qy, qz, qw, vx, vy, vz]` up to 15 times a second,
/// the last one without speed. Older servers pass it to the scripts, which
/// ignore it.
pub const VEHICLE_MOVED_EVENT: &str = "leonida:vehicle:moved";
/// Sent by the game client (0.14.3) when its player is out of his car though he
/// did not press the key for it, or dies at the wheel. Only for this server's
/// log: whoever is thrown out of his car asks its owner why. `[dead, seconds at
/// the wheel, why, vehicle id, x, y, z, speed, engine, body, health, wanted
/// level, the story's border, what else was true, killed by what]`. Older
/// servers pass it to the scripts, which ignore it.
pub const DRIVER_OUT_EVENT: &str = "leonida:driver:out";
/// Sent by the game client (0.10.3) when its player fights, aims at or runs
/// into NPCs another player's game runs: `[npc id, ...]` (at most 16). The
/// server moves them to that player's game, so the hits land and the NPC
/// reacts. Older servers pass it to the scripts, which ignore it.
pub const NPC_ENGAGE_EVENT: &str = "leonida:npc:engage";

/// A message the server should send.
#[derive(Clone, Debug)]
pub enum Out {
    To(u64, ServerMessage),
    All(ServerMessage),
    /// Everyone except this player.
    Others(u64, ServerMessage),
}

#[derive(Clone, Debug)]
pub struct ExtConfig {
    /// JSON file with every character's appearance (by character name).
    pub appearance_store: Option<PathBuf>,
    /// Folder of resources (one sub-folder each, with `resource.json`).
    pub resources_dir: Option<PathBuf>,
    /// Folder for the resources' saved key/value data.
    pub resource_data_dir: Option<PathBuf>,
    /// A resource whose files change starts again by itself.
    pub hot_reload: bool,
    /// Player versus player damage on or off.
    pub pvp: bool,
    /// The caller sends each look to the players who can see its owner (the
    /// cluster gateway): a join does not list everybody else's.
    pub looks_by_interest: bool,
    /// What admins do in the game is written here too.
    pub audit_log: Option<PathBuf>,
    /// Markers of players and who sees them.
    pub map: mapkit::MapConfig,
    /// Other maps than the game's own.
    pub multimap: multimap::MultimapConfig,
}

impl Default for ExtConfig {
    fn default() -> Self {
        Self {
            appearance_store: None,
            resources_dir: None,
            resource_data_dir: None,
            hot_reload: false,
            pvp: true,
            looks_by_interest: false,
            audit_log: None,
            map: mapkit::MapConfig::default(),
            multimap: multimap::MultimapConfig::default(),
        }
    }
}

/// `resource.json`.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct ResourceManifest {
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub server_scripts: Vec<String>,
    #[serde(default)]
    pub client_scripts: Vec<String>,
}

#[derive(Clone, Debug)]
struct LoadedResource {
    name: String,
    server: Vec<ScriptFile>,
    client: Vec<ScriptFile>,
}

/// Server-side damage rules.
const MAX_HIT_AMOUNT: f32 = 200.0;
const MELEE_RANGE: f32 = 6.0;
const WEAPON_RANGE: f32 = 350.0;
/// How far the reported attacker/victim positions may be from what the server
/// last heard (latency, interpolation).
const POSITION_SLACK: f32 = 12.0;
const HIT_BUCKET: f32 = 20.0;
const HIT_REFILL_PER_SEC: f32 = 15.0;
const MELEE_BUCKET: f32 = 3.0;
const MELEE_REFILL_PER_SEC: f32 = 2.5;
const APPEARANCE_BUCKET: f32 = 4.0;
const APPEARANCE_REFILL_PER_SEC: f32 = 0.4;
const SCRIPT_EVENT_BUCKET: f32 = 60.0;
/// So many reports of drivers who are out of their cars at once, and one more
/// every ten seconds.
const DRIVER_OUT_BUCKET: f32 = 6.0;
const DRIVER_OUT_REFILL_PER_SEC: f32 = 0.1;
const SCRIPT_EVENT_REFILL_PER_SEC: f32 = 40.0;
/// A pushed car says where it is up to 15 times a second, and it may push a
/// second one.
const EMPTY_MOVE_BUCKET: f32 = 60.0;
const EMPTY_MOVE_REFILL_PER_SEC: f32 = 32.0;
const SAVE_EVERY: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, Debug)]
struct Bucket {
    tokens: f32,
    at: Instant,
}

impl Bucket {
    fn new(capacity: f32) -> Self {
        Self {
            tokens: capacity,
            at: Instant::now(),
        }
    }

    fn take(&mut self, capacity: f32, refill_per_sec: f32) -> bool {
        let now = Instant::now();
        let elapsed = now.duration_since(self.at).as_secs_f32();
        self.at = now;
        self.tokens = (self.tokens + elapsed * refill_per_sec).min(capacity);
        if self.tokens >= 1.0 {
            self.tokens -= 1.0;
            true
        } else {
            false
        }
    }
}

#[derive(Default)]
struct Limits {
    hits: HashMap<u64, Bucket>,
    melee: HashMap<u64, Bucket>,
    appearance: HashMap<u64, Bucket>,
    script: HashMap<u64, Bucket>,
    moves: HashMap<u64, Bucket>,
    cars: HashMap<u64, Bucket>,
    npcs: HashMap<u64, Bucket>,
    drivers: HashMap<u64, Bucket>,
    admin: HashMap<u64, Bucket>,
}

impl Limits {
    fn allow(map: &mut HashMap<u64, Bucket>, player: u64, capacity: f32, refill: f32) -> bool {
        map.entry(player).or_insert_with(|| Bucket::new(capacity)).take(capacity, refill)
    }

    fn forget(&mut self, player: u64) {
        self.hits.remove(&player);
        self.melee.remove(&player);
        self.appearance.remove(&player);
        self.script.remove(&player);
        self.moves.remove(&player);
        self.cars.remove(&player);
        self.npcs.remove(&player);
        self.drivers.remove(&player);
        self.admin.remove(&player);
    }
}

#[derive(Default)]
struct KeyValues {
    dir: Option<PathBuf>,
    data: BTreeMap<String, BTreeMap<String, Value>>,
    loaded: std::collections::BTreeSet<String>,
    dirty: std::collections::BTreeSet<String>,
    last_save: Option<Instant>,
}

impl KeyValues {
    fn save_if_due(&mut self) {
        if self.dirty.is_empty() {
            return;
        }
        if self.last_save.map(|at| at.elapsed() >= SAVE_EVERY).unwrap_or(true) {
            self.save();
        }
    }

    fn file(&self, resource: &str) -> Option<PathBuf> {
        self.dir.as_ref().map(|dir| dir.join(format!("{resource}.json")))
    }

    fn load(&mut self, resource: &str) {
        if !self.loaded.insert(resource.to_string()) {
            return;
        }
        let Some(path) = self.file(resource) else {
            return;
        };
        if let Ok(text) = fs::read_to_string(&path) {
            match serde_json::from_str::<BTreeMap<String, Value>>(&text) {
                Ok(map) => {
                    self.data.insert(resource.to_string(), map);
                }
                Err(error) => warn!(target: "ext", "{}: {error}; starting empty", path.display()),
            }
        }
    }

    fn get(&mut self, resource: &str, key: &str) -> Value {
        self.load(resource);
        self.data
            .get(resource)
            .and_then(|map| map.get(key))
            .cloned()
            .unwrap_or(Value::Null)
    }

    fn set(&mut self, resource: &str, key: &str, value: Value) {
        self.load(resource);
        let map = self.data.entry(resource.to_string()).or_default();
        if value.is_null() {
            map.remove(key);
        } else {
            map.insert(key.to_string(), value);
        }
        self.dirty.insert(resource.to_string());
    }

    fn save(&mut self) {
        self.last_save = Some(Instant::now());
        for resource in std::mem::take(&mut self.dirty) {
            let Some(path) = self.file(&resource) else {
                continue;
            };
            if let Some(dir) = path.parent() {
                let _ = fs::create_dir_all(dir);
            }
            let map = self.data.get(&resource).cloned().unwrap_or_default();
            let text = serde_json::to_string_pretty(&map).unwrap_or_else(|_| "{}".into());
            let temp = path.with_extension("json.tmp");
            if let Err(error) = fs::write(&temp, text).and_then(|_| fs::rename(&temp, &path)) {
                warn!(target: "ext", "{}: {error}", path.display());
            }
        }
    }
}

/// How old positions may be for a script that runs while the server goes on.
const WORLD_FRESH: Duration = Duration::from_millis(50);
/// How long a script waits for the server to answer a question about the world.
const WORLD_ANSWER_WAIT: Duration = Duration::from_secs(2);
/// How long the server waits for the scripts where it needs their answer.
const SCRIPT_ANSWER_WAIT: Duration = Duration::from_secs(10);
/// Client events are refused while this many jobs wait for the script thread.
const MAX_SCRIPT_BACKLOG: usize = 10_000;

/// The host the server's scripts run against, on the script thread. Names come
/// from the roster, which the server keeps up to date; positions, health and
/// admin rights are asked from the server when a script wants them.
struct ServerHost<'a> {
    roster: &'a mut BTreeMap<u64, WorldPlayer>,
    roster_at: &'a mut Option<Instant>,
    link: &'a WorldLink,
    /// The server waits for this job, so it answers at once and exactly.
    awaited: bool,
    commands_changed: bool,
    out: &'a mut Vec<Out>,
    kicks: &'a mut Vec<(u64, String)>,
    maps: &'a mut Vec<MapCall>,
    goes: &'a mut Vec<MapsCall>,
    places: &'a SeenMaps,
    kvp: &'a mut KeyValues,
    appearances: &'a HashMap<u64, Appearance>,
}

/// A request to the script thread.
enum Request {
    /// Only reads the files; the answer is in `started`.
    Check(String, Vec<ScriptFile>),
    Start(String, Vec<ScriptFile>),
    Stop(String),
    StopAll,
    Emit(String, Vec<Value>),
    Net(String, Option<u64>, Vec<Value>),
    Command(u64, String, String),
    Tick,
    SaveData,
}

/// What the server sends to the script thread. One queue, so a script hears
/// about a player only after the roster has them.
enum ToScripts {
    Job { id: u64, awaited: bool, request: Request },
    /// Everybody and their appearances, before a resource starts.
    World(Vec<WorldPlayer>, HashMap<u64, Appearance>),
    Joined(WorldPlayer),
    Left(u64),
    Look(u64, Appearance),
    Places(SeenMaps),
}

/// The other maps, as `maps.list()` has them, and what has a name on each (`maps.places`).
type SeenMaps = (Value, Value);

/// What the script thread sends back.
enum FromScripts {
    /// A script wants positions, health or admin rights.
    AskPlayer(u64),
    AskPlayers,
    Done(u64, Reply),
}

/// The server's answer to `AskPlayer` and `AskPlayers`.
enum Seen {
    One(u64, Option<WorldPlayer>),
    All(Vec<WorldPlayer>),
}

/// The script thread's end of the questions about the world.
struct WorldLink {
    ask: mpsc::Sender<FromScripts>,
    seen: mpsc::Receiver<Seen>,
}

#[derive(Default)]
struct Reply {
    started: Option<Result<(), String>>,
    keep: bool,
    ran: bool,
    outs: Vec<Out>,
    kicks: Vec<(u64, String)>,
    /// What the scripts want on the map.
    maps: Vec<MapCall>,
    /// Whom they send to another map.
    goes: Vec<MapsCall>,
    /// Sent when they may have changed.
    commands: Option<BTreeMap<String, CommandInfo>>,
    resources: Option<Vec<String>>,
}

/// Lua states and JavaScript contexts cannot move between threads, and the
/// servers call the game rules from several threads. So the scripts live on
/// one thread of their own.
///
/// The server waits for that thread only where it needs the scripts' decision:
/// chat, commands, damage, and starting or stopping a resource. Joins, leaves,
/// client events and ticks are posted, and what the scripts want sent goes out
/// with a later `collect`. Waiting for each of those, with a copy of every
/// player, stopped a server for 7.8 s when 8,000 players joined at once.
struct Scripts {
    tx: Option<mpsc::Sender<ToScripts>>,
    rx: mpsc::Receiver<FromScripts>,
    seen: mpsc::Sender<Seen>,
    thread: Option<JoinHandle<()>>,
    commands: BTreeMap<String, CommandInfo>,
    resources: Vec<String>,
    next_job: u64,
    /// Posted jobs without an answer yet.
    backlog: usize,
    /// The last posted tick; the next one waits for its answer.
    tick_job: Option<u64>,
    /// What posted jobs want sent or kicked, until the next `collect`.
    outs: Vec<Out>,
    kicks: Vec<(u64, String)>,
    maps: Vec<MapCall>,
    goes: Vec<MapsCall>,
    refused: u64,
    refused_logged: Option<Instant>,
}

impl Scripts {
    /// `places`: the other maps, as scripts see them.
    fn new(data_dir: Option<PathBuf>, places: SeenMaps) -> Self {
        let (tx, jobs) = mpsc::channel::<ToScripts>();
        let (ask, rx) = mpsc::channel::<FromScripts>();
        let (seen, answers) = mpsc::channel::<Seen>();
        let link = WorldLink { ask, seen: answers };
        let thread = std::thread::Builder::new()
            .name("scripts".into())
            .spawn(move || script_thread(jobs, link, data_dir, places))
            .ok();
        if thread.is_none() {
            warn!(target: "ext", "could not start the script thread; resources are off");
        }
        Self {
            tx: thread.as_ref().map(|_| tx),
            rx,
            seen,
            thread,
            commands: BTreeMap::new(),
            resources: Vec::new(),
            next_job: 0,
            backlog: 0,
            tick_job: None,
            outs: Vec::new(),
            kicks: Vec::new(),
            maps: Vec::new(),
            goes: Vec::new(),
            refused: 0,
            refused_logged: None,
        }
    }

    /// Without a running resource no script can listen.
    fn listening(&self) -> bool {
        self.tx.is_some() && !self.resources.is_empty()
    }

    fn send(&mut self, message: ToScripts) -> bool {
        let sent = self.tx.as_ref().is_some_and(|tx| tx.send(message).is_ok());
        if !sent && self.tx.take().is_some() {
            warn!(target: "ext", "the script thread is gone; resources are off");
        }
        sent
    }

    /// Tells the script thread about a player. Nothing to tell while no
    /// resource runs: a starting one gets the whole world.
    fn tell(&mut self, message: ToScripts) {
        if self.listening() {
            self.send(message);
        }
    }

    fn job(&mut self, awaited: bool, request: Request) -> Option<u64> {
        self.next_job += 1;
        let id = self.next_job;
        self.send(ToScripts::Job { id, awaited, request }).then_some(id)
    }

    /// Runs a request without waiting for it.
    fn post(&mut self, request: Request) -> Option<u64> {
        if !self.listening() {
            return None;
        }
        // Joins and leaves always go through: scripts keep lists of players.
        if self.backlog >= MAX_SCRIPT_BACKLOG && matches!(request, Request::Net(..)) {
            self.refused += 1;
            if self.refused_logged.is_none_or(|at| at.elapsed() >= Duration::from_secs(10)) {
                self.refused_logged = Some(Instant::now());
                warn!(
                    target: "ext",
                    "the scripts are {} jobs behind; {} client event(s) refused so far", self.backlog, self.refused
                );
            }
            return None;
        }
        let id = self.job(false, request)?;
        self.backlog += 1;
        Some(id)
    }

    /// Posts a tick, unless the scripts are still busy with the last one.
    fn post_tick(&mut self) {
        if self.tick_job.is_none() {
            self.tick_job = self.post(Request::Tick);
        }
    }

    /// Runs a request and waits for the scripts' decision. What earlier jobs
    /// wanted sent comes first in `outs`.
    fn call(&mut self, world: &mut dyn World, request: Request) -> Reply {
        let nothing = || Reply {
            keep: true,
            ..Default::default()
        };
        let for_resources = matches!(request, Request::Emit(..) | Request::Command(..));
        if for_resources && !self.listening() {
            return nothing();
        }
        let Some(id) = self.job(true, request) else {
            return nothing();
        };
        let deadline = Instant::now() + SCRIPT_ANSWER_WAIT;
        loop {
            match self.rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                Ok(FromScripts::Done(done, mut reply)) if done == id => {
                    self.note(&mut reply);
                    reply.outs = std::mem::take(&mut self.outs).into_iter().chain(reply.outs).collect();
                    self.kicks.append(&mut reply.kicks);
                    self.maps.append(&mut reply.maps);
                    self.goes.append(&mut reply.goes);
                    self.kick(world);
                    return reply;
                }
                Ok(message) => self.handle(world, message),
                Err(error) => {
                    warn!(
                        target: "ext",
                        "the script thread did not answer in {} s ({error}); event skipped",
                        SCRIPT_ANSWER_WAIT.as_secs()
                    );
                    return nothing();
                }
            }
        }
    }

    /// Answers the scripts' questions and returns what posted jobs want sent.
    fn collect(&mut self, world: &mut dyn World) -> Vec<Out> {
        while let Ok(message) = self.rx.try_recv() {
            self.handle(world, message);
        }
        self.kick(world);
        std::mem::take(&mut self.outs)
    }

    fn handle(&mut self, world: &mut dyn World, message: FromScripts) {
        match message {
            FromScripts::AskPlayer(id) => {
                let _ = self.seen.send(Seen::One(id, world.player(id)));
            }
            FromScripts::AskPlayers => {
                let _ = self.seen.send(Seen::All(world.players()));
            }
            FromScripts::Done(id, mut reply) => {
                self.backlog = self.backlog.saturating_sub(1);
                if self.tick_job == Some(id) {
                    self.tick_job = None;
                }
                self.note(&mut reply);
                self.outs.append(&mut reply.outs);
                self.kicks.append(&mut reply.kicks);
                self.maps.append(&mut reply.maps);
                self.goes.append(&mut reply.goes);
            }
        }
    }

    fn note(&mut self, reply: &mut Reply) {
        if let Some(commands) = reply.commands.take() {
            self.commands = commands;
        }
        if let Some(resources) = reply.resources.take() {
            self.resources = resources;
        }
    }

    fn kick(&mut self, world: &mut dyn World) {
        for (player, reason) in self.kicks.drain(..) {
            world.kick(player, &reason);
        }
    }
}

impl Drop for Scripts {
    fn drop(&mut self) {
        self.tx = None;
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn script_thread(rx: mpsc::Receiver<ToScripts>, link: WorldLink, data_dir: Option<PathBuf>, mut places: SeenMaps) {
    let mut runtime = Runtime::new(Side::Server, SERVER_FUNCTIONS, Duration::from_millis(250));
    let mut kvp = KeyValues {
        dir: data_dir,
        ..Default::default()
    };
    let mut roster: BTreeMap<u64, WorldPlayer> = BTreeMap::new();
    let mut roster_at: Option<Instant> = None;
    let mut appearances: HashMap<u64, Appearance> = HashMap::new();
    while let Ok(message) = rx.recv() {
        let (id, awaited, request) = match message {
            ToScripts::Job { id, awaited, request } => (id, awaited, request),
            ToScripts::World(players, looks) => {
                roster = players.into_iter().map(|p| (p.id, p)).collect();
                appearances = looks;
                continue;
            }
            ToScripts::Joined(player) => {
                roster.insert(player.id, player);
                continue;
            }
            ToScripts::Left(player) => {
                roster.remove(&player);
                appearances.remove(&player);
                continue;
            }
            ToScripts::Look(player, look) => {
                appearances.insert(player, look);
                continue;
            }
            ToScripts::Places(now) => {
                places = now;
                continue;
            }
        };
        let mut reply = Reply {
            keep: true,
            ..Default::default()
        };
        let mut changed = matches!(request, Request::Start(..) | Request::Stop(..) | Request::StopAll);
        {
            let mut host = ServerHost {
                roster: &mut roster,
                roster_at: &mut roster_at,
                link: &link,
                awaited,
                commands_changed: false,
                out: &mut reply.outs,
                kicks: &mut reply.kicks,
                maps: &mut reply.maps,
                goes: &mut reply.goes,
                places: &places,
                kvp: &mut kvp,
                appearances: &appearances,
            };
            match request {
                Request::Check(name, files) => reply.started = Some(runtime.check(&name, &files)),
                Request::Start(name, files) => reply.started = Some(runtime.start(&mut host, &name, &files)),
                Request::Stop(name) => {
                    runtime.stop(&mut host, &name);
                    host.close_ui(&name);
                    host.maps.push(MapCall::Remove { resource: name, id: None });
                }
                Request::StopAll => {
                    let names = runtime.resource_names();
                    runtime.stop_all(&mut host);
                    for name in names {
                        host.close_ui(&name);
                        host.maps.push(MapCall::Remove { resource: name, id: None });
                    }
                }
                Request::Emit(event, args) => reply.keep = runtime.emit(&mut host, &event, &args),
                Request::Net(event, source, args) => runtime.net(&mut host, &event, source, args),
                Request::Command(source, name, raw) => reply.ran = runtime.run_command(&mut host, source, &name, &raw),
                Request::Tick => runtime.tick(&mut host),
                Request::SaveData => host.kvp.save(),
            }
            changed |= host.commands_changed;
        }
        kvp.save_if_due();
        if changed {
            reply.commands = Some(runtime.commands().clone());
            reply.resources = Some(runtime.resource_names());
        }
        if link.ask.send(FromScripts::Done(id, reply)).is_err() {
            break;
        }
    }
    kvp.save();
}

pub const SERVER_FUNCTIONS: &[&str] = &[
    "getPlayers",
    "getPlayerName",
    "getPlayerAccount",
    "getPlayerPosition",
    "getPlayerHealth",
    "isPlayerAdmin",
    "getAppearance",
    "sendChat",
    "announce",
    "kickPlayer",
    "kvpGet",
    "kvpSet",
    "kvpDelete",
    "__ui",
    "__map",
    "__maps",
];

/// The script event that carries a panel to a game, and what the player did in
/// it back.
pub const UI_EVENT: &str = "leonida:ui";

/// A panel's definition as script events. One event carries 760 bytes, a panel
/// is often a few kilobytes: `[resource, id, part, parts, "text"]`, whose texts
/// in a row are the JSON of the call.
fn ui_messages(resource: &str, id: u64, text: &str) -> Vec<String> {
    let resource = Value::String(resource.to_string()).to_string();
    let room = MAX_SCRIPT_PAYLOAD - resource.len() - 40;
    let mut parts: Vec<String> = vec![String::new()];
    let mut used = 0;
    for c in text.chars() {
        // As it is written inside a JSON string. The text is JSON itself, so
        // it has no control characters.
        let bytes = if c == '"' || c == '\\' { 2 } else { c.len_utf8() };
        if used + bytes > room {
            parts.push(String::new());
            used = 0;
        }
        parts.last_mut().expect("one part at least").push(c);
        used += bytes;
    }
    let count = parts.len();
    parts
        .into_iter()
        .enumerate()
        .map(|(i, part)| format!("[{resource},{id},{i},{count},{}]", Value::String(part)))
        .collect()
}

impl ServerHost<'_> {
    fn send_ui(&mut self, resource: &str, target: i64, call: &Value) {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        // Kept in the range a double holds exactly: the game reads it as one.
        let id = NEXT.fetch_add(1, Ordering::Relaxed) & 0xFFFF_FFFF;
        for payload in ui_messages(resource, id, &call.to_string()) {
            debug_assert!(payload.len() <= MAX_SCRIPT_PAYLOAD);
            let message = ServerMessage::ScriptEvent { name: UI_EVENT.to_string(), payload };
            if target < 0 {
                self.out.push(Out::All(message));
            } else {
                self.out.push(Out::To(target as u64, message));
            }
        }
    }

    /// A resource that stopped leaves no panels behind.
    fn close_ui(&mut self, resource: &str) {
        self.send_ui(resource, -1, &serde_json::json!({"op": "close", "panel": ""}));
    }

    /// The roster's entry: the name and who is here, not where they are now.
    fn known(&mut self, id: u64) -> Option<WorldPlayer> {
        match self.roster.get(&id) {
            Some(player) => Some(player.clone()),
            None => self.live(id),
        }
    }

    /// The player as the server sees them now.
    fn live(&mut self, id: u64) -> Option<WorldPlayer> {
        if self.awaited {
            // Answers to older questions may still be on their way.
            self.link.ask.send(FromScripts::AskPlayer(id)).ok()?;
            while let Ok(seen) = self.link.seen.recv_timeout(WORLD_ANSWER_WAIT) {
                match seen {
                    Seen::One(asked, player) if asked == id => return player,
                    _ => {}
                }
            }
            return None;
        }
        // The server answers with its next tick. One answer with everybody
        // serves every script that asks within the next moment.
        if self.roster_at.is_none_or(|at| at.elapsed() > WORLD_FRESH) {
            self.link.ask.send(FromScripts::AskPlayers).ok()?;
            while let Ok(seen) = self.link.seen.recv_timeout(WORLD_ANSWER_WAIT) {
                if let Seen::All(players) = seen {
                    *self.roster = players.into_iter().map(|p| (p.id, p)).collect();
                    *self.roster_at = Some(Instant::now());
                    break;
                }
            }
        }
        self.roster.get(&id).cloned()
    }
}

fn arg_u64(args: &[Value], index: usize) -> Option<u64> {
    match args.get(index)? {
        Value::Number(number) => number.as_u64().or_else(|| number.as_f64().map(|f| f.max(0.0) as u64)),
        Value::String(text) => text.trim().parse().ok(),
        _ => None,
    }
}

fn arg_i64(args: &[Value], index: usize) -> Option<i64> {
    match args.get(index)? {
        Value::Number(number) => number.as_i64().or_else(|| number.as_f64().map(|f| f as i64)),
        Value::String(text) => text.trim().parse().ok(),
        _ => None,
    }
}

fn arg_text(args: &[Value], index: usize) -> String {
    match args.get(index) {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Null) | None => String::new(),
        Some(other) => other.to_string(),
    }
}

fn clean_text(text: &str, limit: usize) -> String {
    text.chars().filter(|c| !c.is_control()).take(limit).collect::<String>().trim().to_string()
}

/// A player's account for a script: text, as it is a name for things and not a number to calculate with. Nothing without one.
fn account_of(player: &WorldPlayer) -> Value {
    if player.account == 0 { Value::Null } else { Value::String(player.account.to_string()) }
}

impl Host for ServerHost<'_> {
    fn log(&mut self, resource: &str, level: Level, message: &str) {
        match level {
            Level::Info => info!(target: "script", "[{resource}] {message}"),
            Level::Warn => warn!(target: "script", "[{resource}] {message}"),
            Level::Error => warn!(target: "script", "[{resource}] ERROR {message}"),
        }
    }

    fn call(&mut self, resource: &str, function: &str, args: &[Value]) -> Result<Value, String> {
        match function {
            "getPlayers" => Ok(Value::Array(
                self.roster
                    .values()
                    .map(|p| serde_json::json!({"id": p.id, "name": p.name, "account": account_of(p), "admin": p.admin}))
                    .collect(),
            )),
            "getPlayerName" => Ok(arg_u64(args, 0)
                .and_then(|id| self.known(id))
                .map(|p| Value::String(p.name))
                .unwrap_or(Value::Null)),
            "getPlayerAccount" => Ok(arg_u64(args, 0).and_then(|id| self.known(id)).map(|p| account_of(&p)).unwrap_or(Value::Null)),
            "getPlayerPosition" => Ok(arg_u64(args, 0)
                .and_then(|id| self.live(id))
                .map(|p| serde_json::json!({"x": p.position.x, "y": p.position.y, "z": p.position.z}))
                .unwrap_or(Value::Null)),
            "getPlayerHealth" => Ok(arg_u64(args, 0)
                .and_then(|id| self.live(id))
                .map(|p| serde_json::json!(p.health))
                .unwrap_or(Value::Null)),
            "isPlayerAdmin" => Ok(Value::Bool(
                arg_u64(args, 0).and_then(|id| self.live(id)).map(|p| p.admin).unwrap_or(false),
            )),
            "getAppearance" => Ok(arg_u64(args, 0)
                .and_then(|id| self.appearances.get(&id))
                .map(|a| serde_json::json!({"model": format!("{:016x}", a.model), "gender": a.gender, "items": a.items}))
                .unwrap_or(Value::Null)),
            "sendChat" => {
                let target = arg_i64(args, 0).unwrap_or(-1);
                let text = clean_text(&arg_text(args, 1), crate::protocol::MAX_CHAT_LEN);
                if text.is_empty() {
                    return Err("sendChat expects (target, text)".into());
                }
                let event = ServerMessage::Event(WorldEvent::Chat {
                    from: 0,
                    name: clean_text(resource, 24),
                    text,
                });
                if target < 0 {
                    self.out.push(Out::All(event));
                } else {
                    self.out.push(Out::To(target as u64, event));
                }
                Ok(Value::Null)
            }
            "announce" => {
                let text = clean_text(&arg_text(args, 0), 200);
                if text.is_empty() {
                    return Err("announce expects (text)".into());
                }
                self.out.push(Out::All(ServerMessage::Event(WorldEvent::Announcement { text })));
                Ok(Value::Null)
            }
            "kickPlayer" => {
                let id = arg_u64(args, 0).ok_or("kickPlayer expects (id, reason)")?;
                let reason = clean_text(&arg_text(args, 1), 160);
                let reason = if reason.is_empty() { format!("kicked by {resource}") } else { reason };
                info!(target: "ext", "script {resource} kicks player {id}: {reason}");
                self.kicks.push((id, reason));
                Ok(Value::Null)
            }
            "kvpGet" => Ok(self.kvp.get(resource, &arg_text(args, 0))),
            "kvpSet" => {
                let key = arg_text(args, 0);
                if key.is_empty() || key.len() > 128 {
                    return Err("kvpSet expects (key, value); keys are 1-128 characters".into());
                }
                self.kvp.set(resource, &key, args.get(1).cloned().unwrap_or(Value::Null));
                Ok(Value::Null)
            }
            // `ui.open`, `panel:set` and `ui.close` for a player's game
            // (docs/SCRIPT_UI.md): player, op, panel, widget, definition.
            "__ui" => {
                let target = arg_i64(args, 0).ok_or("ui: the first argument is the player's id, or -1 for everybody")?;
                let call = serde_json::json!({
                    "op": arg_text(args, 1),
                    "panel": arg_text(args, 2),
                    "node": arg_text(args, 3),
                    "def": args.get(4).cloned().unwrap_or(Value::Null),
                });
                self.send_ui(resource, target, &call);
                Ok(Value::Null)
            }
            // `map.marker`, `marker:set`, `marker:remove`, `map.clear` and
            // `map.destination` (docs/MAP.md): op, then its arguments.
            "__map" => match arg_text(args, 0).as_str() {
                "add" => {
                    let def = mapkit::check_marker(args.get(1).unwrap_or(&Value::Null), true)?;
                    let id = mapkit::next_id();
                    self.maps.push(MapCall::Add { id, resource: resource.to_string(), def });
                    Ok(Value::from(id))
                }
                "set" => {
                    let id = arg_u64(args, 1).ok_or("map: marker:set needs its id")? as u32;
                    let def = mapkit::check_marker(args.get(2).unwrap_or(&Value::Null), false)?;
                    self.maps.push(MapCall::Change { id, resource: resource.to_string(), def });
                    Ok(Value::Null)
                }
                "remove" => {
                    let id = arg_u64(args, 1).ok_or("map: which marker?")? as u32;
                    self.maps.push(MapCall::Remove { resource: resource.to_string(), id: Some(id) });
                    Ok(Value::Null)
                }
                "clear" => {
                    self.maps.push(MapCall::Remove { resource: resource.to_string(), id: None });
                    Ok(Value::Null)
                }
                "destination" => {
                    let player = arg_u64(args, 1).ok_or("map.destination expects (player, x, y, z) or (player)")?;
                    let at = match args.get(2) {
                        None | Some(Value::Null) => None,
                        Some(_) => {
                            let part = |i: usize| args.get(i).and_then(Value::as_f64).filter(|v| v.is_finite()).map(|v| v as f32);
                            match (part(2), part(3)) {
                                (Some(x), Some(y)) => Some(Vec3::new(x, y, part(4).unwrap_or(0.0))),
                                _ => return Err("map.destination expects (player, x, y, z) or (player)".into()),
                            }
                        }
                    };
                    self.maps.push(MapCall::Destination { player, at, by: resource.to_string() });
                    Ok(Value::Null)
                }
                other => Err(format!("map: no {other:?}")),
            },
            // `maps.list`, `maps.places`, `maps.go` and `maps.place` (docs/MULTIMAP.md): op, then its arguments.
            "__maps" => match arg_text(args, 0).as_str() {
                "list" => Ok(self.places.0.clone()),
                "places" => Ok(self.places.1.get(arg_text(args, 1).to_ascii_lowercase()).cloned().unwrap_or_else(|| Value::Array(Vec::new()))),
                "go" => {
                    let player = arg_u64(args, 1).ok_or("maps.go expects (player, map) or (player, map, { x, y, z, heading })")?;
                    let at = args.get(3).filter(|v| v.is_object());
                    let part = |name: &str| at.and_then(|a| a.get(name)).and_then(Value::as_f64).filter(|v| v.is_finite()).map(|v| v as f32);
                    let place = match (part("x"), part("y"), part("z")) {
                        (Some(x), Some(y), Some(z)) => Some(Vec3::new(x, y, z)),
                        (None, None, None) => None,
                        _ => return Err("maps.go: a place needs x, y and z".into()),
                    };
                    let map = args.get(2).map(|m| if m.is_null() { String::new() } else { arg_text(args, 2) }).unwrap_or_default();
                    self.goes.push(MapsCall::Go { player, map, at: place, heading: part("heading").unwrap_or(0.0), by: resource.to_string() });
                    Ok(Value::Null)
                }
                "place" => {
                    let map = arg_text(args, 1);
                    let to = args.get(2).filter(|v| !v.is_null());
                    let part = |name: &str| to.and_then(|a| a.get(name)).and_then(Value::as_f64).filter(|v| v.is_finite()).map(|v| v as f32);
                    let at = match (to, part("x"), part("y"), part("z")) {
                        (None, ..) => None,
                        (Some(_), Some(x), Some(y), Some(z)) => Some((Vec3::new(x, y, z), part("turn").unwrap_or(0.0))),
                        _ => return Err("maps.place expects (map, { x, y, z, turn }) or (map)".into()),
                    };
                    if map.is_empty() {
                        return Err("maps.place expects (map, { x, y, z, turn }) or (map)".into());
                    }
                    self.goes.push(MapsCall::Place { map, at, by: resource.to_string() });
                    Ok(Value::Null)
                }
                other => Err(format!("maps: no {other:?}")),
            },
            "kvpDelete" => {
                self.kvp.set(resource, &arg_text(args, 0), Value::Null);
                Ok(Value::Null)
            }
            _ => Err(format!("unknown function {function}")),
        }
    }

    fn send_net(&mut self, resource: &str, event: &str, target: i64, args: Vec<Value>) {
        let payload = serde_json::to_string(&args).unwrap_or_else(|_| "[]".into());
        if payload.len() > MAX_SCRIPT_PAYLOAD || event.is_empty() || event.len() > MAX_SCRIPT_EVENT_NAME {
            warn!(
                target: "script",
                "[{resource}] emitClient {event}: {} bytes of arguments (limit {MAX_SCRIPT_PAYLOAD}) or a bad name; not sent",
                payload.len()
            );
            return;
        }
        let message = ServerMessage::ScriptEvent {
            name: event.to_string(),
            payload,
        };
        if target < 0 {
            self.out.push(Out::All(message));
        } else {
            self.out.push(Out::To(target as u64, message));
        }
    }

    fn command_registered(&mut self, resource: &str, name: &str, restricted: bool) {
        self.commands_changed = true;
        info!(target: "script", "[{resource}] registered /{name}{}", if restricted { " (admins only)" } else { "" });
    }
}

pub struct Extensions {
    config: ExtConfig,
    appearances: HashMap<u64, Appearance>,
    stored: BTreeMap<String, Appearance>,
    names: HashMap<u64, String>,
    stored_dirty: bool,
    last_save: Instant,
    limits: Limits,
    scripts: Scripts,
    resources: Vec<LoadedResource>,
    watcher: Option<Watcher>,
    /// An admin has stopped these: a change in their files does not start them.
    held: BTreeSet<String>,
    map: MapKit,
    places: Maps,
    cars: CarLooks,
    npcs: NpcAbout,
    pub stats: ExtStats,
}

#[derive(Clone, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExtStats {
    pub appearances_set: u64,
    pub appearances_rejected: u64,
    pub hits_accepted: u64,
    pub hits_rejected: u64,
    pub script_events_in: u64,
    pub script_events_rejected: u64,
    pub commands_run: u64,
    pub npc_engage_refused: u64,
    /// Admin menu requests carried out, and requests refused (not an admin,
    /// bad arguments, over the rate limit).
    pub admin_requests: u64,
    pub admin_refused: u64,
    pub map: mapkit::MapStats,
    /// How many players are in each of the other maps.
    pub maps: BTreeMap<String, usize>,
}

impl Extensions {
    pub fn new(config: ExtConfig) -> Self {
        let stored = config
            .appearance_store
            .as_ref()
            .and_then(|path| fs::read_to_string(path).ok())
            .and_then(|text| serde_json::from_str::<BTreeMap<String, Appearance>>(&text).ok())
            .unwrap_or_default();
        info!(target: "ext", "{} stored appearance(s); player damage {}", stored.len(), if config.pvp { "on" } else { "off" });
        let places = Maps::new(config.multimap.clone());
        let scripts = Scripts::new(config.resource_data_dir.clone(), (places.for_scripts(), places.marks_for_scripts()));
        info!(
            target: "ext",
            "map: players' markers {:?}, {} each; players on the map {}",
            config.map.markers, config.map.each, if config.map.players { "on" } else { "off" }
        );
        Self {
            map: MapKit::new(config.map.clone()),
            places,
            cars: CarLooks::default(),
            npcs: NpcAbout::default(),
            config,
            appearances: HashMap::new(),
            stored,
            names: HashMap::new(),
            stored_dirty: false,
            last_save: Instant::now(),
            limits: Limits::default(),
            scripts,
            resources: Vec::new(),
            watcher: None,
            held: BTreeSet::new(),
            stats: ExtStats::default(),
        }
    }

    pub fn resource_names(&self) -> Vec<String> {
        self.scripts.resources.clone()
    }

    /// Running resources and the resources on disk that can be started.
    pub fn resource_lists(&self) -> (Vec<String>, Vec<String>) {
        (self.scripts.resources.clone(), self.available_resources())
    }

    /// Loads every resource in the resources folder (sorted by name) and starts
    /// it. Folders whose names start with `_` or `.` are skipped.
    pub fn start_resources(&mut self, world: &mut dyn World) -> Vec<Out> {
        let mut out = Vec::new();
        let Some(dir) = self.config.resources_dir.clone() else {
            return out;
        };
        if self.config.hot_reload {
            // Before anything is read: what is saved from now on is a change.
            self.watcher = Some(Watcher::start(dir.clone(), hotreload::EVERY));
        }
        let mut names: Vec<String> = match fs::read_dir(&dir) {
            Ok(entries) => entries
                .filter_map(Result::ok)
                .filter(|entry| entry.path().join("resource.json").is_file())
                .filter_map(|entry| entry.file_name().to_str().map(str::to_string))
                .filter(|name| !name.starts_with('_') && !name.starts_with('.'))
                .collect(),
            Err(error) => {
                info!(target: "ext", "no resources folder at {} ({error})", dir.display());
                return out;
            }
        };
        names.sort();
        info!(
            target: "ext",
            "{} resource(s) in {}: {}{}",
            names.len(),
            dir.display(),
            names.join(", "),
            if self.watcher.is_some() { "; one whose files change starts again by itself" } else { "" }
        );
        for name in names {
            out.extend(self.start_resource(world, &name));
        }
        out
    }

    /// Starts (or restarts) one resource from the resources folder and sends
    /// its client scripts to everyone in the world.
    pub fn start_resource(&mut self, world: &mut dyn World, name: &str) -> Vec<Out> {
        let mut out = Vec::new();
        let Some(dir) = self.config.resources_dir.clone() else {
            return out;
        };
        let loaded = match load_resource(&dir, name) {
            Ok(loaded) => loaded,
            Err(error) => {
                warn!(target: "ext", "resource {name}: {error}");
                return out;
            }
        };
        self.start_loaded(world, loaded, &mut out).ok();
        out
    }

    /// Runs what has been read, in the place of what runs under that name.
    fn start_loaded(&mut self, world: &mut dyn World, loaded: LoadedResource, out: &mut Vec<Out>) -> Result<(), String> {
        let name = loaded.name.clone();
        let name = name.as_str();
        self.held.remove(name);
        if self.resources.iter().any(|r| r.name == name) {
            out.extend(self.stop_resource(world, name));
        }
        self.scripts.send(ToScripts::World(world.players(), self.appearances.clone()));
        let reply = self.scripts.call(world, Request::Start(name.to_string(), loaded.server.clone()));
        out.extend(reply.outs);
        if let Some(Err(error)) = reply.started {
            warn!(target: "ext", "resource {name} did not start: {error}");
            return Err(error);
        }
        let client_bytes: usize = loaded.client.iter().map(|f| f.source.len()).sum();
        info!(
            target: "ext",
            "resource {name} started: {} server file(s), {} client file(s) ({client_bytes} bytes)",
            loaded.server.len(),
            loaded.client.len()
        );
        if !loaded.client.is_empty() {
            for message in client_resource_messages(&loaded) {
                out.push(Out::All(message));
            }
        }
        self.resources.push(loaded);
        Ok(())
    }

    /// Hot reload: what has been saved in the resources folder since the last tick.
    fn reload_changed(&mut self, world: &mut dyn World, out: &mut Vec<Out>) {
        let names = self.watcher.as_ref().map(Watcher::changed).unwrap_or_default();
        for name in names {
            if let Some(news) = self.reload_resource(world, &name, out) {
                self.tell_reload(world, &name, &news, out);
            }
        }
    }

    /// One resource whose files have changed. A file with a mistake in it changes nothing: what runs goes on. When only its client
    /// scripts are others, its server scripts go on as well, with all they know. What there is to say about it: whether it went well.
    fn reload_resource(&mut self, world: &mut dyn World, name: &str, out: &mut Vec<Out>) -> Option<(bool, String)> {
        let dir = self.config.resources_dir.clone()?;
        let began = Instant::now();
        let running = self.resources.iter().position(|r| r.name == name);
        if !dir.join(name).join("resource.json").is_file() {
            running?;
            out.extend(self.stop_resource(world, name));
            return Some((true, "is no longer in the folder: stopped".into()));
        }
        if running.is_none() && self.held.contains(name) {
            info!(target: "ext", "hot reload: {name} has changed, but an admin has stopped it: /start {name}");
            return None;
        }
        let goes_on = if running.is_some() { "; the one from before goes on" } else { "" };
        let fresh = match load_resource(&dir, name) {
            Ok(fresh) => fresh,
            Err(error) => return Some((false, format!("{}{goes_on}", in_short(&dir.join(name), &error)))),
        };
        let old = running.map(|index| self.resources[index].clone());
        let (server, client) = match &old {
            Some(old) => (changed_files(&old.server, &fresh.server), changed_files(&old.client, &fresh.client)),
            None => (Vec::new(), Vec::new()),
        };
        if old.is_some() && server.is_empty() && client.is_empty() {
            return None;  // saved again as it was, or its description is another one
        }
        let files = fresh.server.iter().chain(&fresh.client).cloned().collect();
        if let Some(Err(error)) = self.scripts.call(world, Request::Check(name.to_string(), files)).started {
            return Some((false, format!("{}{goes_on}", in_short(&dir.join(name), &error))));
        }
        let what = server.iter().chain(&client).cloned().collect::<Vec<_>>().join(", ");
        if let (Some(index), true) = (running, server.is_empty()) {
            // The server's part stays as it is, and with it what it knows of everybody.
            if fresh.client.is_empty() {
                out.push(Out::All(ServerMessage::ResourceStop { name: name.to_string() }));
            } else {
                out.extend(client_resource_messages(&fresh).into_iter().map(Out::All));
            }
            self.resources[index] = fresh;
            return Some((true, format!("{what}: the games have it, the server's part goes on ({} ms)", began.elapsed().as_millis())));
        }
        match self.start_loaded(world, fresh, out) {
            Ok(()) if old.is_some() => Some((true, format!("{what}: started again ({} ms)", began.elapsed().as_millis()))),
            Ok(()) => Some((true, "is new here: started".into())),
            Err(error) => {
                let back = old.is_some_and(|old| self.start_loaded(world, old, out).is_ok());
                Some((false, format!("{}{}", in_short(&dir.join(name), &error), if back { "; the one from before runs again" } else { "" })))
            }
        }
    }

    /// Says it in the log, and in the chat of the admins who may run resources.
    fn tell_reload(&self, world: &dyn World, name: &str, (good, text): &(bool, String), out: &mut Vec<Out>) {
        if *good {
            info!(target: "ext", "hot reload: {name}: {text}");
        } else {
            warn!(target: "ext", "hot reload: {name}: {text}");
        }
        for admin in world.players().into_iter().filter(|p| p.rights & rights::RESOURCES != 0) {
            out.push(Out::To(
                admin.id,
                ServerMessage::Event(WorldEvent::Chat {
                    from: 0,
                    name: "Hot reload".into(),
                    text: clean_text(&format!("{name}: {text}"), crate::protocol::MAX_CHAT_LEN),
                }),
            ));
        }
    }

    pub fn stop_resource(&mut self, world: &mut dyn World, name: &str) -> Vec<Out> {
        let mut out = Vec::new();
        out.extend(self.scripts.call(world, Request::Stop(name.to_string())).outs);
        if let Some(index) = self.resources.iter().position(|r| r.name == name) {
            let removed = self.resources.remove(index);
            if !removed.client.is_empty() {
                out.push(Out::All(ServerMessage::ResourceStop { name: name.to_string() }));
            }
            info!(target: "ext", "resource {name} stopped");
        }
        out
    }

    /// A player is in the world: they get everyone's appearance and the client
    /// scripts; everyone else gets their stored appearance; scripts hear
    /// `playerJoined(id, name)`.
    pub fn on_join(&mut self, world: &mut dyn World, player: u64, name: &str) -> Vec<Out> {
        let mut out = Vec::new();
        self.names.insert(player, name.to_string());
        self.tell_rights(&*world, player, false, &mut out);
        for (other, appearance) in self.appearances.iter().filter(|_| !self.config.looks_by_interest) {
            if *other != player {
                out.push(Out::To(
                    player,
                    ServerMessage::Appearance {
                        player_id: *other,
                        appearance: appearance.clone(),
                    },
                ));
            }
        }
        if let Some(stored) = self.stored.get(&character_key(name)).cloned() {
            info!(target: "ext", "player {player} ({name}) joins with a stored appearance: {} piece(s)", stored.items.len());
            self.appearances.insert(player, stored.clone());
            out.push(Out::Others(
                player,
                ServerMessage::Appearance {
                    player_id: player,
                    appearance: stored,
                },
            ));
        }
        let mut sent = 0;
        for resource in &self.resources {
            if resource.client.is_empty() {
                continue;
            }
            for message in client_resource_messages(resource) {
                out.push(Out::To(player, message));
            }
            sent += 1;
        }
        if sent > 0 {
            info!(target: "ext", "player {player} gets the client scripts of {sent} resource(s)");
        }
        if self.scripts.listening() {
            let here = world.player(player).unwrap_or_else(|| WorldPlayer {
                id: player,
                name: name.to_string(),
                account: 0,
                admin: false,
                rights: 0,
                position: Vec3::default(),
                health: 0.0,
                flags: 0,
            });
            self.scripts.tell(ToScripts::Joined(here));
            if let Some(look) = self.appearances.get(&player) {
                self.scripts.tell(ToScripts::Look(player, look.clone()));
            }
            self.scripts
                .post(Request::Emit("playerJoined".into(), vec![Value::from(player), Value::from(name)]));
        }
        out
    }

    pub fn on_leave(&mut self, _world: &mut dyn World, player: u64) -> Vec<Out> {
        let name = self.names.remove(&player).unwrap_or_default();
        self.appearances.remove(&player);
        self.limits.forget(player);
        self.map.left(player);
        self.places.left(player);
        self.scripts.tell(ToScripts::Left(player));
        self.scripts
            .post(Request::Emit("playerDropped".into(), vec![Value::from(player), Value::from(name)]));
        Vec::new()
    }

    /// Handles the protocol 9 messages, chat commands and the scripts' chat
    /// filter. Returns true when the message was handled here and the core
    /// must not see it.
    pub fn on_message(&mut self, world: &mut dyn World, player: u64, message: &ClientMessage) -> (bool, Vec<Out>) {
        let mut out = Vec::new();
        let handled = match message {
            ClientMessage::SetAppearance(appearance) => {
                self.set_appearance(player, appearance, &mut out);
                true
            }
            ClientMessage::Damage(report) => {
                self.damage(world, player, report, &mut out);
                true
            }
            ClientMessage::ScriptEvent { name, payload } if name == VEHICLE_REMOVE_EVENT => {
                self.discard_vehicle(world, player, payload);
                true
            }
            ClientMessage::ScriptEvent { name, payload } if name == VEHICLE_DAMAGE_EVENT => {
                self.vehicle_damage(world, player, payload);
                true
            }
            ClientMessage::ScriptEvent { name, payload } if name == VEHICLE_LOOK_EVENT || name == VEHICLE_LOOKS_EVENT => {
                let allowed = Limits::allow(&mut self.limits.cars, player, 30.0, 6.0);
                let fine = allowed
                    && if name == VEHICLE_LOOK_EVENT {
                        self.cars.tell(world, player, payload, &mut out)
                    } else {
                        self.cars.ask(player, payload, &mut out)
                    };
                if !fine {
                    self.stats.script_events_rejected += 1;
                }
                true
            }
            ClientMessage::ScriptEvent { name, payload } if name == NPC_ABOUT_EVENT || name == NPC_WHO_EVENT => {
                // A game that comes to a street full of people says it of up to 64 of them, and one that stands there asks.
                let allowed = Limits::allow(&mut self.limits.npcs, player, 120.0, 25.0);
                let fine = allowed
                    && if name == NPC_ABOUT_EVENT {
                        self.npcs.tell(world, player, payload, &mut out)
                    } else {
                        self.npcs.ask(world, player, payload, &mut out)
                    };
                if !fine {
                    self.stats.script_events_rejected += 1;
                }
                true
            }
            ClientMessage::ScriptEvent { name, payload } if name == VEHICLE_MOVED_EVENT => {
                self.vehicle_moved(world, player, payload);
                true
            }
            ClientMessage::ScriptEvent { name, payload } if name == NPC_ENGAGE_EVENT => {
                self.npc_engage(world, player, payload);
                true
            }
            ClientMessage::ScriptEvent { name, payload } if name == DRIVER_OUT_EVENT => {
                self.driver_out(player, payload);
                true
            }
            ClientMessage::ScriptEvent { name, payload } if name == ADMIN_EVENT => {
                self.admin_request(world, player, payload, &mut out);
                true
            }
            ClientMessage::ScriptEvent { name, payload } if name == MAP_EVENT => {
                self.map.request(world, player, payload, &mut out);
                true
            }
            ClientMessage::ScriptEvent { name, payload } if name == MAPS_EVENT => {
                if !self.places.request(world, player, payload, &mut out) {
                    self.stats.script_events_rejected += 1;
                }
                true
            }
            ClientMessage::ScriptEvent { name, payload } => {
                self.script_event(player, name, payload);
                true
            }
            ClientMessage::Event(ClientEvent::Chat { text }) => self.chat(world, player, text, &mut out),
            _ => false,
        };
        (handled, out)
    }

    fn set_appearance(&mut self, player: u64, appearance: &Appearance, out: &mut Vec<Out>) {
        let problem = if appearance.items.len() > MAX_APPEARANCE_ITEMS {
            Some(format!("{} pieces (limit {MAX_APPEARANCE_ITEMS})", appearance.items.len()))
        } else if appearance.model == 0 {
            Some("no model".to_string())
        } else if !(appearance.gender == 1 || appearance.gender == 2) {
            Some(format!("body {}", appearance.gender))
        } else if !Limits::allow(&mut self.limits.appearance, player, APPEARANCE_BUCKET, APPEARANCE_REFILL_PER_SEC) {
            Some("too many changes".to_string())
        } else {
            None
        };
        if let Some(problem) = problem {
            self.stats.appearances_rejected += 1;
            warn!(target: "ext", "appearance from player {player} refused: {problem}");
            return;
        }
        let mut appearance = appearance.clone();
        appearance.items.dedup();
        self.stats.appearances_set += 1;
        info!(
            target: "ext",
            "player {player} appearance r{}: model {:016x} body {} with {} piece(s)",
            appearance.revision,
            appearance.model,
            appearance.gender,
            appearance.items.len()
        );
        if let Some(name) = self.names.get(&player) {
            self.stored.insert(character_key(name), appearance.clone());
            self.stored_dirty = true;
        }
        self.appearances.insert(player, appearance.clone());
        self.scripts.tell(ToScripts::Look(player, appearance.clone()));
        out.push(Out::Others(
            player,
            ServerMessage::Appearance {
                player_id: player,
                appearance,
            },
        ));
    }

    fn damage(&mut self, world: &mut dyn World, attacker: u64, report: &DamageReport, out: &mut Vec<Out>) {
        let me = world.player(attacker);
        let victim = world.player(report.target);
        let amount = report.amount;
        let reason: Option<String> = if !self.config.pvp {
            Some("player damage is off on this server".into())
        } else if me.is_none() {
            Some("attacker not in the world".into())
        } else if victim.is_none() {
            Some("victim not in the world".into())
        } else if attacker == report.target {
            Some("self damage".into())
        } else if !amount.is_finite() || amount <= 0.0 || amount > MAX_HIT_AMOUNT {
            Some(format!("damage {amount}"))
        } else if !report.from.is_finite() || !report.at.is_finite() {
            Some("bad positions".into())
        } else {
            let me = me.unwrap();
            let victim = victim.unwrap();
            let range = if report.melee { MELEE_RANGE } else { WEAPON_RANGE };
            let distance = me.position.distance_sq(victim.position).sqrt();
            if me.flags & FLAG_DEAD != 0 || me.health <= 0.0 {
                Some("attacker is dead".into())
            } else if victim.flags & FLAG_DEAD != 0 || victim.health <= 0.0 {
                Some("victim is already dead".into())
            } else if distance > range + POSITION_SLACK {
                Some(format!("{distance:.1} m apart (range {range} m)"))
            } else if report.from.distance_sq(me.position).sqrt() > POSITION_SLACK {
                Some("attacker position does not match the server".into())
            } else if report.at.distance_sq(victim.position).sqrt() > POSITION_SLACK {
                Some("hit position does not match the victim".into())
            } else if report.melee
                && !Limits::allow(&mut self.limits.melee, attacker, MELEE_BUCKET, MELEE_REFILL_PER_SEC)
            {
                Some("melee faster than allowed".into())
            } else if !Limits::allow(&mut self.limits.hits, attacker, HIT_BUCKET, HIT_REFILL_PER_SEC) {
                Some("hits faster than allowed".into())
            } else {
                None
            }
        };
        let reason = match reason {
            Some(reason) => Some(reason),
            None if self.scripts.resources.is_empty() => None,
            None => {
                let args = vec![
                    Value::from(attacker),
                    Value::from(report.target),
                    serde_json::json!(amount),
                    Value::from(report.weapon),
                    Value::Bool(report.melee),
                ];
                let reply = self.scripts.call(world, Request::Emit("playerDamage".into(), args));
                out.extend(reply.outs);
                if reply.keep {
                    None
                } else {
                    Some("blocked by a server script".into())
                }
            }
        };
        match reason {
            None => {
                self.stats.hits_accepted += 1;
                info!(
                    target: "ext",
                    "hit: {attacker} -> {} {:.1} hp, weapon {:08x}, bone {}, {}",
                    report.target,
                    amount,
                    report.weapon,
                    report.bone,
                    if report.melee { "melee" } else { "ranged" }
                );
                out.push(Out::To(
                    report.target,
                    ServerMessage::Damaged {
                        attacker,
                        weapon: report.weapon,
                        amount,
                        bone: report.bone,
                        melee: report.melee,
                    },
                ));
                out.push(Out::To(
                    attacker,
                    ServerMessage::DamageResult {
                        target: report.target,
                        accepted: true,
                        reason: String::new(),
                    },
                ));
            }
            Some(reason) => {
                self.stats.hits_rejected += 1;
                info!(target: "ext", "hit refused: {attacker} -> {}: {reason}", report.target);
                out.push(Out::To(
                    attacker,
                    ServerMessage::DamageResult {
                        target: report.target,
                        accepted: false,
                        reason,
                    },
                ));
            }
        }
    }

    /// Takes a vehicle off the server for everyone; the world decides whether
    /// the player may (its own claim, nobody else inside).
    fn discard_vehicle(&mut self, world: &mut dyn World, player: u64, payload: &str) {
        let allowed = payload.len() <= 64
            && Limits::allow(&mut self.limits.script, player, SCRIPT_EVENT_BUCKET, SCRIPT_EVENT_REFILL_PER_SEC);
        let id = if allowed {
            serde_json::from_str::<(u64,)>(payload).ok().map(|(id,)| id)
        } else {
            None
        };
        let outcome = match id {
            Some(id) => world.discard_vehicle(player, id),
            None => Err("not a vehicle id, or too many requests"),
        };
        match outcome {
            Ok(()) => info!(target: "ext", "player {player} took vehicle {payload} away"),
            Err(reason) => {
                self.stats.script_events_rejected += 1;
                info!(target: "ext", "player {player} may not take vehicle {payload:?} away: {reason}");
            }
        }
    }

    /// The world decides whether this player answers for the vehicle.
    fn vehicle_damage(&mut self, world: &mut dyn World, player: u64, payload: &str) {
        let allowed = payload.len() <= 96
            && Limits::allow(&mut self.limits.script, player, SCRIPT_EVENT_BUCKET, SCRIPT_EVENT_REFILL_PER_SEC);
        let outcome = match serde_json::from_str::<(u64, u32, f32)>(payload) {
            Ok((id, flags, health)) if allowed => world.vehicle_damage(player, id, flags, health),
            _ => Err("not a damage report, or too many requests"),
        };
        match outcome {
            Ok(()) => debug!(target: "ext", "player {player} reported vehicle damage {payload}"),
            Err(reason) => {
                self.stats.script_events_rejected += 1;
                info!(target: "ext", "player {player}: vehicle damage {payload:?} refused: {reason}");
            }
        }
    }

    /// Why somebody is no longer at the wheel, as his own game saw it. It
    /// changes nothing, it is only written down; so the words that a client
    /// sends are cut and hold no line breaks.
    fn driver_out(&mut self, player: u64, payload: &str) {
        type Told = (bool, f32, String, u64, f32, f32, f32, f32, f32, f32, f32, i32, u32, String, String);
        fn words(text: &str) -> String {
            text.chars().filter(|c| *c == ' ' || c.is_ascii_graphic()).take(90).collect()
        }
        let allowed = payload.len() <= 480
            && Limits::allow(&mut self.limits.drivers, player, DRIVER_OUT_BUCKET, DRIVER_OUT_REFILL_PER_SEC);
        match serde_json::from_str::<Told>(payload) {
            Ok((dead, seconds, why, vehicle, x, y, z, speed, engine, body, health, wanted, border, state, by)) if allowed => {
                let name = self.names.get(&player).cloned().unwrap_or_default();
                let (what, why, state, by) = (if dead { "is dead in" } else { "is out of" }, words(&why), words(&state), words(&by));
                info!(
                    target: "ext",
                    "player {player} ({name}) {what} his car after {seconds:.1} s at the wheel, no key pressed: {why}; vehicle {vehicle} at {x:.1}, {y:.1}, {z:.1}, {speed:.1} m/s, engine {engine:.0}, body {body:.0}, health {health:.0}, wanted {wanted}, border {border} [{state}] {by}"
                );
            }
            _ => {
                self.stats.script_events_rejected += 1;
                info!(target: "ext", "player {player}: why he is out of his car was refused: not that, or too many of them");
            }
        }
    }

    /// The world decides whether this player's game may move the vehicle. Not
    /// counted against the scripts' event budget.
    fn vehicle_moved(&mut self, world: &mut dyn World, player: u64, payload: &str) {
        type Told = (u64, u32, f32, f32, f32, f32, f32, f32, f32, f32, f32, f32);
        let allowed = payload.len() <= 240
            && Limits::allow(&mut self.limits.moves, player, EMPTY_MOVE_BUCKET, EMPTY_MOVE_REFILL_PER_SEC);
        let outcome = match serde_json::from_str::<Told>(payload) {
            Ok((vehicle, seq, x, y, z, qx, qy, qz, qw, vx, vy, vz)) if allowed => {
                let moved = EmptyMove {
                    vehicle,
                    seq,
                    position: Vec3::new(x, y, z),
                    rotation: Quat { x: qx, y: qy, z: qz, w: qw },
                    velocity: Vec3::new(vx, vy, vz),
                };
                world.vehicle_moved(player, &moved)
            }
            _ => Err("not a vehicle's place, or too many of them"),
        };
        if let Err(reason) = outcome {
            self.stats.script_events_rejected += 1;
            debug!(target: "ext", "player {player}: vehicle moved {payload:?} refused: {reason}");
        }
    }

    /// The world decides which of these NPCs may move to this player's game.
    /// Not counted against the scripts' event budget: a fight sends a few a
    /// second, and the registry has its own limit.
    fn npc_engage(&mut self, world: &mut dyn World, player: u64, payload: &str) {
        let ids = if payload.len() <= 256 {
            serde_json::from_str::<Vec<u32>>(payload).ok().filter(|ids| !ids.is_empty() && ids.len() <= 16)
        } else {
            None
        };
        let outcome = match ids {
            Some(ids) => world.npc_engage(player, &ids),
            None => Err("not a list of NPC ids"),
        };
        match outcome {
            Ok(moved) => debug!(target: "ext", "player {player} engaged NPCs {payload}: {moved} moved"),
            Err(reason) => {
                self.stats.npc_engage_refused += 1;
                debug!(target: "ext", "player {player}: NPC engage {payload:?} refused: {reason}");
            }
        }
    }

    /// The admin menu: a JSON request from an admin player, answered to that
    /// player only. The server checks the admin flag on every request; the
    /// client cannot ask for it.
    fn admin_request(&mut self, world: &mut dyn World, player: u64, payload: &str, out: &mut Vec<Out>) {
        let parsed = (|| -> Result<(u64, String, Vec<Value>), String> {
            if payload.len() > MAX_SCRIPT_PAYLOAD {
                return Err("request too large".into());
            }
            let value: Value = serde_json::from_str(payload).map_err(|_| "not JSON".to_string())?;
            let Value::Array(mut items) = value else {
                return Err("not a request array".into());
            };
            if items.len() < 2 {
                return Err("request needs an id and an operation".into());
            }
            let id = items.remove(0).as_u64().ok_or("request id must be a number")?;
            let op = items
                .remove(0)
                .as_str()
                .map(str::to_string)
                .ok_or("operation must be a string")?;
            if op.is_empty() || op.len() > 32 {
                return Err("bad operation name".into());
            }
            Ok((id, op, items))
        })();
        let (id, op, args) = match parsed {
            Ok(parts) => parts,
            Err(error) => {
                self.stats.admin_refused += 1;
                warn!(target: "ext", "admin request from player {player} refused: {error}");
                // No trustworthy request id: answer 0 so a client can still show the error.
                self.admin_reply(player, 0, Err(error), out);
                return;
            }
        };
        let (admin, rights, name) = world.player(player).map(|p| (p.admin, p.rights, p.name)).unwrap_or_default();
        // Operations with a leading underscore are the server's own.
        let refused = if !admin || op.starts_with('_') {
            Some("this server does not mark you as an admin")
        } else if rights::needed(&op).is_some_and(|right| rights & right == 0) {
            Some("you are an admin here, but without the right to do this; the server owner can give it to you")
        } else {
            None
        };
        if let Some(refused) = refused {
            self.stats.admin_refused += 1;
            warn!(target: "ext", "admin request '{op}' from player {player} ({name}) refused: {refused}");
            self.admin_reply(player, id, Err(refused.into()), out);
            return;
        }
        if !Limits::allow(&mut self.limits.admin, player, ADMIN_BUCKET, ADMIN_REFILL_PER_SEC) {
            self.stats.admin_refused += 1;
            warn!(target: "ext", "admin {player} ({name}): {op} refused: too many requests");
            self.admin_reply(player, id, Err("too many admin requests; wait a moment".into()), out);
            return;
        }
        match self.admin_execute(world, player, &op, &args, out) {
            Ok(data) => {
                self.stats.admin_requests += 1;
                info!(target: "ext", "admin {player} ({name}): {op} -> {data}");
                if rights::needed(&op).is_some() {
                    self.write_audit(&op, &args, &name);
                }
                self.admin_reply(player, id, Ok(data), out);
            }
            Err(error) => {
                self.stats.admin_refused += 1;
                info!(target: "ext", "admin {player} ({name}): {op} refused: {error}");
                self.admin_reply(player, id, Err(error), out);
            }
        }
    }

    fn admin_reply(&mut self, player: u64, id: u64, result: Result<Value, String>, out: &mut Vec<Out>) {
        let mut text = match result {
            Ok(data) => serde_json::json!({"id": id, "ok": true, "data": data}).to_string(),
            Err(error) => serde_json::json!({"id": id, "ok": false, "error": error}).to_string(),
        };
        if text.len() > MAX_SCRIPT_PAYLOAD {
            text = serde_json::json!({"id": id, "ok": false, "error": "the server's answer is too large"}).to_string();
        }
        out.push(Out::To(
            player,
            ServerMessage::ScriptEvent {
                name: ADMIN_REPLY_EVENT.to_string(),
                payload: text,
            },
        ));
    }

    /// What an admin did in the game goes into the same list as what was done
    /// on the website.
    fn write_audit(&self, op: &str, args: &[Value], name: &str) {
        let Some(path) = &self.config.audit_log else {
            return;
        };
        let text = |value: Option<&Value>| match value {
            Some(Value::String(text)) => clean_text(text, 48),
            Some(value) => value.to_string(),
            None => String::new(),
        };
        let more: Vec<String> = args.iter().skip(1).map(|value| text(Some(value))).collect();
        let entry = serde_json::json!({
            "timestamp_ms": std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|at| at.as_millis() as u64)
                .unwrap_or(0),
            "action": op,
            "target": text(args.first()),
            "reason": format!("{} [in the game: {name}]", if more.is_empty() { "admin menu".into() } else { more.join(" ") }),
        });
        let written = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .and_then(|mut file| std::io::Write::write_all(&mut file, format!("{entry}\n").as_bytes()));
        if let Err(error) = written {
            warn!(target: "ext", "audit log {}: {error}", path.display());
        }
    }

    /// Tells a player's game which rights he has now: when he joins, and when
    /// an owner changes them while he plays.
    fn tell_rights(&self, world: &dyn World, player: u64, changed: bool, out: &mut Vec<Out>) {
        let rights = world.player(player).map(|p| p.rights).unwrap_or(0);
        if rights == 0 && !changed {
            return;
        }
        out.push(Out::To(
            player,
            ServerMessage::ScriptEvent {
                name: ADMIN_RIGHTS_EVENT.to_string(),
                payload: serde_json::json!({"rights": rights, "changed": changed}).to_string(),
            },
        ));
        if !changed {
            return;
        }
        let text = if rights == 0 {
            "You are no longer an admin on this server."
        } else if rights & rights::TOOLS != 0 {
            "You are an admin on this server now. F4 opens the menu; your controls are on its Server page. If F4 does nothing, join again."
        } else {
            "You are an admin on this server now. Your controls are on the Owners page of the website."
        };
        out.push(Out::To(
            player,
            ServerMessage::Event(WorldEvent::Chat {
                from: 0,
                name: "server".into(),
                text: text.into(),
            }),
        ));
    }

    /// One admin operation. Every one returns the JSON shown to the admin in
    /// the reply, or the reason it was refused. The loopback admin API calls
    /// this too, for owners who manage the server from the website.
    pub fn admin_execute(
        &mut self,
        world: &mut dyn World,
        player: u64,
        op: &str,
        args: &[Value],
        out: &mut Vec<Out>,
    ) -> Result<Value, String> {
        let world_json = |world: &dyn World| -> Value {
            let held = world.admin_held();
            let world = world.admin_world();
            serde_json::json!({
                "day": world.day,
                "clock": world.clock_seconds,
                "weather": world.weather,
                "revision": world.revision,
                "clock_held": held.clock,
                "weather_held": held.weather,
            })
        };
        match op {
            "status" => {
                let me = world.player(player);
                let running = self.scripts.resources.len();
                let available = self.available_resources().len();
                Ok(serde_json::json!({
                    "server": world.admin_server_name(),
                    "players": world.players().len(),
                    "vehicles": world.admin_vehicles().len(),
                    "tick": world.admin_tick(),
                    "npcs": world.admin_npcs(),
                    "allowlist": world.admin_allowlist(),
                    "resources": running,
                    "available": available,
                    "world": world_json(&*world),
                    "id": me.as_ref().map(|p| p.id).unwrap_or(player),
                    "name": me.as_ref().map(|p| p.name.clone()).unwrap_or_default(),
                }))
            }
            "players" => {
                let offset = arg_u64(args, 0).unwrap_or(0) as usize;
                let all = world.admin_players();
                let total = all.len();
                let page: Vec<Value> = all
                    .into_iter()
                    .skip(offset)
                    .take(ADMIN_PAGE)
                    .map(|p| {
                        serde_json::json!([
                            p.id,
                            clean_text(&p.name, 24),
                            p.admin,
                            p.health.round() as i64,
                            p.vehicle,
                            p.seat,
                            p.armor.round() as i64,
                            p.balance
                        ])
                    })
                    .collect();
                Ok(serde_json::json!({"total": total, "offset": offset, "page": ADMIN_PAGE, "players": page}))
            }
            "kick" => {
                let target = arg_u64(args, 0).ok_or("kick expects (player id)")?;
                let Some(victim) = world.player(target) else {
                    return Err("that player is not online".into());
                };
                world.kick(target, "kicked by a server administrator");
                Ok(serde_json::json!({"kicked": target, "name": clean_text(&victim.name, 24)}))
            }
            "where" => {
                let target = arg_u64(args, 0).ok_or("where expects (player id)")?;
                let found = world.player(target).ok_or("that player is not online")?;
                let at = found.position;
                Ok(serde_json::json!({"id": target, "name": clean_text(&found.name, 24), "x": at.x, "y": at.y, "z": at.z}))
            }
            "bring" => {
                let target = arg_u64(args, 0).ok_or("bring expects (player id)")?;
                if target == player {
                    return Err("you are here already".into());
                }
                let here = world.player(player).ok_or("your player is not in the world")?;
                let guest = world.player(target).ok_or("that player is not online")?;
                // Beside the admin, not inside him.
                let to = Vec3::new(here.position.x + 1.5, here.position.y, here.position.z + 0.3);
                world.admin_expect_at(target, to);
                let payload = serde_json::json!({"x": to.x, "y": to.y, "z": to.z, "by": clean_text(&here.name, 24)});
                out.push(Out::To(target, ServerMessage::ScriptEvent {
                    name: ADMIN_BRING_EVENT.into(),
                    payload: payload.to_string(),
                }));
                Ok(serde_json::json!({"brought": target, "name": clean_text(&guest.name, 24)}))
            }
            "ban" => {
                let target = arg_u64(args, 0).ok_or("ban expects (player id)")?;
                if target == player {
                    return Err("you cannot ban yourself".into());
                }
                let Some(victim) = world.player(target) else {
                    return Err("that player is not online".into());
                };
                if !world.admin_ban(target) {
                    return Err("the server did not ban that player".into());
                }
                Ok(serde_json::json!({"banned": target, "name": clean_text(&victim.name, 24)}))
            }
            "allow" | "block" => {
                let name = clean_text(&arg_text(args, 0), crate::protocol::MAX_NAME_LEN);
                if name.is_empty() {
                    return Err(format!("{op} expects (player name)"));
                }
                let ok = if op == "allow" {
                    world.admin_allow(&name)
                } else {
                    world.admin_block(&name)
                };
                if !ok {
                    return Err("the server refused that name".into());
                }
                Ok(serde_json::json!({"name": name, "allowed": op == "allow"}))
            }
            "grant" => {
                let target = arg_u64(args, 0).ok_or("grant expects (player id, amount)")?;
                let amount = arg_i64(args, 1).ok_or("grant expects (player id, amount)")?;
                if amount == 0 || !(-ADMIN_MAX_GRANT..=ADMIN_MAX_GRANT).contains(&amount) {
                    return Err(format!("amount must be between -{ADMIN_MAX_GRANT} and {ADMIN_MAX_GRANT}"));
                }
                if world.player(target).is_none() {
                    return Err("that player is not online".into());
                }
                if !world.admin_grant(target, amount) {
                    return Err("the server refused the grant".into());
                }
                Ok(serde_json::json!({"player": target, "amount": amount}))
            }
            "announce" => {
                let text = clean_text(&arg_text(args, 0), 200);
                if text.is_empty() {
                    return Err("announce expects (text)".into());
                }
                out.push(Out::All(ServerMessage::Event(WorldEvent::Announcement { text: text.clone() })));
                Ok(serde_json::json!({"announced": text}))
            }
            "allowlist" => {
                let on = args
                    .first()
                    .and_then(Value::as_bool)
                    .ok_or("allowlist expects (true or false)")?;
                world.admin_set_allowlist(on);
                Ok(serde_json::json!({"allowlist": on}))
            }
            "world" => Ok(world_json(&*world)),
            "set_time" => {
                let hour = arg_u64(args, 0).ok_or("set_time expects (hour, minute)")?;
                let minute = arg_u64(args, 1).unwrap_or(0);
                if hour > 23 || minute > 59 {
                    return Err("time must be hour 0-23 and minute 0-59".into());
                }
                if !world.admin_set_time(hour as u32, minute as u32) {
                    return Err("the server refused that time".into());
                }
                Ok(world_json(&*world))
            }
            "set_weather" => {
                let index = arg_u64(args, 0).ok_or("set_weather expects (weather index)")?;
                if index > 255 || !world.admin_set_weather(index as u8) {
                    return Err("weather must be 0-8".into());
                }
                Ok(world_json(&*world))
            }
            "hold_time" | "hold_weather" => {
                let on = args
                    .first()
                    .and_then(Value::as_bool)
                    .ok_or("it expects (true or false)")?;
                let mut hold = world.admin_held();
                if op == "hold_time" {
                    hold.clock = on;
                } else {
                    hold.weather = on;
                }
                if !world.admin_hold(hold) {
                    return Err("this server cannot hold its clock or weather".into());
                }
                Ok(world_json(&*world))
            }
            "vehicles" => {
                let offset = arg_u64(args, 0).unwrap_or(0) as usize;
                let mut all = world.admin_vehicles();
                all.sort_by_key(|v| v.id);
                let total = all.len();
                let page: Vec<Value> = all
                    .into_iter()
                    .skip(offset)
                    .take(ADMIN_VEHICLE_PAGE)
                    .map(|v| {
                        let seats = v.occupants.iter().filter(|o| o.player != 0).count();
                        serde_json::json!([
                            v.id,
                            format!("{:016x}", v.model),
                            v.driver,
                            v.owner,
                            seats
                        ])
                    })
                    .collect();
                Ok(serde_json::json!({"total": total, "offset": offset, "page": ADMIN_VEHICLE_PAGE, "vehicles": page}))
            }
            "spawn_vehicle" => {
                let model = match args.first() {
                    Some(Value::Number(number)) => number.as_u64().unwrap_or(0),
                    Some(Value::String(text)) => crate::protocol::parse_model_key(text).unwrap_or(0),
                    _ => 0,
                };
                if model == 0 {
                    return Err("spawn_vehicle expects (model key in hex or decimal)".into());
                }
                let refused = "the server refused the spawn (vehicle limit or missing spawn)";
                let vehicle = if args.len() >= 4 {
                    // The F4 menu says where: in front of the admin, on the road.
                    let number = |i: usize| args.get(i).and_then(Value::as_f64).unwrap_or(f64::NAN) as f32;
                    let at = Vec3::new(number(1), number(2), number(3));
                    let yaw = args.get(4).and_then(Value::as_f64).unwrap_or(0.0) as f32;
                    let keep = args.get(5).and_then(Value::as_bool).unwrap_or(false);
                    let look = args.get(6).and_then(Value::as_str).unwrap_or("");
                    if !at.is_finite() || !yaw.is_finite() || !(look.is_empty() || carlooks::is_look(look)) {
                        return Err("spawn_vehicle expects (model, x, y, z, heading, keep the ones before, look)".into());
                    }
                    let made = world.admin_spawn_vehicle_here(player, model, at, yaw, keep).ok_or(refused)?;
                    if !look.is_empty() {
                        self.cars.made(made.id, look);
                    }
                    made
                } else {
                    let at = world
                        .player(player)
                        .map(|p| p.position)
                        .ok_or("your player is not in the world")?;
                    world.admin_spawn_vehicle(model, at).ok_or(refused)?
                };
                Ok(serde_json::json!({
                    "vehicle": vehicle.id,
                    "model": format!("{:016x}", vehicle.model),
                }))
            }
            "tidy_vehicles" => Ok(serde_json::json!({"removed": world.admin_tidy_vehicles(player)})),
            "remove_vehicle" => {
                let id = arg_u64(args, 0).ok_or("remove_vehicle expects (vehicle id)")?;
                if !world.admin_remove_vehicle(id) {
                    return Err("there is no such vehicle".into());
                }
                Ok(serde_json::json!({"removed": id}))
            }
            "resources" => {
                // As many names from `offset` on as fit into one answer, with the
                // ones of them that run. `next`: where to go on, 0 at the end.
                let offset = arg_u64(args, 0).unwrap_or(0) as usize;
                let running = self.scripts.resources.clone();
                let mut names = running.clone();
                names.extend(self.available_resources().into_iter().filter(|name| !running.contains(name)));
                names.sort();
                let total = names.len();
                let mut here: Vec<&String> = Vec::new();
                let mut length = 0;
                for name in names.iter().skip(offset) {
                    // A running one is named in both lists.
                    length += (name.len() + 3) * if running.contains(name) { 2 } else { 1 };
                    if length > 430 && !here.is_empty() {
                        break;
                    }
                    here.push(name);
                }
                let next = offset + here.len();
                Ok(serde_json::json!({
                    "running": here.iter().filter(|name| running.contains(name)).collect::<Vec<_>>(),
                    "available": here,
                    "offset": offset,
                    "next": if next < total { next } else { 0 },
                    "total_available": total,
                    "total_running": running.len(),
                }))
            }
            "restart" => {
                if world.admin_restart() {
                    Ok(serde_json::json!({"restarting": true}))
                } else {
                    Err("this server cannot restart itself".into())
                }
            }
            "stop" => {
                if world.admin_stop() {
                    Ok(serde_json::json!({"stopping": true}))
                } else {
                    Err("this server cannot stop itself".into())
                }
            }
            "resource" => {
                let action = arg_text(args, 0);
                let name = arg_text(args, 1);
                let available = self.available_resources();
                match action.as_str() {
                    "start" | "restart" => {
                        if !available.iter().any(|n| *n == name) {
                            return Err(format!("no resource named {name:?} in the resources folder"));
                        }
                        out.extend(self.start_resource(world, &name));
                        if self.scripts.resources.iter().any(|n| *n == name) {
                            Ok(serde_json::json!({
                                "resource": name,
                                "action": if action == "restart" { "restarted" } else { "started" },
                            }))
                        } else {
                            Err(format!("{name} did not start; the server log has the script error"))
                        }
                    }
                    "stop" => {
                        if !self.scripts.resources.iter().any(|n| *n == name) {
                            return Err(format!("resource {name:?} is not running"));
                        }
                        out.extend(self.stop_resource(world, &name));
                        self.held.insert(name.clone());
                        Ok(serde_json::json!({"resource": name, "action": "stopped"}))
                    }
                    _ => Err("resource expects (start|stop|restart, name)".into()),
                }
            }
            // From the admin API only: this player's rights changed.
            "_rights" if player == 0 => {
                let target = arg_u64(args, 0).ok_or("_rights expects (player id)")?;
                self.tell_rights(&*world, target, true, out);
                Ok(Value::Null)
            }
            _ => Err(format!("unknown admin operation {op:?}")),
        }
    }

    /// Resource folders on disk (a folder with `resource.json`, not starting
    /// with `_` or `.`), sorted; what the admin menu can start.
    fn available_resources(&self) -> Vec<String> {
        let Some(dir) = self.config.resources_dir.clone() else {
            return Vec::new();
        };
        let mut names: Vec<String> = match fs::read_dir(&dir) {
            Ok(entries) => entries
                .filter_map(Result::ok)
                .filter(|entry| entry.path().join("resource.json").is_file())
                .filter_map(|entry| entry.file_name().to_str().map(str::to_string))
                .filter(|name| !name.starts_with('_') && !name.starts_with('.'))
                .collect(),
            Err(_) => return Vec::new(),
        };
        names.sort();
        names
    }

    /// The scripts' answer goes out with a later `tick`.
    fn script_event(&mut self, player: u64, name: &str, payload: &str) {
        let args = if name.is_empty() || name.len() > MAX_SCRIPT_EVENT_NAME || payload.len() > MAX_SCRIPT_PAYLOAD {
            None
        } else if !Limits::allow(&mut self.limits.script, player, SCRIPT_EVENT_BUCKET, SCRIPT_EVENT_REFILL_PER_SEC) {
            None
        } else {
            match serde_json::from_str::<Value>(payload) {
                Ok(Value::Array(args)) => Some(args),
                Ok(other) => Some(vec![other]),
                Err(_) => None,
            }
        };
        let Some(args) = args else {
            self.stats.script_events_rejected += 1;
            warn!(target: "ext", "script event {name:?} from player {player} refused ({} bytes)", payload.len());
            return;
        };
        self.stats.script_events_in += 1;
        self.scripts.post(Request::Net(name.to_string(), Some(player), args));
    }

    fn chat(&mut self, world: &mut dyn World, player: u64, text: &str, out: &mut Vec<Out>) -> bool {
        let text = text.trim();
        let (rights, name) = world.player(player).map(|p| (p.rights, p.name)).unwrap_or_default();
        if let Some(command_line) = text.strip_prefix('/') {
            let command = command_line.split_whitespace().next().unwrap_or("").to_ascii_lowercase();
            if let Some(reply) = self.builtin_command(world, player, rights, &command, command_line, out) {
                out.push(Out::To(
                    player,
                    ServerMessage::Event(WorldEvent::Chat {
                        from: 0,
                        name: "server".into(),
                        text: reply,
                    }),
                ));
                return true;
            }
            if let Some(info) = self.scripts.commands.get(&command).cloned() {
                if info.restricted && rights & rights::IN_GAME == 0 {
                    out.push(Out::To(
                        player,
                        ServerMessage::Event(WorldEvent::Chat {
                            from: 0,
                            name: "server".into(),
                            text: format!("/{command} is for server admins"),
                        }),
                    ));
                    return true;
                }
                self.stats.commands_run += 1;
                info!(target: "ext", "player {player} ({name}) runs /{command} from {}", info.resource);
                out.extend(self.scripts.call(world, Request::Command(player, command, text.to_string())).outs);
                return true;
            }
            return false;
        }
        if !self.scripts.listening() {
            return false;
        }
        let reply = self.scripts.call(
            world,
            Request::Emit("chatMessage".into(), vec![Value::from(player), Value::from(name.clone()), Value::from(text)]),
        );
        out.extend(reply.outs);
        let keep = reply.keep;
        if !keep {
            info!(target: "ext", "chat from {player} ({name}) held back by a script");
        }
        !keep
    }

    /// `/resources`, `/start <name>`, `/stop <name>`, `/restart <name>` for admins.
    fn builtin_command(
        &mut self,
        world: &mut dyn World,
        player: u64,
        rights: u16,
        command: &str,
        line: &str,
        out: &mut Vec<Out>,
    ) -> Option<String> {
        if matches!(command, "maps" | "map") && !self.places.places().is_empty() {
            return Some(self.map_command(world, player, rights, command, line, out));
        }
        if !matches!(command, "resources" | "start" | "stop" | "restart") {
            return None;
        }
        if rights & rights::RESOURCES == 0 {
            return Some(format!("/{command} is for server admins with the right to run resources"));
        }
        let target = line.split_whitespace().nth(1).unwrap_or("").to_string();
        info!(target: "ext", "admin {player} runs /{command} {target}");
        if command != "resources" && !target.is_empty() {
            let name = world.player(player).map(|p| p.name).unwrap_or_default();
            self.write_audit("resource", &[Value::from(command), Value::from(target.clone())], &name);
        }
        Some(match command {
            "resources" => {
                let running = self.scripts.resources.clone();
                format!("{} resource(s) running: {}", running.len(), running.join(", "))
            }
            _ if target.is_empty() => format!("/{command} <resource>"),
            "stop" => {
                out.extend(self.stop_resource(world, &target));
                self.held.insert(target.clone());
                format!("stopped {target}")
            }
            _ => {
                out.extend(self.start_resource(world, &target));
                if self.scripts.resources.contains(&target) {
                    format!("started {target}")
                } else {
                    format!("{target} did not start; see the server log")
                }
            }
        })
    }

    /// `/maps` and `/map <name> [player id | all]`: one's own way to another map
    /// is the menu's; whoever may bring players somewhere sends others too.
    /// `/map here <name>` puts one into the city, before whoever says it, and
    /// `/map away <name>` takes it back out: that takes the right for the world.
    fn map_command(&mut self, world: &mut dyn World, player: u64, rights: u16, command: &str, line: &str, out: &mut Vec<Out>) -> String {
        let mut words = line.split_whitespace().skip(1);
        let (map, whom) = (words.next().unwrap_or(""), words.next().unwrap_or(""));
        if command == "maps" || map.is_empty() {
            let people = self.places.people();
            let all = self.places.places().iter().map(|p| format!("{} ({})", p.name, people.get(&p.name).copied().unwrap_or(0))).collect::<Vec<_>>();
            return format!("maps: {}. /map NAME takes you there, /map home back", all.join(", "));
        }
        if matches!(map.to_ascii_lowercase().as_str(), "here" | "away") && !whom.is_empty() {
            if rights & rights::WORLD == 0 {
                return format!("/map {map} is for server admins who may change the world");
            }
            let Some(id) = self.places.find(whom).map(|p| p.id) else {
                return format!("there is no map {whom}; /maps lists them");
            };
            let name = world.player(player).map(|p| p.name).unwrap_or_default();
            let done = if map.eq_ignore_ascii_case("here") { self.places.put_before(player, id, out) } else { self.places.put(id, None, &name, out) };
            return done.err().unwrap_or_default();
        }
        let home = matches!(map.to_ascii_lowercase().as_str(), "home" | "back" | "city");
        let Some(id) = (if home { Some(0) } else { self.places.find(map).map(|p| p.id) }) else {
            return format!("there is no map {map}; /maps lists them");
        };
        if whom.is_empty() {
            self.places.request(world, player, &serde_json::json!(["go", id]).to_string(), out);
            return String::new();
        }
        if rights & rights::TOOLS == 0 {
            return "only admins with the tools of the F4 menu send others".into();
        }
        let whom: Vec<u64> = if whom.eq_ignore_ascii_case("all") { world.players().iter().map(|p| p.id).collect() } else { whom.parse().into_iter().collect() };
        let sent = whom.iter().filter(|p| self.places.send(**p, id, None, 0.0, out).is_ok()).count();
        info!(target: "maps", "admin {player} sends {sent} player(s) to {}", if home { "the game's own world" } else { map });
        format!("{sent} player(s) are on their way")
    }

    /// What the scripts wanted sent since the last call, and the next round of
    /// their timers and ticks; saves appearances and script data every few
    /// seconds when something changed.
    pub fn tick(&mut self, world: &mut dyn World) -> Vec<Out> {
        let mut out = self.scripts.collect(world);
        self.reload_changed(world, &mut out);
        for call in std::mem::take(&mut self.scripts.maps) {
            self.map.script(call, &mut out);
        }
        self.map.tick(world, &mut out);
        for call in std::mem::take(&mut self.scripts.goes) {
            self.places.script(call, &mut out);
        }
        if self.places.tick(&mut out) {
            self.scripts.send(ToScripts::Places((self.places.for_scripts(), self.places.marks_for_scripts())));
            self.scripts.post(Request::Emit("mapsChanged".into(), Vec::new()));
        }
        for news in self.places.take_news() {
            let (event, args) = match news {
                MapsNews::Entered(player, map) => ("mapEntered", vec![Value::from(player), Value::from(map)]),
                MapsNews::Left(player, map) => ("mapLeft", vec![Value::from(player), Value::from(map)]),
                MapsNews::Failed(player, map, why) => ("mapFailed", vec![Value::from(player), Value::from(map), Value::from(why)]),
            };
            self.scripts.post(Request::Emit(event.into(), args));
        }
        self.cars.tick(world, &mut out);
        self.npcs.tick(world, &mut out);
        for news in self.map.take_news() {
            let (event, args) = match news {
                MapNews::Placed(player, marker) => ("markerPlaced", vec![Value::from(player), marker]),
                MapNews::Removed(player, id) => ("markerRemoved", vec![Value::from(player), Value::from(id)]),
                MapNews::Destination(player, vehicle, at) => (
                    "destinationSet",
                    vec![
                        Value::from(player),
                        Value::from(vehicle),
                        at.map_or(Value::Null, |at| serde_json::json!({"x": at.x, "y": at.y, "z": at.z})),
                    ],
                ),
            };
            self.scripts.post(Request::Emit(event.into(), args));
        }
        self.stats.map = self.map.stats();
        self.stats.maps = self.places.people();
        self.scripts.post_tick();
        if self.last_save.elapsed() >= SAVE_EVERY {
            self.last_save = Instant::now();
            self.save();
        }
        out
    }

    /// Writes the appearances (and asks the script thread to write the
    /// resources' data) now.
    #[allow(dead_code)]
    pub fn save_now(&mut self, world: &mut dyn World) {
        self.scripts.call(world, Request::SaveData);
        self.save();
    }

    fn save(&mut self) {
        if !self.stored_dirty {
            return;
        }
        self.stored_dirty = false;
        let Some(path) = self.config.appearance_store.clone() else {
            return;
        };
        if let Some(dir) = path.parent() {
            let _ = fs::create_dir_all(dir);
        }
        let text = serde_json::to_string(&self.stored).unwrap_or_else(|_| "{}".into());
        let temp = path.with_extension("json.tmp");
        match fs::write(&temp, text).and_then(|_| fs::rename(&temp, &path)) {
            Ok(()) => info!(target: "ext", "saved {} appearance(s) to {}", self.stored.len(), path.display()),
            Err(error) => warn!(target: "ext", "{}: {error}", path.display()),
        }
    }

    pub fn shutdown(&mut self, world: &mut dyn World) {
        self.scripts.call(world, Request::StopAll);
        self.scripts.call(world, Request::SaveData);
        self.save();
    }
}

fn character_key(name: &str) -> String {
    name.trim().to_lowercase()
}

fn valid_resource_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_RESOURCE_NAME
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

fn valid_script_path(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    !path.is_empty()
        && path.len() <= 96
        && !path.starts_with('/')
        && !path.starts_with('\\')
        && !path.contains(':')
        && path.split(['/', '\\']).all(|part| !part.is_empty() && part != ".." && part != ".")
        && (lower.ends_with(".lua") || lower.ends_with(".js"))
}

/// What somebody has to read to find the mistake: the file, the line and what is wrong there. How the script got to it is in the log.
fn in_short(folder: &Path, error: &str) -> String {
    let line = error.lines().next().unwrap_or_default().trim_end_matches(" (native)");
    let line = ["syntax error: ", "runtime error: "].iter().find_map(|kind| line.split_once(kind)).map_or(line, |(_, after)| after);
    // It is said which resource it is about: the file is enough here.
    let name = folder.file_name().map(|n| format!("{}/", n.to_string_lossy())).unwrap_or_default();
    let whole = format!("{}{}", folder.display(), std::path::MAIN_SEPARATOR);
    clean_text(&line.replacen(&whole, "", 1).replacen(&name, "", 1), 200)
}

/// The files that are others now, new or gone.
fn changed_files(old: &[ScriptFile], new: &[ScriptFile]) -> Vec<String> {
    let mut out: Vec<String> = new.iter().filter(|f| !old.contains(f)).chain(old.iter().filter(|f| !new.iter().any(|n| n.path == f.path))).map(|f| f.path.clone()).collect();
    if out.is_empty() && old != new {
        out.push("resource.json".into());  // the same files in another order
    }
    out
}

fn load_resource(dir: &Path, name: &str) -> Result<LoadedResource, String> {
    if !valid_resource_name(name) {
        return Err("resource names are 1-32 letters, digits, '-' or '_'".into());
    }
    let root = dir.join(name);
    let manifest_path = root.join("resource.json");
    let text = fs::read_to_string(&manifest_path).map_err(|error| format!("{}: {error}", manifest_path.display()))?;
    let manifest: ResourceManifest =
        serde_json::from_str(&text).map_err(|error| format!("{}: {error}", manifest_path.display()))?;
    let read = |paths: &[String]| -> Result<Vec<ScriptFile>, String> {
        let mut files = Vec::new();
        for path in paths {
            if !valid_script_path(path) {
                return Err(format!("{path}: script paths are relative .lua or .js files inside the resource"));
            }
            let source = fs::read_to_string(root.join(path)).map_err(|error| format!("{path}: {error}"))?;
            files.push(ScriptFile::new(path.replace('\\', "/"), source));
        }
        Ok(files)
    };
    let server = read(&manifest.server_scripts)?;
    let client = read(&manifest.client_scripts)?;
    let client_bytes: usize = client.iter().map(|f| f.source.len()).sum();
    if client_bytes > MAX_CLIENT_SCRIPT_BYTES {
        return Err(format!("client scripts are {client_bytes} bytes (limit {MAX_CLIENT_SCRIPT_BYTES})"));
    }
    Ok(LoadedResource {
        name: name.to_string(),
        server,
        client,
    })
}

/// `ResourceStart` and the `ResourceChunk`s of a resource's client scripts.
fn client_resource_messages(resource: &LoadedResource) -> Vec<ServerMessage> {
    let parts: Vec<&[u8]> = resource.client.iter().map(|f| f.source.as_bytes()).collect();
    let mut messages = vec![ServerMessage::ResourceStart {
        name: resource.name.clone(),
        files: resource
            .client
            .iter()
            .map(|f| (f.path.clone(), f.source.len() as u32))
            .collect(),
        hash: fnv1a64(&parts),
    }];
    for (index, file) in resource.client.iter().enumerate() {
        let bytes = file.source.as_bytes();
        let mut offset = 0usize;
        while offset < bytes.len() {
            let end = (offset + RESOURCE_CHUNK_BYTES).min(bytes.len());
            messages.push(ServerMessage::ResourceChunk {
                name: resource.name.clone(),
                file: index as u16,
                offset: offset as u32,
                data: bytes[offset..end].to_vec(),
            });
            offset = end;
        }
    }
    messages
}

#[cfg(test)]
#[path = "extensions_tests.rs"]
mod tests;
