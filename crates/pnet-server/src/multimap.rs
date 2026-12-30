//! Other maps than the game's own (0.15.0): whatever `multimap build` has made
//! a package of (../../multimap) and somebody has put into the server's `maps`
//! folder. docs/MULTIMAP.md is for whoever runs a server.
//!
//! A map stands at a place of its own, far from the game's land and from the
//! other maps, so nothing else in the server has to know about it: people,
//! vehicles, voice and scripts have places in the world there like everywhere.
//! The server says which maps there are and where, gives their files to the
//! games that need them, and sends people from one to the other. A game shows
//! the map that its player is in, and lets go of him when the ground is there.
//! Or it stands in the city itself, a house or a street that an admin has put
//! there: then every game shows it to whoever comes near.
//!
//! All of it travels in one reserved script event, `leonida:maps`. A game says
//! `hello` first; older games never hear of it. The files go over HTTP, a
//! piece at a time and the nearest pieces first, so nobody waits for a whole
//! city.

use std::collections::{BTreeMap, HashMap};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tiny_http::{Header, Method, PoolConfig, Response, Server, StatusCode};
use tracing::{info, warn};

use super::{clean_text, Limits, Out, World};
use crate::protocol::{ServerMessage, Vec3, MAX_SCRIPT_PAYLOAD};

#[path = "multimap_folder.rs"]
pub mod folder;

/// From a game: `["hello", 1]`, `["go", map]` (0: back to the game's own
/// world), `["in", map]`, `["no", map, why]`, and of those who may
/// (`rights::WORLD`): `["put", map, x, y, z, turn]`, the map's own 0, 0, 0 is
/// to be there, and `["put", map]`, back to its own place in the sea. To it:
/// `{"map": {...}}` for each map, `{"maps": how many}` after the last one,
/// `{"now": {...}}` when only that one is another now, `{"go": [map, x, y, z,
/// heading]}`, `{"not": why}`, `{"here": map}`: say where it would stand
/// before you. A `go` with `"first": true` is for whoever has just joined: his
/// game leaves it alone when he stands in a map already.
pub const MAPS_EVENT: &str = "leonida:maps";
/// Places to begin at that a game hears of.
const BEGINS: usize = 12;
/// Places with a name that scripts can ask for, of one map.
const MARKS: usize = 2000;
/// Metres between two maps, from edge to edge: nobody sees the next one.
const BETWEEN: f32 = 2500.0;
/// Metres from the middle of the world: nothing of the game's own is farther out. The games go by the same number.
const LAND: f32 = 11_000.0;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Travel {
    /// Everybody goes where he likes.
    #[default]
    All,
    Admins,
    /// Only scripts and admins send people.
    Scripts,
}
impl Travel {
    pub fn parse(text: &str) -> Option<Self> {
        Some(match text.trim().to_ascii_lowercase().as_str() {
            "all" | "everybody" => Self::All,
            "admins" | "admin" => Self::Admins,
            "scripts" | "off" | "none" => Self::Scripts,
            _ => return None,
        })
    }
}

/// The servers' command line options for other maps.
#[derive(clap::Args, Clone, Debug, Default)]
pub struct MultimapArgs {
    /// Folder with maps that players can go to besides the game's own world:
    /// packages (.lmap), or maps as they came (.bsp, .zip, .glb, a FiveM
    /// resource), of which `multimap` makes packages. What comes into it
    /// while the server runs is there a few seconds later. Without this
    /// option it is the folder `maps` where the server was started.
    #[arg(long, value_name = "FOLDER")]
    pub maps: Option<PathBuf>,
    /// Another program `multimap` than the one that this server brings with
    /// it or that lies beside it.
    #[arg(long, value_name = "FILE")]
    pub maps_builder: Option<PathBuf>,
    /// Web address from which players' games get the maps when that is not
    /// this server itself: the files lie there as ID.lmap (`multimap info`
    /// says the id).
    #[arg(long, value_name = "URL")]
    pub maps_url: Option<String>,
    /// TCP port on which this server gives them out. Without it, the same
    /// number as the game's own UDP port.
    #[arg(long, value_name = "PORT")]
    pub maps_port: Option<u16>,
    /// Who may go from map to map by the menu: all, admins, or scripts (then
    /// only scripts and admins send people).
    #[arg(long, default_value = "all", value_parser = |text: &str| Travel::parse(text).ok_or("all, admins or scripts"))]
    pub maps_travel: Travel,
    /// The map on which everybody begins who joins, instead of in the city.
    /// The same as "begin" in maps.json.
    #[arg(long, value_name = "NAME")]
    pub maps_begin: Option<String>,
}

