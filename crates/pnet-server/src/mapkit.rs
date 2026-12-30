//! The map kit (0.4.0): markers players put on the map for each other, one
//! destination for everybody in a vehicle, and where the other players are.
//!
//! All of it travels in one reserved script event, `leonida:map`. A game says
//! `hello` once and only then gets anything, so older games and older servers
//! go on as before. docs/MAP.md has the messages.
//!
//! It is made for a full server. Nobody gets the whole list of markers: a game
//! shows the `SHOWN` that matter most to its player (their own, those of the
//! people in their vehicle, then the nearest), and what changed for whom is
//! worked out a slice of the players at a time, so one call never holds the
//! server up.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use serde::Serialize;
use serde_json::{json, Value};
use tracing::{debug, info, warn};

use super::{arg_text, arg_u64, clean_text, rights, Bucket, Out, World};
use crate::protocol::{ServerMessage, Vec3, MAX_SCRIPT_PAYLOAD};

/// `["hello", 1]`, `["add", ref, kind, colour, x, y, z, who, label]`,
/// `["del", id]`, `["clear"]`, `["way", x, y, z]`, `["way"]`, `["way?"]`,
/// `["look", x, y]`, `["track", id, ...]`, `["who", id, ...]`,
/// `["find", text]` from a game; `{"rules"|"add"|"del"|"ok"|"no"|"way"|"far"|
/// "seen"|"gone"|"names"|"found": ...}` to it.
pub const MAP_EVENT: &str = "leonida:map";
/// Markers one game shows at most.
pub const SHOWN: usize = 64;
/// Longest label, in characters.
pub const LABEL: usize = 24;
/// What a marker can look like: the game's own six marker shapes, its icons,
/// and its emoji. mod/eagle-eye-mapkit.hpp has the same list with the picture
/// for each, and mod/tests/mapkit_test.cpp compares the two.
pub const KINDS: &[&str] = &[
    "star", "heart", "diamond", "circle", "square", "triangle", "danger", "attention", "info", "target", "cash", "chest",
    "gun", "car", "boat", "plane", "home", "food", "fuel", "clothes", "parking", "fish", "clock", "wanted", "fire",
    "skull", "party", "burger", "beer", "police", "camera", "eyes", "thumbsup", "bomb", "money", "phone",
];
/// Scripts may also give a colour as "#rrggbb".
pub const COLOURS: &[&str] = &["pink", "red", "orange", "yellow", "green", "teal", "blue", "purple", "white", "grey"];

const NEAR: f32 = 500.0;
const PLACE_BUCKET: f32 = 14.0;
const PLACE_PER_SEC: f32 = 0.5;
const ASK_BUCKET: f32 = 20.0;
const ASK_PER_SEC: f32 = 4.0;
/// A vehicle nobody sits in keeps its destination and its markers this long.
const EMPTY_VEHICLE: Duration = Duration::from_secs(300);
/// How often a player's choice of the nearest markers is made again.
const CHOOSE_AGAIN: Duration = Duration::from_secs(3);
const GRID: f32 = 1000.0;
/// The map ends well inside this.
const WORLD_EDGE: f32 = 30_000.0;

/// Whose markers others may see, and whether players are on the map.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Reach {
    /// No markers from players. Scripts still make them.
    Off,
    /// Only the people in the same vehicle.
    Car,
    /// They and everybody near.
    Near,
    All,
}

impl Reach {
    pub fn parse(text: &str) -> Option<Self> {
        Some(match text.trim().to_ascii_lowercase().as_str() {
            "off" | "none" | "0" => Reach::Off,
            "car" | "vehicle" => Reach::Car,
            "near" => Reach::Near,
            "all" | "everybody" | "everyone" => Reach::All,
            _ => return None,
        })
    }
}

/// The servers' command line options for the map.
#[derive(clap::Args, Clone, Debug)]
pub struct MapArgs {
    /// The most people a player's marker on the map may be for: all, near
    /// (500 m), car, or off for no markers from players. Admins and scripts
    /// may always mark something for everybody.
    #[arg(long, default_value = "all", value_parser = |text: &str| Reach::parse(text).ok_or("all, near, car or off"))]
    pub map_markers: Reach,
    /// Markers one player may have on the map at a time.
    #[arg(long, default_value_t = 10)]
    pub map_markers_each: usize,
    /// Leave players who are out of sight off the others' maps.
    #[arg(long)]
    pub no_map_players: bool,
}

impl Default for MapArgs {
    fn default() -> Self {
        Self {
            map_markers: Reach::All,
            map_markers_each: 10,
            no_map_players: false,
        }
    }
}

impl From<MapArgs> for MapConfig {
    fn from(args: MapArgs) -> Self {
        Self {
            markers: args.map_markers,
            each: args.map_markers_each,
            players: !args.no_map_players,
            ..Self::default()
        }
    }
}

#[derive(Clone, Debug)]
pub struct MapConfig {
    /// The widest audience a player's marker may have (admins: always all).
    pub markers: Reach,
    /// Markers one player may have at a time.
    pub each: usize,
    /// Tell games where the players are that they do not see.
    pub players: bool,
    /// Markers from players go after this long.
    pub lifetime: Duration,
}

impl Default for MapConfig {
    fn default() -> Self {
        Self {
            markers: Reach::All,
            each: 10,
            players: true,
            lifetime: Duration::from_secs(2 * 3600),
        }
    }
}

/// Where a player is and goes, and in which vehicle.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Spot {
    pub id: u64,
    pub position: Vec3,
    pub velocity: Vec3,
    /// The way they face: radians, counter-clockwise from north.
    pub yaw: f32,
    pub vehicle: u64,
    pub seat: u8,
    pub dead: bool,
}

impl Spot {
    fn speed(&self) -> f32 {
        self.velocity.x.hypot(self.velocity.y)
    }

    /// The way they go, or face while they stand.
    fn heading(&self) -> f32 {
        if self.speed() > 2.0 {
            (-self.velocity.x).atan2(self.velocity.y)
        } else {
            self.yaw
        }
    }
}