#[derive(Clone, Debug, Default)]
pub struct MultimapConfig {
    pub folder: Option<PathBuf>,
    pub builder: Option<folder::Builder>,
    pub url: Option<String>,
    /// Where to give the files out: address and port. None: not at all.
    pub listen: Option<(String, u16)>,
    pub travel: Travel,
    pub begin: Option<String>,
}
impl MultimapArgs {
    /// `bind`, `port`: those of the game. `able`: this program makes packages itself, as `maps build`.
    pub fn config(&self, bind: &str, port: u16, able: bool) -> MultimapConfig {
        let folder = Some(self.maps.clone().unwrap_or_else(|| "maps".into()));
        let listen = (self.maps_url.is_none() || self.maps_port.is_some()).then(|| (bind.to_string(), self.maps_port.unwrap_or(port)));
        MultimapConfig { folder, builder: folder::Builder::find(self.maps_builder.as_deref(), able), url: self.maps_url.clone(), listen, travel: self.maps_travel, begin: self.maps_begin.clone() }
    }
}

fn spot([x, y, z]: [f32; 3]) -> Vec3 {
    Vec3::new(x, y, z)
}
/// One of the maps.
#[derive(Clone, Debug)]
pub struct Place {
    /// From 1, and it keeps it; 0 is the game's own world.
    pub id: u32,
    pub name: String,
    pub title: String,
    about: String,
    by: String,
    file: PathBuf,
    bytes: u64,
    /// Where in the file its picture is, a JPEG file: from which byte on, and how many.
    picture: Option<(u64, u32)>,
    hash: String,
    pub at: Vec3,
    pub turn: f32,
    /// It stands in the game's own land.
    pub city: bool,
    /// Its own place in the sea, for when it stands somewhere else.
    own: (Vec3, f32),
    /// `maps.json` says where it stands, and nobody else does.
    fixed: bool,
    /// The box around everything that is solid, on the map.
    low: [f32; 3],
    high: [f32; 3],
    hour: Option<f32>,
    floor: f32,
    travel: Travel,
    /// Everybody begins on this one who joins.
    first: bool,
    /// Where people begin, on the map: place, heading.
    begins: Vec<([f32; 3], f32)>,
    marks: Vec<Mark>,
}
/// A place on a map that has a name: `garage`, `start_0`.
#[derive(Clone, Debug)]
struct Mark {
    vehicle: bool,
    name: String,
    at: [f32; 3],
    heading: f32,
}
impl Place {
    /// It is there from now on.
    fn stands(&mut self, at: Vec3, turn: f32) {
        (self.at, self.turn) = (at, turn);
        let corners = [[self.low[0], self.low[1]], [self.low[0], self.high[1]], [self.high[0], self.low[1]], [self.high[0], self.high[1]]];
        self.city = corners.iter().map(|c| self.in_world([c[0], c[1], 0.0])).all(|p| p.x.abs() < LAND && p.y.abs() < LAND);
    }
    /// The first, the second, ... place to begin at, in the world.
    fn begin(&self, n: usize) -> (Vec3, f32) {
        let (at, heading) = self.begins[n % self.begins.len()];
        (self.in_world(at), (heading + self.turn).rem_euclid(360.0))
    }
    fn in_world(&self, p: [f32; 3]) -> Vec3 {
        let (s, c) = self.turn.to_radians().sin_cos();
        Vec3::new(self.at.x + p[0] * c - p[1] * s, self.at.y + p[0] * s + p[1] * c, self.at.z + p[2])
    }
    /// Is that place of the world in this map, or so many metres beside it?
    /// (The games find that out; here it is for the tests.)
    #[cfg(test)]
    fn has(&self, p: Vec3, beside: f32) -> bool {
        let (s, c) = self.turn.to_radians().sin_cos();
        let (x, y, z) = (p.x - self.at.x, p.y - self.at.y, p.z - self.at.z);
        let on = [x * c + y * s, y * c - x * s, z];
        (0..3).all(|k| on[k] >= self.low[k] - beside && on[k] <= self.high[k] + beside)
    }
    fn told(&self, url: &str, travel: Travel) -> Value {
        let round = |v: f32| (v as f64 * 100.0).round() / 100.0;
        let mut map = json!({ "map": {
            "id": self.id, "name": self.name, "title": self.title, "about": self.about, "by": self.by, "hash": self.hash, "bytes": self.bytes, "url": url,
            "at": [round(self.at.x), round(self.at.y), round(self.at.z)], "turn": round(self.turn), "low": self.low.map(round), "high": self.high.map(round), "floor": round(self.floor),
            "hour": self.hour, "open": self.travel.min_with(travel) == Travel::All,
        }});
        if let Some((at, bytes)) = self.picture {
            map["map"]["picture"] = json!([at, bytes]);
        }
        if self.city {
            map["map"]["city"] = true.into();
        }
        if map.to_string().len() > MAX_SCRIPT_PAYLOAD {
            map["map"]["about"] = "".into();
        }
        map
    }
}
impl Travel {
    /// The stricter one of two.
    fn min_with(self, other: Self) -> Self {
        let rank = |t| match t {
            Self::All => 0,
            Self::Admins => 1,
            Self::Scripts => 2,
        };
        if rank(self) >= rank(other) { self } else { other }
    }
}

/// What a script wants.
#[derive(Clone, Debug)]
pub enum MapsCall {
    /// Send that player there: a map's name or number, or "" for the game's own world.
    Go { player: u64, map: String, at: Option<Vec3>, heading: f32, by: String },
    /// A map's own 0, 0, 0 is to be there, turned by so many degrees; without a place: where it stood by itself.
    Place { map: String, at: Option<(Vec3, f32)>, by: String },
}
/// What scripts hear about: `mapEntered(player, name)`, `mapLeft(player, name)`, `mapFailed(player, name, why)`.
#[derive(Clone, Debug, PartialEq)]
pub enum MapsNews {
    Entered(u64, String),
    Left(u64, String),
    Failed(u64, String, String),
}

pub struct Maps {
    config: MultimapConfig,
    /// By their numbers, which need not follow on each other.
    places: Vec<Place>,
    /// Which map a player's game says that he is in, for those whose games know of maps at all.
    here: HashMap<u64, u32>,
    /// Which place to begin at the next one gets, for each map.
    turns: HashMap<u32, usize>,
    asked: HashMap<u64, super::Bucket>,
    news: Vec<MapsNews>,
    looked: Instant,
    /// Where admins and scripts have put maps since this server runs: a list that was read just before does not know of it.
    puts: HashMap<String, Option<folder::Put>>,
    /// One of them stands somewhere else since the last tick.
    moved: bool,
    /// Gives the files out as long as this is there.
    files: Option<Giving>,
    keeper: Option<folder::Keeper>,
}