/// Who sees a marker.
#[derive(Clone, Debug, PartialEq)]
enum Who {
    All,
    Near,
    /// Everybody in this vehicle.
    Car(u64),
    /// One player: scripts only.
    Player(u64),
}

#[derive(Clone, Debug)]
struct Marker {
    kind: String,
    colour: String,
    label: String,
    at: Vec3,
    who: Who,
    /// 0 for a script's.
    owner: u64,
    /// The player's name, or the resource's.
    by: String,
    script: bool,
    until: Option<Instant>,
    /// As it goes to a game.
    line: String,
}

impl Marker {
    fn write(&mut self, id: u32) {
        let who = match self.who {
            Who::All => "all",
            Who::Near => "near",
            Who::Car(_) => "car",
            Who::Player(_) => "me",
        };
        let round = |v: f32| (f64::from(v) * 10.0).round() / 10.0;
        self.line = json!([
            id,
            self.owner,
            self.kind,
            self.colour,
            round(self.at.x),
            round(self.at.y),
            round(self.at.z),
            who,
            self.label,
            self.by
        ])
        .to_string();
    }
}

#[derive(Clone, Debug)]
struct Way {
    at: Vec3,
    by: u64,
    name: String,
}

#[derive(Debug, Default)]
struct Listener {
    /// Markers its game has, sorted.
    has: Vec<u32>,
    /// `changes` at the last look.
    seen: u64,
    vehicle: u64,
    looked: Option<Instant>,
    far_at: Option<Instant>,
    had_far: bool,
    /// Where on the open map the player looks, and until when that counts.
    looks_at: Option<(Vec3, Instant)>,
    /// Players this one wants to see wherever they are.
    tracks: Vec<u64>,
    tracked_at: Option<Instant>,
}

#[derive(Clone, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MapStats {
    pub games: usize,
    pub markers: usize,
    pub destinations: usize,
    pub markers_made: u64,
    pub markers_refused: u64,
    pub destinations_set: u64,
}

/// What a script asks for. The script thread knows a marker's number at once
/// (`next_id`); the server carries it out with its next call.
#[derive(Clone, Debug)]
pub enum MapCall {
    Add {
        id: u32,
        resource: String,
        def: Value,
    },
    Change {
        id: u32,
        resource: String,
        def: Value,
    },
    Remove {
        resource: String,
        /// None: all of the resource.
        id: Option<u32>,
    },
    /// A destination for a player's game, or none.
    Destination {
        player: u64,
        at: Option<Vec3>,
        by: String,
    },
}

/// Numbers for markers, of players and scripts alike.
pub fn next_id() -> u32 {
    static NEXT: AtomicU32 = AtomicU32::new(1);
    loop {
        let id = NEXT.fetch_add(1, Ordering::Relaxed) & 0x7FFF_FFFF;
        if id != 0 {
            return id;
        }
    }
}

/// What happened, for the scripts.
#[derive(Clone, Debug, PartialEq)]
pub enum MapNews {
    Placed(u64, Value),
    Removed(u64, u32),
    Destination(u64, u64, Option<Vec3>),
}

/// The markers by what a player's choice of them starts from.
#[derive(Default)]
struct Index {
    owner: HashMap<u64, Vec<u32>>,
    car: HashMap<u64, Vec<u32>>,
    /// Scripts' markers for one player.
    player: HashMap<u64, Vec<u32>>,
    all: Squares,
    near: Squares,
}

#[derive(Default)]
struct Squares {
    count: usize,
    map: HashMap<(i32, i32), Vec<u32>>,
}

impl Squares {
    fn put(&mut self, at: Vec3, id: u32) {
        self.count += 1;
        self.map.entry(square(at)).or_default().push(id);
    }

    fn take(&mut self, at: Vec3, id: u32) {
        self.count -= usize::from(take_from(&mut self.map, square(at), id));
    }

    /// The ids from `at` outwards, square by square, until `each` says stop.
    /// It says so between rings, so what it has by then is the nearest.
    fn outwards(&self, at: Vec3, rings: i32, mut each: impl FnMut(&[u32]) -> bool, mut enough: impl FnMut(i32) -> bool) {
        let (cx, cy) = square(at);
        for ring in 0..=rings {
            for x in cx - ring..=cx + ring {
                let whole_column = (x - cx).abs() == ring;
                let mut y = cy - ring;
                while y <= cy + ring {
                    if let Some(ids) = self.map.get(&(x, y)) {
                        if !each(ids) {
                            return;
                        }
                    }
                    y += if whole_column || ring == 0 { 1 } else { 2 * ring };
                }
            }
            if enough(ring) {
                return;
            }
        }
    }
}

fn take_from<K: std::hash::Hash + Eq>(map: &mut HashMap<K, Vec<u32>>, key: K, id: u32) -> bool {
    let Some(ids) = map.get_mut(&key) else {
        return false;
    };
    let before = ids.len();
    ids.retain(|own| *own != id);
    let took = ids.len() != before;
    if ids.is_empty() {
        map.remove(&key);
    }
    took
}

/// Most markers one look goes through to find the nearest.
const LOOK_AT: usize = 4_000;

pub struct MapKit {
    config: MapConfig,
    markers: HashMap<u32, Marker>,
    index: Index,
    /// Markers for people near, by where their owners were at the last reading.
    near_owners: HashMap<(i32, i32), Vec<(Vec3, u32)>>,
    /// Who asked for the destination of which vehicle: they got in.
    riders: HashMap<u64, Vec<u64>>,
    ways: HashMap<u64, Way>,
    games: HashMap<u64, Listener>,
    /// Players with a game that knows the kit, in the order they are looked at.
    round: Vec<u64>,
    turn: usize,
    /// Counts what changed about markers.
    changes: u64,
    place: HashMap<u64, Bucket>,
    ask: HashMap<u64, Bucket>,
    last: Option<Instant>,
    swept: Option<Instant>,
    empty_since: HashMap<u64, Instant>,
    spots: Spots,
    /// Everybody's name, for a search: read again after a while.
    names: Vec<(u64, String, String)>,
    names_at: Option<Instant>,
    news: Vec<MapNews>,
    made: u64,
    refused: u64,
    set: u64,
}