impl Maps {
    pub fn new(config: MultimapConfig) -> Self {
        let places = config.folder.as_deref().filter(|f| f.is_dir()).map(folder::read_folder).unwrap_or_default();
        let keeper = config.folder.clone().map(|f| folder::Keeper::start(f, config.builder.clone(), Duration::from_secs(3)));
        let mut maps = Self { config, places: Vec::new(), here: HashMap::new(), turns: HashMap::new(), asked: HashMap::new(), news: Vec::new(), looked: Instant::now(), puts: HashMap::new(), moved: false, files: None, keeper };
        maps.set(places);
        maps
    }
    fn set(&mut self, mut places: Vec<Place>) {
        for p in places.iter_mut().filter(|p| !p.fixed) {
            if let Some(put) = self.puts.get(&p.name) {
                let (at, turn) = put.as_ref().map_or(p.own, |put| (spot(put.at), put.turn));
                p.stands(at, turn);
            }
        }
        for p in &places {
            match self.places.iter().find(|q| q.name == p.name) {
                Some(q) if q.hash == p.hash && q.at == p.at => {}
                Some(q) if q.at == p.at => info!(target: "maps", "{}: there is another version of it now ({:.0} MB)", p.name, p.bytes as f64 / 1e6),
                _ => info!(target: "maps", "{}: {} ({:.0} MB) stands at {:.0}, {:.0}, {:.0}", p.name, p.title, p.bytes as f64 / 1e6, p.at.x, p.at.y, p.at.z),
            }
        }
        for q in self.places.iter().filter(|q| !places.iter().any(|p| p.name == q.name)) {
            info!(target: "maps", "{} is no longer there", q.name);
        }
        self.places = places;
        match (&self.files, &self.config.listen) {
            (Some(files), _) => files.has(&self.places),
            (None, Some((bind, port))) if !self.places.is_empty() => self.files = Some(Giving::start(bind, *port, &self.places)),
            _ => {}
        }
    }
    pub fn places(&self) -> &[Place] {
        &self.places
    }
    /// `maps.list()`: what a script needs to know of each.
    pub fn for_scripts(&self) -> Value {
        self.places.iter().map(|p| json!({ "name": p.name, "title": p.title, "x": p.at.x, "y": p.at.y, "z": p.at.z, "turn": p.turn, "begins": (0..p.begins.len()).map(|n| p.begin(n)).map(|(at, heading)| json!({ "x": at.x, "y": at.y, "z": at.z, "heading": heading })).collect::<Vec<_>>(), "city": p.city })).collect()
    }
    /// `maps.places(name)`: by the names of the maps, what has a name on them, in the world.
    pub fn marks_for_scripts(&self) -> Value {
        let of = |p: &Place| {
            p.marks
                .iter()
                .map(|m| {
                    let at = p.in_world(m.at);
                    json!({ "name": m.name, "vehicle": m.vehicle, "x": at.x, "y": at.y, "z": at.z, "heading": (m.heading + p.turn).rem_euclid(360.0) })
                })
                .collect::<Vec<_>>()
        };
        Value::Object(self.places.iter().filter(|p| !p.marks.is_empty()).map(|p| (p.name.to_ascii_lowercase(), of(p).into())).collect())
    }
    /// The map that somebody means: its name, its number, or the beginning of
    /// one name only.
    pub fn find(&self, map: &str) -> Option<&Place> {
        let map = map.trim().to_ascii_lowercase();
        if let Some(p) = self.places.iter().find(|p| p.name.eq_ignore_ascii_case(&map) || p.title.eq_ignore_ascii_case(&map) || p.id.to_string() == map) {
            return Some(p);
        }
        let mut some = self.places.iter().filter(|p| !map.is_empty() && p.name.to_ascii_lowercase().starts_with(&map));
        some.next().filter(|_| some.next().is_none())
    }
    /// The map that this place of the world is in.
    #[cfg(test)]
    pub fn at(&self, p: Vec3) -> Option<&Place> {
        self.places.iter().find(|m| m.has(p, 150.0))
    }
    fn url(&self, p: &Place) -> String {
        match &self.config.url {
            Some(url) => format!("{}/{}.lmap", url.trim_end_matches('/'), p.hash),
            // `*`: where this server is; whoever is connected to it knows that better.
            None => format!("http://*:{}/maps/{}.lmap", self.config.listen.as_ref().map_or(0, |l| l.1), p.hash),
        }
    }

    pub fn left(&mut self, player: u64) {
        self.here.remove(&player);
        self.asked.remove(&player);
    }