/// Everybody's place, by id and by map square.
#[derive(Default)]
struct Spots {
    at: Option<Instant>,
    list: Vec<Spot>,
    index: HashMap<u64, usize>,
    squares: HashMap<(i32, i32), Vec<usize>>,
    vehicles: HashMap<u64, Vec<u64>>,
}

fn square(at: Vec3) -> (i32, i32) {
    let part = |v: f32| if v.is_finite() { (v / GRID).floor().clamp(-1e6, 1e6) as i32 } else { 0 };
    (part(at.x), part(at.y))
}

fn flat(a: Vec3, b: Vec3) -> f32 {
    let (dx, dy) = (a.x - b.x, a.y - b.y);
    dx * dx + dy * dy
}

impl Spots {
    fn read(&mut self, world: &dyn World, now: Instant) {
        self.at = Some(now);
        self.list.clear();
        self.index.clear();
        self.squares.clear();
        self.vehicles.clear();
        let list = &mut self.list;
        world.spots(&mut |spot| list.push(spot));
        self.index.reserve(self.list.len());
        for (i, spot) in self.list.iter().enumerate() {
            self.index.insert(spot.id, i);
            self.squares.entry(square(spot.position)).or_default().push(i);
            if spot.vehicle != 0 {
                self.vehicles.entry(spot.vehicle).or_default().push(spot.id);
            }
        }
    }

    /// Who sat in the vehicle at the last reading.
    fn aboard(&self, vehicle: u64) -> &[u64] {
        self.vehicles.get(&vehicle).map_or(&[], Vec::as_slice)
    }

    fn get(&self, id: u64) -> Option<Spot> {
        self.index.get(&id).map(|i| self.list[*i])
    }

    /// Whether the vehicle this player sits in is shown at somebody else's
    /// place: whoever sits farthest to the front.
    fn rides_along(&self, spot: &Spot) -> bool {
        spot.vehicle != 0
            && self
                .aboard(spot.vehicle)
                .iter()
                .filter_map(|id| self.get(*id))
                .any(|other| (other.seat, other.id) < (spot.seat, spot.id))
    }

    /// Players from `at` outwards, but not those `spot` sees by itself: at
    /// most `count`, and of a vehicle one.
    fn around(&self, spot: Spot, at: Vec3, count: usize, sight: f32) -> Vec<Spot> {
        let (cx, cy) = square(at);
        let mut out = Vec::with_capacity(count.min(self.list.len()));
        // From one end of the map to the other.
        for ring in 0..=20i32 {
            for x in cx - ring..=cx + ring {
                for y in cy - ring..=cy + ring {
                    if (x - cx).abs().max((y - cy).abs()) != ring {
                        continue;
                    }
                    let Some(here) = self.squares.get(&(x, y)) else {
                        continue;
                    };
                    // A full square gives a sample of itself, not its first.
                    let step = (here.len() / (4 * count.max(1))).max(1);
                    let start = spot.id as usize % step;
                    for i in here.iter().skip(start).step_by(step) {
                        let other = self.list[*i];
                        if other.id == spot.id
                            || (spot.vehicle != 0 && other.vehicle == spot.vehicle)
                            || flat(other.position, spot.position) <= sight * sight
                            || self.rides_along(&other)
                        {
                            continue;
                        }
                        out.push(other);
                        if out.len() == count {
                            return out;
                        }
                    }
                }
            }
        }
        out
    }
}

fn number(args: &[Value], index: usize) -> Option<f32> {
    let v = args.get(index)?.as_f64()? as f32;
    (v.is_finite() && v.abs() <= WORLD_EDGE).then_some(v)
}

fn place(args: &[Value], index: usize) -> Option<Vec3> {
    Some(Vec3::new(number(args, index)?, number(args, index + 1)?, number(args, index + 2)?))
}

/// A label the game can show: its texts read `~...~` and `<...>` as commands.
pub fn clean_label(text: &str) -> String {
    let mut plain = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find(['~', '<', '>']) {
        plain.push_str(&rest[..start]);
        let end = if rest[start..].starts_with('<') { '>' } else { '~' };
        let command = &rest[start + 1..];
        let short = command.find(end).filter(|at| command[..*at].bytes().all(|b| b.is_ascii_alphanumeric() || b"/_:# =\"'".contains(&b)));
        rest = short.map_or(command, |at| &command[at + 1..]);
    }
    plain.push_str(rest);
    clean_text(&plain, LABEL)
}

fn event(payload: String) -> ServerMessage {
    ServerMessage::ScriptEvent {
        name: MAP_EVENT.to_string(),
        payload,
    }
}

fn send(out: &mut Vec<Out>, player: u64, value: Value) {
    out.push(Out::To(player, event(value.to_string())));
}

/// 12 bytes a player: 40 bits of the id, x and y in metres, the way they go in
/// 1/256 of a turn, how fast in half metres a second, and flags (1 in a
/// vehicle, 2 dead, 16 and up: how many ride along). As base64, since a script
/// event is text.
fn pack(spots: &[Spot], everybody: &Spots) -> String {
    let mut bytes = Vec::with_capacity(spots.len() * 12);
    for spot in spots {
        bytes.extend_from_slice(&spot.id.to_le_bytes()[..5]);
        let part = |v: f32| (v.round().clamp(-32_000.0, 32_000.0) as i16).to_le_bytes();
        bytes.extend_from_slice(&part(spot.position.x));
        bytes.extend_from_slice(&part(spot.position.y));
        let turn = spot.heading() / std::f32::consts::TAU * 256.0;
        bytes.push(if turn.is_finite() { (turn.round() as i32).rem_euclid(256) as u8 } else { 0 });
        bytes.push((spot.speed() * 2.0).min(255.0) as u8);
        let along = everybody.aboard(spot.vehicle).len().saturating_sub(1).min(15) as u8;
        bytes.push(u8::from(spot.vehicle != 0) | u8::from(spot.dead) << 1 | along << 4);
    }
    const DIGITS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut text = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let word = (u32::from(chunk[0]) << 16)
            | (u32::from(chunk.get(1).copied().unwrap_or(0)) << 8)
            | u32::from(chunk.get(2).copied().unwrap_or(0));
        for i in 0..4 {
            text.push(if i <= chunk.len() {
                DIGITS[(word >> (18 - 6 * i)) as usize & 63] as char
            } else {
                '='
            });
        }
    }
    text
}