    /// `["hello", 1]` and the others. False: not one of them.
    pub fn request(&mut self, world: &dyn World, player: u64, payload: &str, out: &mut Vec<Out>) -> bool {
        let Ok(Value::Array(args)) = serde_json::from_str::<Value>(payload) else { return false };
        let number = |i: usize| args.get(i).and_then(Value::as_u64).and_then(|v| u32::try_from(v).ok());
        match args.first().and_then(Value::as_str) {
            Some("hello") => {
                if !Limits::allow(&mut self.asked, player, 12.0, 0.5) {
                    return true;
                }
                let fresh = !self.here.contains_key(&player);
                self.here.entry(player).or_insert(0);
                self.tell(player, out);
                if let Some(first) = self.first().filter(|_| fresh) {
                    let (map, (at, heading)) = (first.id, self.begin_at(first.id));
                    let mut way = go(map, at, heading);
                    way["first"] = true.into();
                    out.extend(said(player, way));
                }
                true
            }
            Some("go") => {
                let Some(map) = number(1) else { return false };
                if !Limits::allow(&mut self.asked, player, 12.0, 0.5) {
                    out.extend(said(player, json!({ "not": "One moment" })));
                    return true;
                }
                let admin = world.player(player).is_some_and(|p| p.admin);
                let travel = self.place(map).map_or(self.config.travel, |p| p.travel.min_with(self.config.travel));
                if travel != Travel::All && !admin {
                    out.extend(said(player, json!({ "not": "Only admins can go there by themselves" })));
                    return true;
                }
                if let Err(why) = self.send(player, map, None, 0.0, out) {
                    out.extend(said(player, json!({ "not": why })));
                }
                true
            }
            Some("in") => {
                let Some(map) = number(1).filter(|m| *m == 0 || self.place(*m).is_some()) else { return false };
                let before = self.here.insert(player, map).unwrap_or(0);
                if before != map {
                    if let Some(p) = self.place(before) {
                        self.news.push(MapsNews::Left(player, p.name.clone()));
                    }
                    if let Some(p) = self.place(map) {
                        info!(target: "maps", "player {player} is in {}", p.name);
                        self.news.push(MapsNews::Entered(player, p.name.clone()));
                    }
                }
                true
            }
            Some("put") => {
                let Some(map) = number(1).filter(|m| self.place(*m).is_some()) else { return false };
                let to = match args.len() {
                    2 => None,
                    _ => {
                        let v = |i: usize| args.get(i).and_then(Value::as_f64).filter(|v| v.is_finite()).map(|v| v as f32);
                        let (Some(x), Some(y), Some(z), Some(turn)) = (v(2), v(3), v(4), v(5)) else { return false };
                        Some((Vec3::new(x, y, z), turn))
                    }
                };
                let who = world.player(player).filter(|p| p.rights & super::rights::WORLD != 0);
                let done = match who {
                    None => Err("Only admins who may change the world put maps somewhere".to_string()),
                    Some(_) if !Limits::allow(&mut self.asked, player, 12.0, 2.0) => Err("One moment".into()),
                    Some(p) => self.put(map, to, &p.name, out),
                };
                if let Err(why) = done {
                    out.extend(said(player, json!({ "not": why })));
                }
                true
            }
            Some("no") => {
                let Some(p) = number(1).and_then(|m| self.place(m)) else { return false };
                let why = clean_text(args.get(2).and_then(Value::as_str).unwrap_or(""), 160);
                warn!(target: "maps", "the game of player {player} cannot show {}: {why}", p.name);
                self.news.push(MapsNews::Failed(player, p.name.clone(), why));
                true
            }
            _ => false,
        }
    }
    fn place(&self, id: u32) -> Option<&Place> {
        self.places.iter().find(|p| p.id == id)
    }
    /// The whole list, for one game.
    fn tell(&self, player: u64, out: &mut Vec<Out>) {
        for p in &self.places {
            out.extend(said(player, p.told(&self.url(p), self.config.travel)));
        }
        out.extend(said(player, json!({ "maps": self.places.len() })));
    }

    /// Sends a player there; without a place, to one where people begin.
    pub fn send(&mut self, player: u64, map: u32, at: Option<Vec3>, heading: f32, out: &mut Vec<Out>) -> Result<(), String> {
        if !self.here.contains_key(&player) {
            return Err("that game does not know other maps yet".into());
        }
        if map == 0 {
            out.extend(said(player, at.map_or(json!({ "go": [0] }), |at| json!({ "go": [0, at.x, at.y, at.z, heading] }))));
            return Ok(());
        }
        if self.place(map).is_none() {
            return Err("there is no such map".into());
        }
        let (at, heading) = match at {
            Some(at) => (at, heading),
            None => self.begin_at(map),
        };
        out.extend(said(player, go(map, at, heading)));
        Ok(())
    }
    /// Where the next one begins on that map: one after the other, so that people do not stand in each other.
    fn begin_at(&mut self, map: u32) -> (Vec3, f32) {
        let turn = self.turns.entry(map).or_default();
        let now = *turn;
        *turn = now.wrapping_add(1);
        self.place(map).map_or((Vec3::default(), 0.0), |p| p.begin(now))
    }
    /// The map on which everybody begins who joins, if it is there.
    fn first(&self) -> Option<&Place> {
        match &self.config.begin {
            Some(name) => self.find(name),
            None => self.places.iter().find(|p| p.first),
        }
    }
    /// The map stands there from now on, for good and for everybody.
    pub fn put(&mut self, map: u32, to: Option<(Vec3, f32)>, by: &str, out: &mut Vec<Out>) -> Result<(), String> {
        let place = self.places.iter_mut().find(|p| p.id == map).ok_or("there is no such map")?;
        if place.fixed {
            return Err(format!("maps.json says where {} stands: take \"at\" out there first", place.name));
        }
        let to = to.map(|(at, turn)| (Vec3::new((at.x * 100.0).round() / 100.0, (at.y * 100.0).round() / 100.0, (at.z * 100.0).round() / 100.0), (turn.rem_euclid(360.0) * 100.0).round() / 100.0));
        let mut there = place.clone();
        let (at, turn) = to.unwrap_or(place.own);
        there.stands(at, turn);
        if to.is_some() && !(there.city && (-1000.0..5000.0).contains(&at.z)) {
            return Err(format!("{} does not fit there: all of it has to be in the game's own land", place.name));
        }
        if (place.at, place.turn) == (at, turn) {
            return Ok(());
        }
        let put = to.map(|(at, turn)| folder::Put { at: [at.x, at.y, at.z], turn });
        if let Some(folder) = &self.config.folder {
            folder::put(folder, &place.name, put.clone())?;
        }
        info!(target: "maps", "{by} puts {} {}", place.name, if to.is_some() { format!("into the city: {:.2}, {:.2}, {:.2}, turned by {turn:.2}", at.x, at.y, at.z) } else { "back to its own place".into() });
        self.puts.insert(place.name.clone(), put);
        *place = there.clone();
        self.moved = true;
        let mut now = there.told(&self.url(&there), self.config.travel);
        now = json!({ "now": now["map"].take() });
        let mut all: Vec<u64> = self.here.keys().copied().collect();
        all.sort_unstable();
        out.extend(all.into_iter().filter_map(|player| said(player, now.clone())));
        Ok(())
    }
    /// Asks an admin's game where that map would stand before him; it answers with a `put`.
    pub fn put_before(&self, player: u64, map: u32, out: &mut Vec<Out>) -> Result<(), String> {
        let place = self.place(map).ok_or("there is no such map")?;
        if place.fixed {
            return Err(format!("maps.json says where {} stands: take \"at\" out there first", place.name));
        }
        if !self.here.contains_key(&player) {
            return Err("your game does not know other maps".into());
        }
        out.extend(said(player, json!({ "here": map })));
        Ok(())
    }
    pub fn script(&mut self, call: MapsCall, out: &mut Vec<Out>) {
        let (player, map, at, heading, by) = match call {
            MapsCall::Go { player, map, at, heading, by } => (player, map, at, heading, by),
            MapsCall::Place { map, at, by } => {
                if let Err(why) = self.find(&map).map(|p| p.id).ok_or_else(|| format!("there is no map {map:?}")).and_then(|id| self.put(id, at, &format!("script {by}"), out)) {
                    warn!(target: "script", "[{by}] maps.place({map:?}): {why}");
                }
                return;
            }
        };
        let id = if map.is_empty() { Some(0) } else { self.find(&map).map(|p| p.id) };
        let at = at.map(|at| id.and_then(|id| self.place(id)).map_or(at, |p| p.in_world([at.x, at.y, at.z])));
        match id.ok_or_else(|| format!("there is no map {map:?}")).and_then(|id| self.send(player, id, at, heading, out)) {
            Ok(()) => info!(target: "maps", "script {by} sends player {player} to {}", if map.is_empty() { "the game's own world" } else { &map }),
            Err(why) => warn!(target: "script", "[{by}] maps.go({player}, {map:?}): {why}"),
        }
    }
    pub fn take_news(&mut self) -> Vec<MapsNews> {
        std::mem::take(&mut self.news)
    }
    /// How many players are in each map, by its name.
    pub fn people(&self) -> BTreeMap<String, usize> {
        let mut out: BTreeMap<String, usize> = self.places.iter().map(|p| (p.name.clone(), 0)).collect();
        for map in self.here.values() {
            if let Some(p) = self.place(*map) {
                *out.entry(p.name.clone()).or_default() += 1;
            }
        }
        out
    }
    /// True: the list is another one now, and every game hears of it. Once a
    /// minute there is a line for the log when somebody is in a map.
    pub fn tick(&mut self, out: &mut Vec<Out>) -> bool {
        let fresh = self.keeper.as_ref().and_then(folder::Keeper::news);
        let changed = fresh.is_some() | std::mem::take(&mut self.moved);
        if let Some(places) = fresh {
            self.set(places);
            let mut all: Vec<u64> = self.here.keys().copied().collect();
            all.sort_unstable();
            all.into_iter().for_each(|player| self.tell(player, out));
        }
        self.count();
        changed
    }
    fn count(&mut self) {
        if self.looked.elapsed().as_secs() < 60 {
            return;
        }
        self.looked = Instant::now();
        let people = self.people().into_iter().filter(|(_, n)| *n > 0).map(|(name, n)| format!("{name}: {n}")).collect::<Vec<_>>();
        if !people.is_empty() {
            info!(target: "maps", "players in {}", people.join(", "));
        }
    }
}