/// Players in one `far` message: 44 are 704 characters.
const FAR: usize = 44;
/// What a game sees by itself: the server sends everybody within 350 m.
const SIGHT: f32 = 300.0;
/// Somebody who has the map open sees this many around the place they look
/// at, every second.
const LOOKED: usize = 3 * FAR;
/// For so long after the game said where on the map its player looks.
const LOOKS: Duration = Duration::from_secs(4);
/// Players one player can keep an eye on.
pub const TRACKED: usize = 8;
/// Names in one answer.
const NAMES: usize = 16;

/// How many of the others a game hears about, and how often. Up to 250
/// players that is everybody; on a full server a few every twelve seconds, and
/// more only while the player has the map open.
fn far_share(players: usize) -> (usize, Duration) {
    match players {
        0..=250 => (250, Duration::from_secs(2)),
        251..=1_000 => (3 * FAR, Duration::from_secs(3)),
        1_001..=8_000 => (FAR, Duration::from_secs(5)),
        8_001..=25_000 => (FAR / 2, Duration::from_secs(8)),
        _ => (12, Duration::from_secs(12)),
    }
}

impl MapKit {
    pub fn new(config: MapConfig) -> Self {
        Self {
            config,
            markers: HashMap::new(),
            index: Index::default(),
            near_owners: HashMap::new(),
            riders: HashMap::new(),
            ways: HashMap::new(),
            games: HashMap::new(),
            round: Vec::new(),
            turn: 0,
            changes: 1,
            place: HashMap::new(),
            ask: HashMap::new(),
            last: None,
            swept: None,
            empty_since: HashMap::new(),
            spots: Spots::default(),
            names: Vec::new(),
            names_at: None,
            news: Vec::new(),
            made: 0,
            refused: 0,
            set: 0,
        }
    }

    pub fn stats(&self) -> MapStats {
        MapStats {
            games: self.games.len(),
            markers: self.markers.len(),
            destinations: self.ways.len(),
            markers_made: self.made,
            markers_refused: self.refused,
            destinations_set: self.set,
        }
    }

    /// What happened since the last call, for the scripts.
    pub fn take_news(&mut self) -> Vec<MapNews> {
        std::mem::take(&mut self.news)
    }

    fn put(&mut self, id: u32, mut marker: Marker) {
        marker.write(id);
        if !marker.script {
            self.index.owner.entry(marker.owner).or_default().push(id);
        }
        match marker.who {
            Who::All => self.index.all.put(marker.at, id),
            Who::Near => self.index.near.put(marker.at, id),
            Who::Car(car) => self.index.car.entry(car).or_default().push(id),
            Who::Player(only) => self.index.player.entry(only).or_default().push(id),
        }
        self.markers.insert(id, marker);
        self.changes += 1;
    }

    fn take(&mut self, id: u32) -> Option<Marker> {
        let marker = self.markers.remove(&id)?;
        if !marker.script {
            take_from(&mut self.index.owner, marker.owner, id);
        }
        match marker.who {
            Who::All => self.index.all.take(marker.at, id),
            Who::Near => self.index.near.take(marker.at, id),
            Who::Car(car) => drop(take_from(&mut self.index.car, car, id)),
            Who::Player(only) => drop(take_from(&mut self.index.player, only, id)),
        }
        self.changes += 1;
        Some(marker)
    }

    /// Takes those away and says how many there were.
    fn take_all(&mut self, ids: Vec<u32>) -> usize {
        ids.into_iter().filter(|id| self.take(*id).is_some()).count()
    }

    pub fn left(&mut self, player: u64) {
        if self.games.remove(&player).is_some() {
            if let Some(i) = self.round.iter().position(|id| *id == player) {
                self.round.swap_remove(i);
            }
        }
        self.place.remove(&player);
        self.ask.remove(&player);
        let mut gone = self.index.owner.get(&player).cloned().unwrap_or_default();
        gone.extend(self.index.player.get(&player).into_iter().flatten());
        self.take_all(gone);
    }