fn go(map: u32, at: Vec3, heading: f32) -> Value {
    let round = |v: f32| (v as f64 * 100.0).round() / 100.0;
    json!({ "go": [map, round(at.x), round(at.y), round(at.z), round(heading)] })
}
fn said(player: u64, what: Value) -> Option<Out> {
    let payload = what.to_string();
    if payload.len() > MAX_SCRIPT_PAYLOAD {
        warn!(target: "maps", "a message of {} bytes does not fit", payload.len());
        return None;
    }
    Some(Out::To(player, ServerMessage::ScriptEvent { name: MAPS_EVENT.into(), payload }))
}

// ---- the files

const HANDS: usize = 8;
type Shelf = Arc<RwLock<HashMap<String, (PathBuf, u64)>>>;

/// Gives the packages out over HTTP, whole or in stretches, and nothing else.
struct Giving {
    files: Shelf,
    server: Arc<Mutex<Option<Arc<Server>>>>,
    over: Arc<AtomicBool>,
}
impl Giving {
    fn start(bind: &str, port: u16, places: &[Place]) -> Self {
        let giving = Self { files: shelf(places), server: Arc::default(), over: Arc::default() };
        let (bind, files, slot, over) = (bind.to_string(), giving.files.clone(), giving.server.clone(), giving.over.clone());
        // A server that starts again may still have the port for a moment.
        let opened = move || {
            for again in 0..40 {
                match give_out(&bind, port, &files) {
                    Ok(server) => {
                        info!(target: "maps", "{} map(s) for players' games on TCP port {port} of {bind}", files.read().map_or(0, |f| f.len()));
                        *slot.lock().unwrap_or_else(|e| e.into_inner()) = Some(server);
                        return;
                    }
                    Err(error) if again == 39 => {
                        warn!(target: "maps", "cannot give the maps out on TCP port {port}: {error}. Players can only see maps that they have already; --maps-port or --maps-url help");
                    }
                    Err(_) => std::thread::sleep(Duration::from_millis(500)),
                }
                if over.load(Ordering::Relaxed) {
                    return;
                }
            }
        };
        if let Err(error) = std::thread::Builder::new().name("maps".into()).spawn(opened) {
            warn!(target: "maps", "cannot give the maps out: {error}");
        }
        giving
    }
    /// These are what there is now.
    fn has(&self, places: &[Place]) {
        *self.files.write().unwrap_or_else(|e| e.into_inner()) = all(places);
    }
}
impl Drop for Giving {
    fn drop(&mut self) {
        self.over.store(true, Ordering::Relaxed);
        if let Some(server) = self.server.lock().unwrap_or_else(|e| e.into_inner()).take() {
            (0..HANDS).for_each(|_| server.unblock());
        }
    }
}
fn all(places: &[Place]) -> HashMap<String, (PathBuf, u64)> {
    places.iter().map(|p| (p.hash.clone(), (p.file.clone(), p.bytes))).collect()
}
fn shelf(places: &[Place]) -> Shelf {
    Arc::new(RwLock::new(all(places)))
}
fn give_out(bind: &str, port: u16, files: &Shelf) -> Result<Arc<Server>, String> {
    let pool = PoolConfig { max_threads: 256, max_queue: 512, ..Default::default() };
    let server = Arc::new(Server::http_with_pool((bind, port), pool).map_err(|error| error.to_string())?);
    for i in 0..HANDS {
        let (server, files) = (server.clone(), files.clone());
        std::thread::Builder::new()
            .name(format!("maps-{i}"))
            .spawn(move || {
                while let Ok(request) = server.recv() {
                    answer(request, &files);
                }
            })
            .map_err(|error| error.to_string())?;
    }
    Ok(server)
}
fn answer(request: tiny_http::Request, files: &Shelf) {
    let header = |name: &str, value: &str| Header::from_bytes(name.as_bytes(), value.as_bytes()).expect("a header of ours");
    let refuse = |request: tiny_http::Request, status: u16| {
        let _ = request.respond(Response::from_string("").with_status_code(status));
    };
    let path = request.url().split(['?', '#']).next().unwrap_or("").to_string();
    let found = path.strip_prefix("/maps/").and_then(|n| n.strip_suffix(".lmap")).and_then(|hash| files.read().unwrap_or_else(|e| e.into_inner()).get(hash).cloned());
    let Some((file, long)) = found else { return refuse(request, 404) };
    if !matches!(request.method(), Method::Get | Method::Head) {
        return refuse(request, 405);
    }
    let range = request.headers().iter().find(|h| h.field.equiv("Range")).map(|h| h.value.as_str().to_string());
    let (from, many, part) = match range.as_deref().map(|r| stretch(r, long)) {
        None => (0, long, false),
        Some(Some((from, many))) => (from, many, true),
        Some(None) => {
            let _ = request.respond(Response::from_string("").with_status_code(416).with_header(header("Content-Range", &format!("bytes */{long}"))));
            return;
        }
    };
    let Ok(mut open) = File::open(&file) else { return refuse(request, 404) };
    // Another file has taken its place while the server ran: that is not this map any more.
    if open.metadata().map_or(true, |m| m.len() != long) || open.seek(SeekFrom::Start(from)).is_err() {
        return refuse(request, 404);
    }
    let mut headers = vec![header("Content-Type", "application/octet-stream"), header("Accept-Ranges", "bytes"), header("Cache-Control", "public, max-age=31536000, immutable")];
    if part {
        headers.push(header("Content-Range", &format!("bytes {from}-{}/{long}", from + many - 1)));
    }
    let Ok(length) = usize::try_from(many) else { return refuse(request, 500) };
    // With its length, whatever that is: whoever fetches a stretch has to know when he has all of it.
    let _ = request.respond(Response::new(StatusCode(if part { 206 } else { 200 }), headers, open.take(many), Some(length), None).with_chunked_threshold(usize::MAX));
}
/// `bytes=A-B`, `bytes=A-` or `bytes=-N` of a file of that length: from where, how many.
fn stretch(range: &str, long: u64) -> Option<(u64, u64)> {
    let (a, b) = range.trim().strip_prefix("bytes=")?.split_once('-')?;
    let (from, to) = match (a.trim(), b.trim()) {
        ("", n) => (long.checked_sub(n.parse::<u64>().ok()?.min(long))?, long.checked_sub(1)?),
        (a, "") => (a.parse().ok()?, long.checked_sub(1)?),
        (a, b) => (a.parse().ok()?, b.parse::<u64>().ok()?.min(long.checked_sub(1)?)),
    };
    (from <= to && from < long).then(|| (from, to - from + 1))
}

#[cfg(test)]
#[path = "multimap_tests.rs"]
mod tests;