    /// One `leonida:map` event of a player's game.
    pub fn request(&mut self, world: &mut dyn World, player: u64, payload: &str, out: &mut Vec<Out>) {
        let Ok(Value::Array(args)) = serde_json::from_str::<Value>(payload) else {
            debug!(target: "ext", "map: player {player} sent something that is no list");
            return;
        };
        let op = arg_text(&args, 0);
        if !self
            .ask
            .entry(player)
            .or_insert_with(|| Bucket::new(ASK_BUCKET))
            .take(ASK_BUCKET, ASK_PER_SEC)
        {
            self.refused += 1;
            return;
        }
        match op.as_str() {
            "hello" => {
                if self.games.insert(player, Listener::default()).is_none() {
                    self.round.push(player);
                }
                let admin = world.player(player).is_some_and(|p| p.rights & rights::IN_GAME != 0);
                let reach = if admin { Reach::All } else { self.config.markers };
                let mut who = Vec::new();
                for (name, needs) in [("all", Reach::All), ("near", Reach::Near), ("car", Reach::Car)] {
                    if reach >= needs {
                        who.push(name);
                    }
                }
                send(
                    out,
                    player,
                    json!({"rules": {"v": 1, "each": self.config.each, "who": who, "players": self.config.players}}),
                );
            }
            "add" => {
                let what = arg_u64(&args, 1).unwrap_or(0);
                match self.add(world, player, &args) {
                    Ok(id) => send(out, player, json!({"ok": [what, id]})),
                    Err(why) => {
                        self.refused += 1;
                        info!(target: "ext", "map: a marker of player {player} refused: {why}");
                        send(out, player, json!({"no": [what, why]}));
                    }
                }
            }
            "del" => {
                let Some(id) = arg_u64(&args, 1).map(|id| id as u32) else {
                    return;
                };
                let Some(marker) = self.markers.get(&id) else {
                    return;
                };
                let theirs = marker.owner == player && !marker.script;
                if !theirs && !world.player(player).is_some_and(|p| p.rights & rights::TOOLS != 0) {
                    self.refused += 1;
                    warn!(target: "ext", "map: player {player} may not remove marker {id} of {}", marker.owner);
                    return;
                }
                info!(target: "ext", "map: player {player} removes marker {id} ({}, of {} '{}')", marker.kind, marker.owner, marker.by);
                self.take(id);
                self.news.push(MapNews::Removed(player, id));
            }
            "clear" => {
                let gone = self.take_all(self.index.owner.get(&player).cloned().unwrap_or_default());
                if gone > 0 {
                    info!(target: "ext", "map: player {player} removes all {gone} of their markers");
                }
            }
            "way" => self.way(world, player, &args, out),
            "way?" => {
                let Some(spot) = world.spot(player).filter(|spot| spot.vehicle != 0) else {
                    send(out, player, json!({"way": [0]}));
                    return;
                };
                let riders = self.riders.entry(spot.vehicle).or_default();
                if !riders.contains(&player) {
                    riders.push(player);
                }
                send(out, player, self.way_line(spot.vehicle));
            }
            "look" | "track" | "who" | "find" if !self.config.players => {}
            "look" => {
                let at = number(&args, 1).zip(number(&args, 2)).map(|(x, y)| Vec3::new(x, y, 0.0));
                if let (Some(at), Some(game)) = (at, self.games.get_mut(&player)) {
                    let now = self.last.unwrap_or_else(Instant::now);
                    // The first look is answered with the next tick.
                    if game.looks_at.is_none_or(|(_, until)| until <= now) {
                        game.far_at = None;
                    }
                    game.looks_at = Some((at, now + LOOKS));
                }
            }
            "track" => {
                if let Some(game) = self.games.get_mut(&player) {
                    game.tracks = (1..=TRACKED).filter_map(|i| arg_u64(&args, i)).filter(|id| *id != player).collect();
                    game.tracked_at = None;
                    info!(target: "ext", "map: player {player} keeps an eye on {:?}", game.tracks);
                }
            }
            "who" => {
                let ids = (1..=NAMES).filter_map(|i| arg_u64(&args, i));
                let names: Vec<Value> = ids.filter_map(|id| world.player(id)).map(|p| json!([p.id, clean_label(&p.name)])).collect();
                if !names.is_empty() {
                    send(out, player, json!({ "names": names }));
                }
            }
            "find" => self.find(world, player, &arg_text(&args, 1), out),
            other => debug!(target: "ext", "map: player {player} asks for {other:?}, which is nothing"),
        }
    }

    /// Players by a part of their name: those that begin with it first.
    fn find(&mut self, world: &mut dyn World, player: u64, text: &str, out: &mut Vec<Out>) {
        let wanted = clean_label(text).to_lowercase();
        if wanted.is_empty() {
            return;
        }
        if self.names_at.is_none_or(|at| at.elapsed() >= Duration::from_secs(5)) {
            self.names = world.players().into_iter().map(|p| (p.id, p.name.to_lowercase(), p.name)).collect();
            self.names_at = Some(Instant::now());
        }
        let mut found: Vec<&(u64, String, String)> = self.names.iter().filter(|(id, low, _)| *id != player && low.contains(&wanted)).collect();
        let count = found.len();
        found.sort_by_key(|(_, low, _)| (!low.starts_with(&wanted), low.len()));
        let rows: Vec<Value> = found
            .iter()
            .take(NAMES / 2)
            .map(|(id, _, name)| {
                let at = world.spot(*id).unwrap_or_default().position;
                json!([id, clean_label(name), at.x.round() as i32, at.y.round() as i32])
            })
            .collect();
        send(out, player, json!({ "found": rows, "of": count }));
    }

    fn add(&mut self, world: &mut dyn World, player: u64, args: &[Value]) -> Result<u32, &'static str> {
        if !self.games.contains_key(&player) {
            return Err("no hello");
        }
        let kind = arg_text(args, 2);
        let colour = arg_text(args, 3);
        if !KINDS.contains(&kind.as_str()) || !COLOURS.contains(&colour.as_str()) {
            return Err("unknown kind or colour");
        }
        let at = place(args, 4).ok_or("not on the map")?;
        let me = world.player(player).ok_or("not in the world")?;
        let spot = world.spot(player).unwrap_or_default();
        let admin = me.rights & rights::IN_GAME != 0;
        let reach = if admin { Reach::All } else { self.config.markers };
        let who = match arg_text(args, 7).as_str() {
            "car" if reach >= Reach::Car => {
                if spot.vehicle == 0 {
                    return Err("not in a vehicle");
                }
                Who::Car(spot.vehicle)
            }
            "near" if reach >= Reach::Near => Who::Near,
            "all" if reach >= Reach::All => Who::All,
            _ => return Err("not allowed on this server"),
        };
        if self.index.owner.get(&player).map_or(0, Vec::len) >= self.config.each {
            return Err("too many markers");
        }
        if !self
            .place
            .entry(player)
            .or_insert_with(|| Bucket::new(PLACE_BUCKET))
            .take(PLACE_BUCKET, PLACE_PER_SEC)
        {
            return Err("too fast");
        }
        let id = next_id();
        let marker = Marker {
            kind,
            colour,
            label: clean_label(&arg_text(args, 8)),
            at,
            who,
            owner: player,
            by: me.name.clone(),
            script: false,
            until: Some(Instant::now() + self.config.lifetime),
            line: String::new(),
        };
        info!(
            target: "ext",
            "map: player {player} ({}) puts marker {id} at {:.0}, {:.0}: {} {} '{}' for {:?}",
            me.name, at.x, at.y, marker.colour, marker.kind, marker.label, marker.who
        );
        self.news.push(MapNews::Placed(player, self.view(id, &marker)));
        self.put(id, marker);
        self.made += 1;
        Ok(id)
    }

    fn view(&self, id: u32, m: &Marker) -> Value {
        json!({"id": id, "player": m.owner, "kind": m.kind, "colour": m.colour, "label": m.label,
               "x": m.at.x, "y": m.at.y, "z": m.at.z})
    }

    fn way_line(&self, vehicle: u64) -> Value {
        match self.ways.get(&vehicle) {
            Some(way) => json!({"way": [vehicle, way.at.x, way.at.y, way.at.z, way.by, way.name]}),
            None => json!({"way": [vehicle]}),
        }
    }

    /// The player set or removed the destination on their map: everybody in
    /// the vehicle gets it.
    fn way(&mut self, world: &mut dyn World, player: u64, args: &[Value], out: &mut Vec<Out>) {
        let Some(spot) = world.spot(player).filter(|spot| spot.vehicle != 0) else {
            return;
        };
        let name = world.player(player).map(|p| p.name).unwrap_or_default();
        let at = place(args, 1);
        match at {
            Some(at) => {
                self.set += 1;
                self.ways.insert(spot.vehicle, Way { at, by: player, name: name.clone() });
            }
            None if args.len() > 1 => return,
            None => {
                if self.ways.remove(&spot.vehicle).is_none() {
                    // Somebody else was faster. Their game waits for an answer.
                    send(out, player, json!({"way": [spot.vehicle, player, name]}));
                    return;
                }
            }
        }
        let mut line = self.way_line(spot.vehicle);
        if at.is_none() {
            // Who took it away, for the message on the others' screens.
            line = json!({"way": [spot.vehicle, player, name]});
        }
        // Whoever set it hears it too. When two people set one at the same
        // moment, all games get both in the same order and end with the same.
        let text = line.to_string();
        let riders = self.riders.entry(spot.vehicle).or_default();
        riders.push(player);
        riders.extend(self.spots.aboard(spot.vehicle));
        riders.sort_unstable();
        riders.dedup();
        riders.retain(|id| world.spot(*id).is_some_and(|now| now.vehicle == spot.vehicle));
        let mut told = 0;
        for other in riders.iter().filter(|id| self.games.contains_key(id)) {
            told += usize::from(*other != player);
            out.push(Out::To(*other, event(text.clone())));
        }
        match at {
            Some(at) => info!(
                target: "ext",
                "map: player {player} ({name}) sets the destination of vehicle {} to {:.0}, {:.0}: {told} other(s) in it get it",
                spot.vehicle, at.x, at.y
            ),
            None => info!(target: "ext", "map: player {player} ({name}) removes the destination of vehicle {}", spot.vehicle),
        }
        self.news.push(MapNews::Destination(player, spot.vehicle, at));
    }

    /// What a script asked for.
    pub fn script(&mut self, call: MapCall, out: &mut Vec<Out>) {
        match call {
            MapCall::Add { id, resource, def } => {
                let text = |key: &str| def.get(key).and_then(Value::as_str).unwrap_or("").to_string();
                let part = |key: &str| def.get(key).and_then(Value::as_f64).unwrap_or(0.0) as f32;
                let marker = Marker {
                    kind: text("kind"),
                    colour: text("colour"),
                    label: clean_label(&text("label")),
                    at: Vec3::new(part("x"), part("y"), part("z")),
                    who: match def.get("player").and_then(Value::as_i64) {
                        Some(player) if player >= 0 => Who::Player(player as u64),
                        _ => Who::All,
                    },
                    owner: 0,
                    by: resource,
                    script: true,
                    until: def
                        .get("seconds")
                        .and_then(Value::as_f64)
                        .filter(|s| *s > 0.0)
                        .map(|s| Instant::now() + Duration::from_secs_f64(s.min(1e7))),
                    line: String::new(),
                };
                self.put(id, marker);
                self.made += 1;
            }
            MapCall::Change { id, resource, def } => {
                if !self.markers.get(&id).is_some_and(|m| m.script && m.by == resource) {
                    return;
                }
                let Some(mut marker) = self.take(id) else {
                    return;
                };
                for (key, slot) in [("kind", &mut marker.kind), ("colour", &mut marker.colour)] {
                    if let Some(text) = def.get(key).and_then(Value::as_str) {
                        *slot = text.to_string();
                    }
                }
                if let Some(text) = def.get("label").and_then(Value::as_str) {
                    marker.label = clean_label(text);
                }
                for (key, slot) in [("x", &mut marker.at.x), ("y", &mut marker.at.y), ("z", &mut marker.at.z)] {
                    if let Some(v) = def.get(key).and_then(Value::as_f64) {
                        *slot = v as f32;
                    }
                }
                self.put(id, marker);
                let line = &self.markers[&id].line;
                // Games that have it get the new line; the others hear of it as of any marker.
                for (player, game) in &self.games {
                    if game.has.binary_search(&id).is_ok() {
                        out.push(Out::To(*player, event(format!("{{\"add\":[{line}]}}"))));
                    }
                }
            }
            MapCall::Remove { resource, id } => {
                let theirs = |m: &Marker| m.script && m.by == resource;
                let gone: Vec<u32> = match id {
                    Some(id) => self.markers.get(&id).filter(|m| theirs(m)).map(|_| id).into_iter().collect(),
                    None => self.markers.iter().filter(|(_, m)| theirs(m)).map(|(id, _)| *id).collect(),
                };
                self.take_all(gone);
            }
            MapCall::Destination { player, at, by } => {
                if !self.games.contains_key(&player) {
                    return;
                }
                // From the script to the game, which reports it like a
                // destination the player chose: so it reaches the vehicle.
                let line = match at {
                    Some(at) => json!({"go": [at.x, at.y, at.z, by]}),
                    None => json!({"go": []}),
                };
                send(out, player, line);
            }
        }
    }

    /// The next slice of the players: new markers, those that went, and where
    /// the others are. At most a tenth of the time since the last call.
    pub fn tick(&mut self, world: &mut dyn World, out: &mut Vec<Out>) {
        self.tick_at(Instant::now(), world, out);
    }

    fn tick_at(&mut self, now: Instant, world: &mut dyn World, out: &mut Vec<Out>) {
        let started = Instant::now();
        let since = self.last.map_or(Duration::ZERO, |last| now.duration_since(last));
        self.last = Some(now);
        if self.games.is_empty() {
            return;
        }
        // The tests say who gets what in one turn, also on a slow PC.
        let budget = if cfg!(test) { Duration::from_secs(30) } else { (since / 10).clamp(Duration::from_millis(2), Duration::from_millis(60)) };
        self.sweep(world, now);
        // Positions, once a second.
        if self.spots.at.is_none_or(|at| now.duration_since(at) >= Duration::from_secs(1)) {
            self.spots.read(world, now);
            self.near_owners.clear();
            for id in self.index.near.map.values().flatten() {
                if let Some(owner) = self.spots.get(self.markers[id].owner) {
                    self.near_owners.entry(square(owner.position)).or_default().push((owner.position, *id));
                }
            }
        }
        let (count, every) = far_share(self.spots.list.len());
        for step in 0..self.round.len() {
            if self.turn >= self.round.len() {
                self.turn = 0;
            }
            let player = self.round[self.turn];
            self.turn += 1;
            let mut worked = self.look(player, now, out);
            if self.config.players {
                worked |= self.far(player, now, count, every, out);
                worked |= self.tracked(player, now, out);
            }
            if (worked || step % 32 == 31) && started.elapsed() > budget {
                break;
            }
        }
    }

    /// What this player's map should show, and the difference to what it does.
    /// False: nothing to do for them.
    fn look(&mut self, player: u64, now: Instant, out: &mut Vec<Out>) -> bool {
        let spot = self.spots.get(player);
        let vehicle = spot.map_or(0, |spot| spot.vehicle);
        let Some(game) = self.games.get_mut(&player) else {
            return false;
        };
        // More markers than one game shows, or some for people near: which
        // ones depends on where the player is.
        let moved = self.index.all.count > SHOWN || self.index.near.count > 0 || (vehicle != 0 && self.index.all.count > 0);
        let due = moved && game.looked.is_none_or(|at| now.duration_since(at) >= CHOOSE_AGAIN);
        if game.seen == self.changes && game.vehicle == vehicle && !due {
            return false;
        }
        game.looked = Some(now);
        game.seen = self.changes;
        game.vehicle = vehicle;
        let here = spot.map(|spot| spot.position);
        // In the order in which they count: their own and scripts' for them,
        // the vehicle's, those of the people in it, those for people near.
        let mut first: Vec<u32> = self.index.player.get(&player).cloned().unwrap_or_default();
        first.extend(self.index.owner.get(&player).into_iter().flatten());
        if vehicle != 0 {
            first.extend(self.index.car.get(&vehicle).into_iter().flatten());
            for mate in self.spots.aboard(vehicle) {
                let theirs = self.index.owner.get(mate).into_iter().flatten();
                first.extend(theirs.filter(|id| matches!(self.markers[*id].who, Who::All | Who::Near)));
            }
        }
        if let Some(here) = here.filter(|_| self.index.near.count > 0) {
            let near = |at: Vec3| flat(here, at) <= NEAR * NEAR;
            let (cx, cy) = square(here);
            // The marker near the player, or its owner. In a crowd the first
            // of them are enough.
            'found: for (x, y) in (cx - 1..=cx + 1).flat_map(|x| (cy - 1..=cy + 1).map(move |y| (x, y))) {
                let owners = self.near_owners.get(&(x, y)).into_iter().flatten().take(LOOK_AT / 4);
                let theirs = owners.filter(|(at, id)| near(*at) && self.markers.contains_key(id)).map(|(_, id)| id);
                let ids = self.index.near.map.get(&(x, y)).into_iter().flatten().take(LOOK_AT / 4);
                for id in theirs.chain(ids.filter(|id| near(self.markers[*id].at))) {
                    first.push(*id);
                    if first.len() > 2 * SHOWN {
                        break 'found;
                    }
                }
            }
        }
        let mut seen = HashSet::with_capacity(first.len());
        first.retain(|id| seen.insert(*id));
        first.truncate(SHOWN);
        // Then the nearest of those for everybody.
        let room = SHOWN - first.len();
        let mut rest: Vec<(u32, u32)> = Vec::new();
        if room > 0 && self.index.all.count > 0 {
            let from = here.unwrap_or_default();
            let rest = &mut rest;
            let count = std::cell::Cell::new(0);
            self.index.all.outwards(
                from,
                2 * (WORLD_EDGE / GRID) as i32,
                |ids| {
                    for id in ids.iter().take(LOOK_AT - count.get()) {
                        if !seen.contains(id) {
                            rest.push((flat(from, self.markers[id].at).min(4e9) as u32, *id));
                        }
                        count.set(count.get() + 1);
                    }
                    count.get() < LOOK_AT && count.get() < self.index.all.count
                },
                // One ring more than it takes: the corner of a square is
                // farther away than the next one's edge.
                {
                    let mut full = false;
                    let count = &count;
                    move |_| std::mem::replace(&mut full, count.get() >= room + SHOWN)
                },
            );
        }
        if rest.len() > room {
            rest.select_nth_unstable(room - 1);
            rest.truncate(room);
        }
        first.extend(rest.into_iter().map(|(_, id)| id));
        first.sort_unstable();
        let gone: Vec<u32> = game.has.iter().filter(|id| first.binary_search(id).is_err()).copied().collect();
        let fresh: Vec<u32> = first.iter().filter(|id| game.has.binary_search(id).is_err()).copied().collect();
        if gone.is_empty() && fresh.is_empty() {
            return true;
        }
        game.has = first;
        if !gone.is_empty() {
            send(out, player, json!({ "del": gone }));
        }
        let mut lines = String::new();
        for id in fresh {
            let line = &self.markers[&id].line;
            if !lines.is_empty() && lines.len() + line.len() + 12 > MAX_SCRIPT_PAYLOAD {
                out.push(Out::To(player, event(format!("{{\"add\":[{lines}]}}"))));
                lines.clear();
            }
            if !lines.is_empty() {
                lines.push(',');
            }
            lines.push_str(line);
        }
        if !lines.is_empty() {
            out.push(Out::To(player, event(format!("{{\"add\":[{lines}]}}"))));
        }
        true
    }

    fn far(&mut self, player: u64, now: Instant, count: usize, every: Duration, out: &mut Vec<Out>) -> bool {
        let Some(spot) = self.spots.get(player) else {
            return false;
        };
        let Some(game) = self.games.get_mut(&player) else {
            return false;
        };
        let look = game.looks_at.filter(|(_, until)| *until > now);
        let (at, count, every) = match look {
            Some((at, _)) => (at, count.max(LOOKED), Duration::from_secs(1)),
            None => (spot.position, count, every),
        };
        if game.far_at.is_some_and(|at| now.duration_since(at) < every) {
            return false;
        }
        game.far_at = Some(now);
        let others = self.spots.around(spot, at, count, SIGHT);
        if !others.is_empty() || game.had_far {
            game.had_far = !others.is_empty();
            let parts = others.len().div_ceil(FAR).max(1);
            for part in 0..parts {
                let some = &others[(part * FAR).min(others.len())..((part + 1) * FAR).min(others.len())];
                let text = pack(some, &self.spots);
                let line = match parts {
                    1 => format!("{{\"far\":\"{text}\"}}"),
                    _ => format!("{{\"far\":\"{text}\",\"part\":[{},{parts}]}}", part + 1),
                };
                out.push(Out::To(player, event(line)));
            }
        }
        true
    }

    /// Where the players are that this one keeps an eye on, once a second.
    fn tracked(&mut self, player: u64, now: Instant, out: &mut Vec<Out>) -> bool {
        let Some(game) = self.games.get_mut(&player).filter(|game| !game.tracks.is_empty()) else {
            return false;
        };
        if game.tracked_at.is_some_and(|at| now.duration_since(at) < Duration::from_secs(1)) {
            return false;
        }
        game.tracked_at = Some(now);
        let mut seen = Vec::new();
        let mut gone = Vec::new();
        for id in std::mem::take(&mut game.tracks) {
            match self.spots.get(id) {
                Some(spot) => {
                    game.tracks.push(id);
                    seen.push(spot);
                }
                None => gone.push(id),
            }
        }
        if !gone.is_empty() {
            send(out, player, json!({ "gone": gone }));
        }
        if !seen.is_empty() {
            out.push(Out::To(player, event(format!("{{\"seen\":\"{}\"}}", pack(&seen, &self.spots)))));
        }
        true
    }

    /// Markers whose time is up, and what belongs to vehicles nobody uses.
    fn sweep(&mut self, world: &mut dyn World, now: Instant) {
        if self.swept.is_some_and(|at| now.duration_since(at) < Duration::from_secs(5)) {
            return;
        }
        self.swept = Some(now);
        let mut vehicles: HashSet<u64> = self.ways.keys().copied().collect();
        vehicles.extend(self.markers.values().filter_map(|m| match m.who {
            Who::Car(car) => Some(car),
            _ => None,
        }));
        let mut dead: HashSet<u64> = HashSet::new();
        if !vehicles.is_empty() {
            let mut used: HashSet<u64> = HashSet::new();
            world.spots(&mut |spot| {
                if spot.vehicle != 0 && vehicles.contains(&spot.vehicle) {
                    used.insert(spot.vehicle);
                }
            });
            for vehicle in vehicles {
                if used.contains(&vehicle) {
                    self.empty_since.remove(&vehicle);
                } else if now.duration_since(*self.empty_since.entry(vehicle).or_insert(now)) >= EMPTY_VEHICLE {
                    self.empty_since.remove(&vehicle);
                    dead.insert(vehicle);
                }
            }
        }
        self.ways.retain(|vehicle, _| !dead.contains(vehicle));
        self.riders.retain(|_, riders| {
            riders.retain(|id| self.games.contains_key(id));
            !riders.is_empty()
        });
        if self.riders.len() > 2 * self.games.len() + 1_000 {
            self.riders.clear();
        }
        let gone: Vec<u32> = self
            .markers
            .iter()
            .filter(|(_, m)| {
                m.until.is_some_and(|until| until <= now) || matches!(m.who, Who::Car(car) if dead.contains(&car))
            })
            .map(|(id, _)| *id)
            .collect();
        let gone = self.take_all(gone);
        if gone > 0 {
            debug!(target: "ext", "map: {gone} marker(s) ran out");
        }
    }
}

fn is_hex(text: &str) -> bool {
    text.len() == 7 && text.starts_with('#') && text[1..].bytes().all(|b| b.is_ascii_hexdigit())
}

/// `map.marker{...}` of a script, checked on the script thread so that the
/// error is on the script's own line.
pub fn check_marker(def: &Value, whole: bool) -> Result<Value, String> {
    let Some(given) = def.as_object() else {
        return Err("map: a marker is a table with x and y".into());
    };
    let mut clean = given.clone();
    for (key, list, usual) in [("kind", KINDS, "star"), ("colour", COLOURS, "pink")] {
        let value = given.get(key).or_else(|| if key == "colour" { given.get("color") } else { given.get("icon") });
        match value {
            Some(Value::String(text)) if list.contains(&text.as_str()) || (key == "colour" && is_hex(text)) => {
                clean.insert(key.into(), Value::from(text.clone()));
            }
            None | Some(Value::Null) if whole => {
                clean.insert(key.into(), Value::from(usual));
            }
            None | Some(Value::Null) => {
                clean.remove(key);
            }
            Some(other) => return Err(format!("map: no {key} {other}; there are {}", list.join(", "))),
        }
    }
    for key in ["x", "y", "z"] {
        match given.get(key) {
            Some(value) => {
                let v = value.as_f64().filter(|v| v.is_finite() && v.abs() <= f64::from(WORLD_EDGE));
                let v = v.ok_or_else(|| format!("map: {key} is {value}, not a place on the map"))?;
                clean.insert(key.into(), Value::from(v));
            }
            None if whole && key != "z" => return Err(format!("map: a marker needs {key}")),
            None => {}
        }
    }
    Ok(Value::Object(clean))
}

#[cfg(test)]
#[path = "mapkit_tests.rs"]
mod tests;
