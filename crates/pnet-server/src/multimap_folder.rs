//! The folder with a server's other maps: what is in it, what each map says of
//! itself, and where it stands in the world.
//!
//! Somebody may put a map there as it came, a `.bsp` file, a ZIP from the web,
//! a FiveM resource: the program `multimap` makes a package of it, beside the
//! running server. What is new or has changed is there a few seconds later,
//! for everybody who is connected, without starting anything again.
//!
//! A map keeps its place and its number for good (`places.json`), because
//! scripts write down where in the world a house or a garage is.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use tracing::{debug, info, warn};

use super::{clean_text, spot, Mark, Place, Travel, BEGINS, BETWEEN, MARKS};
use crate::protocol::Vec3;

/// `maps.json` in that folder: whatever somebody wants otherwise. Everything
/// in it may be missing.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Wishes {
    maps: BTreeMap<String, Wish>,
    /// The map on which everybody begins who joins, instead of in the city.
    begin: Option<String>,
    /// More words for `multimap build`, by the name of the file or folder that is made into a map.
    build: BTreeMap<String, Vec<String>>,
}
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Wish {
    title: Option<String>,
    /// Where the map's own 0, 0, 0 is in the world, and how many degrees it is turned to the left.
    at: Option<[f32; 3]>,
    turn: Option<f32>,
    hour: Option<f32>,
    travel: Option<Travel>,
}
fn wishes(folder: &Path) -> Wishes {
    match std::fs::read_to_string(folder.join("maps.json")) {
        Ok(text) => serde_json::from_str::<Wishes>(text.trim_start_matches('\u{feff}')).unwrap_or_else(|error| {
            warn!(target: "maps", "maps.json is not used: {error}");
            Wishes::default()
        }),
        Err(_) => Wishes::default(),
    }
}

/// `places.json`: written by the server.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
struct Kept {
    about: String,
    maps: BTreeMap<String, Stand>,
    /// Which packages were made here, and of what.
    made: BTreeMap<String, Made>,
}
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
struct Stand {
    id: u32,
    /// Where it stands by itself, in the sea.
    at: [f32; 3],
    turn: f32,
    /// The square that is its own: its middle, and how wide it is.
    middle: [f32; 2],
    wide: f32,
    /// In the sea, above the water, or up in the sky: when that changes, so does its height.
    lies: String,
    /// An admin or a script has put it somewhere else: into the city.
    #[serde(skip_serializing_if = "Option::is_none")]
    put: Option<Put>,
}
/// Where the map's own 0, 0, 0 is in the world, and by how many degrees it is turned to the left.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Put {
    pub at: [f32; 3],
    pub turn: f32,
}
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
struct Made {
    bytes: u64,
    files: u64,
    /// The newest of its files, in milliseconds since 1970.
    time: u64,
    words: Vec<String>,
}
const KEPT: &str = "places.json";
const ABOUT_KEPT: &str = "Written by the server: where each map stands. Keep it, and what scripts have put on a map stays where it is. To move a map, use maps.json.";

/// One at a time: several servers in one process may share a folder.
static KEEPING: Mutex<()> = Mutex::new(());

fn read_kept(folder: &Path) -> Kept {
    std::fs::read_to_string(folder.join(KEPT)).ok().and_then(|text| serde_json::from_str(&text).ok()).unwrap_or_default()
}
/// Changes it, whole or not at all.
fn keep(folder: &Path, change: impl FnOnce(&mut Kept)) -> Kept {
    let _one = KEEPING.lock().unwrap_or_else(|e| e.into_inner());
    let before = read_kept(folder);
    let mut kept = before.clone();
    change(&mut kept);
    if kept != before {
        kept.about = ABOUT_KEPT.into();
        let part = folder.join(format!("{KEPT}.new"));
        let done = std::fs::write(&part, serde_json::to_string_pretty(&kept).unwrap_or_default()).and_then(|()| std::fs::rename(&part, folder.join(KEPT)));
        if let Err(error) = done {
            warn!(target: "maps", "cannot write {KEPT}, so maps may stand elsewhere after the next start: {error}");
        }
    }
    kept
}

/// Writes down that somebody has put that map there; None: that it stands at its own place again.
pub fn put(folder: &Path, name: &str, to: Option<Put>) -> Result<(), String> {
    let mut known = false;
    keep(folder, |kept| {
        if let Some(stand) = kept.maps.get_mut(name) {
            known = true;
            stand.put = to.clone();
        }
    });
    if !known {
        return Err(format!("{KEPT} does not know {name}"));
    }
    // It has to be there after the next start as well.
    if read_kept(folder).maps.get(name).map(|s| &s.put) != Some(&to) {
        return Err(format!("{KEPT} cannot be written: the server's log says why"));
    }
    Ok(())
}

/// All maps in the folder, each with its number and its place in the world.
pub fn read_folder(folder: &Path) -> Vec<Place> {
    let mut files: Vec<PathBuf> = match std::fs::read_dir(folder) {
        Ok(all) => all.filter_map(Result::ok).map(|e| e.path()).filter(|p| p.extension().is_some_and(|e| e.eq_ignore_ascii_case("lmap"))).collect(),
        Err(error) => {
            warn!(target: "maps", "cannot read the folder {}: {error}", folder.display());
            return Vec::new();
        }
    };
    files.sort();
    let wishes = wishes(folder);
    let mut out: Vec<Place> = Vec::new();
    let mut lies: Vec<(&'static str, f32)> = Vec::new();
    for file in files {
        let map = match lmap::Map::open(&file) {
            Ok(map) => map,
            Err(error) => {
                warn!(target: "maps", "{} is left out: {error}", file.display());
                continue;
            }
        };
        if out.iter().any(|p| p.name.eq_ignore_ascii_case(&map.info.name)) {
            warn!(target: "maps", "{} is left out: there is a map called {} already", file.display(), map.info.name);
            continue;
        }
        let Some(mut place) = place_of(&map, file) else { continue };
        let wish = wishes.maps.get(&place.name).cloned().unwrap_or_default();
        place.title = wish.title.map(|t| clean_text(&t, 48)).filter(|t| !t.is_empty()).unwrap_or(place.title);
        place.hour = wish.hour.or(place.hour);
        place.travel = wish.travel.unwrap_or_default();
        place.turn = wish.turn.unwrap_or(0.0);
        place.first = wishes.begin.as_ref().is_some_and(|b| b.eq_ignore_ascii_case(&place.name));
        out.push(place);
        lies.push(height(&map));
    }
    for name in wishes.maps.keys().filter(|n| !out.iter().any(|p| p.name == **n)) {
        warn!(target: "maps", "maps.json has something for {name}, but there is no such map");
    }
    if let Some(begin) = wishes.begin.as_ref().filter(|_| !out.iter().any(|p| p.first)) {
        warn!(target: "maps", "maps.json says that everybody begins on {begin}, but there is no such map: they begin in the city");
    }
    if out.is_empty() {
        return out;
    }
    let mut stands: Vec<Stand> = Vec::new();
    // Where somebody wants a map to stand, no other one gets its place.
    let wished: Vec<(String, [f32; 2], f32)> = out.iter().filter_map(|p| wishes.maps.get(&p.name)?.at.map(|at| (p.name.clone(), p.middle([at[0], at[1]]), p.wide()))).collect();
    keep(folder, |kept| {
        for (place, (how, z)) in out.iter().zip(&lies) {
            let stand = stand(place, how, *z, &kept.maps, &wished);
            kept.maps.insert(place.name.clone(), stand.clone());
            stands.push(stand);
        }
    });
    for (place, stand) in out.iter_mut().zip(stands) {
        place.id = stand.id;
        place.own = (spot(stand.at), place.turn);
        let wish = wishes.maps.get(&place.name).and_then(|w| w.at);
        place.fixed = wish.is_some();
        let (at, turn) = match (wish, stand.put) {
            (Some(at), _) => (spot(at), place.turn),
            (None, Some(put)) => (spot(put.at), put.turn),
            (None, None) => place.own,
        };
        place.stands(at, turn);
    }
    out.sort_by_key(|p| p.id);
    out
}

impl Place {
    /// How wide the square is in which it fits, turned as it is.
    fn wide(&self) -> f32 {
        let turned = if self.turn % 90.0 == 0.0 { 1.0 } else { std::f32::consts::SQRT_2 };
        (self.high[0] - self.low[0]).max(self.high[1] - self.low[1]) * turned
    }
    /// Its middle, from its own 0, 0, 0, in the directions of the world.
    fn centre(&self) -> [f32; 2] {
        let (s, c) = self.turn.to_radians().sin_cos();
        let (x, y) = ((self.low[0] + self.high[0]) / 2.0, (self.low[1] + self.high[1]) / 2.0);
        [x * c - y * s, x * s + y * c]
    }
    /// Its middle in the world, when its 0, 0, 0 is there.
    fn middle(&self, at: [f32; 2]) -> [f32; 2] {
        let c = self.centre();
        [at[0] + c[0], at[1] + c[1]]
    }
}
/// Where that one stands: where it stood before, as long as it fits there.
fn stand(place: &Place, lies: &str, z: f32, all: &BTreeMap<String, Stand>, wished: &[(String, [f32; 2], f32)]) -> Stand {
    let mut others: Vec<([f32; 2], f32)> = all.iter().filter(|(name, _)| **name != place.name).map(|(_, s)| (s.middle, s.wide)).collect();
    others.extend(wished.iter().filter(|w| w.0 != place.name).map(|w| (w.1, w.2)));
    let fits = |middle: [f32; 2], wide: f32, between: f32| others.iter().all(|o| (0..2).any(|k| (o.0[k] - middle[k]).abs() >= (o.1 + wide) / 2.0 + between));
    let (wide, centre) = (place.wide(), place.centre());
    let put = |middle: [f32; 2]| [(middle[0] - centre[0]).round(), (middle[1] - centre[1]).round()];
    let known = all.get(&place.name).filter(|k| k.id > 0);
    let put_there = known.and_then(|k| k.put.clone());
    if let Some(known) = known {
        let height = if known.lies == lies { known.at[2] } else { z };
        // It stays where it is, however it has grown; turned, it stays in its square.
        let at = if known.turn == place.turn { [known.at[0], known.at[1]] } else { put(known.middle) };
        let middle = place.middle(at);
        if fits(middle, wide, BETWEEN / 3.0) {
            return Stand { id: known.id, at: [at[0], at[1], height], turn: place.turn, middle, wide, lies: lies.into(), put: put_there };
        }
        info!(target: "maps", "{} has grown into its neighbour: it stands somewhere else now", place.name);
    }
    let id = known.map_or_else(|| all.values().map(|s| s.id).max().unwrap_or(0) + 1, |k| k.id);
    let middle = free(wide, &fits);
    let at = put(middle);
    Stand { id, at: [at[0], at[1], z], turn: place.turn, middle: place.middle(at), wide, lies: lies.into(), put: put_there }
}
/// The first free place far out in the sea, east of the land: beside the ones that are there before it goes farther out, because
/// the farther out, the coarser the steps in which a game can say where something is.
fn free(wide: f32, fits: &dyn Fn([f32; 2], f32, f32) -> bool) -> [f32; 2] {
    for column in 0..400 {
        let x = EDGE + wide / 2.0 + column as f32 * 500.0;
        for step in 0..=48 {
            for y in [step as f32 * 250.0, step as f32 * -250.0] {
                if fits([x, y], wide, BETWEEN) {
                    return [x, y];
                }
            }
        }
    }
    [EDGE + wide / 2.0 + 200_000.0, 0.0]
}
/// Nothing of the game's own is farther east than that, nor can it be seen from there.
const EDGE: f32 = 14_000.0;

/// How high the map's own 0 is. A map with a sea has it where the world has
/// its own; any other stands a little above the water, or up in the sky.
fn height(map: &lmap::Map) -> (&'static str, f32) {
    if map.info.in_the_sky {
        return ("sky", 600.0);
    }
    if let Some(water) = map.info.water {
        return ("sea", (-water).round());
    }
    let low = map.cells.iter().filter(|c| c.solid != lmap::NONE).map(|c| c.low[2]).fold(f32::MAX, f32::min);
    ("ground", if low < 1e6 { (4.0 - low).round() } else { 0.0 })
}

fn place_of(map: &lmap::Map, file: PathBuf) -> Option<Place> {
    let solid: Vec<&lmap::Cell> = map.cells.iter().filter(|c| c.solid != lmap::NONE).collect();
    let mut begins: Vec<([f32; 3], f32)> = map.spots.iter().filter(|s| s.kind == lmap::spot::SPAWN).map(|s| (s.at, s.heading)).collect();
    if solid.is_empty() || begins.is_empty() {
        warn!(target: "maps", "{} is left out: it has no ground, or no place to begin at", file.display());
        return None;
    }
    // Garages, gates of a race, a grid: what its maker has given a name. A shooter has thousands of things lying about, without one.
    let marks: Vec<Mark> = map
        .spots
        .iter()
        .filter(|s| matches!(s.kind, lmap::spot::VEHICLE | lmap::spot::PLACE))
        .map(|s| Mark { vehicle: s.kind == lmap::spot::VEHICLE, name: clean_text(map.name(s.name), 48), at: s.at, heading: s.heading })
        .filter(|m| !m.name.is_empty())
        .take(MARKS)
        .collect();
    // From all over the map, not the first ones of a long list.
    if begins.len() > BEGINS {
        begins = (0..BEGINS).map(|i| begins[i * begins.len() / BEGINS]).collect();
    }
    let edge = |k: usize, high: bool| solid.iter().map(|c| if high { c.high[k] } else { c.low[k] }).fold(if high { f32::MIN } else { f32::MAX }, if high { f32::max } else { f32::min });
    let low = [edge(0, false), edge(1, false), edge(2, false)];
    let info = &map.info;
    let title = clean_text(&info.title, 48);
    Some(Place {
        id: 0,
        name: info.name.clone(),
        title: if title.is_empty() { info.name.clone() } else { title },
        about: clean_text(&info.about, 120),
        by: clean_text(&info.author, 40),
        file,
        bytes: map.long,
        // As it is, and not larger than what every player may be asked to fetch.
        picture: info.picture.and_then(|n| map.blobs.get(n as usize)).filter(|b| b.packed == 0 && b.stored > 0 && b.stored <= 2 << 20).map(|b| (b.at, b.stored)),
        hash: map.id.iter().map(|b| format!("{b:02x}")).collect(),
        at: Vec3::default(),
        turn: 0.0,
        city: false,
        own: Default::default(),
        fixed: false,
        low,
        high: [edge(0, true), edge(1, true), edge(2, true)],
        hour: info.hour.filter(|h| (0.0..24.0).contains(h)),
        floor: info.floor.unwrap_or(low[2] - 60.0),
        travel: Travel::All,
        first: false,
        begins,
        marks,
    })
}

// ---- what comes into the folder while the server runs

/// Looks after the folder until it is dropped.
pub struct Keeper {
    mail: Arc<Mutex<Option<Vec<Place>>>>,
    over: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}
impl Keeper {
    /// `every`: how long it waits between two looks.
    pub fn start(folder: PathBuf, builder: Option<Builder>, every: Duration) -> Self {
        let (mail, over) = (Arc::<Mutex<Option<Vec<Place>>>>::default(), Arc::<AtomicBool>::default());
        // What is there now has been read already.
        let known = packages(&folder);
        let (to, end) = (mail.clone(), over.clone());
        let thread = std::thread::Builder::new().name("maps-folder".into()).spawn(move || Watch { folder, builder, known, end, seen: BTreeMap::new(), failed: BTreeMap::new(), told: false }.run(&to, every));
        if let Err(error) = &thread {
            warn!(target: "maps", "nobody looks after the folder with the maps: {error}");
        }
        Self { mail, over, thread: thread.ok() }
    }
    /// The whole list, when something in it is new.
    pub fn news(&self) -> Option<Vec<Place>> {
        self.mail.try_lock().ok()?.take()
    }
}
impl Drop for Keeper {
    fn drop(&mut self) {
        self.over.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            thread.join().ok();
        }
    }
}

type Packages = Vec<(PathBuf, u64, Option<SystemTime>)>;
fn packages(folder: &Path) -> Packages {
    let mut out: Packages = std::fs::read_dir(folder)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| {
            let name = e.file_name().to_string_lossy().to_ascii_lowercase();
            name.ends_with(".lmap") || name == "maps.json"
        })
        .filter_map(|e| e.metadata().ok().map(|m| (e.path(), m.len(), m.modified().ok())))
        .collect();
    out.sort();
    out
}

/// What `multimap build` can read, by its name or by what is in it.
fn is_source(path: &Path) -> bool {
    let end = path.extension().map(|e| e.to_string_lossy().to_ascii_lowercase()).unwrap_or_default();
    if path.is_file() {
        return matches!(end.as_str(), "bsp" | "pk3" | "gma" | "zip" | "rpf" | "glb" | "gltf" | "fbx" | "obj" | "kn5");
    }
    let there = |name: &str| path.join(name).exists();
    path.is_dir()
        && (["stream", "fxmanifest.lua", "__resource.lua", "data/gta.dat", "data/gta_vc.dat", "data/gta3.dat"].iter().any(|n| there(n))
            || holds_a_model(path))
}
/// A model as it was packed by somebody: `source/house.fbx`, `textures/`; or a race track.
fn holds_a_model(path: &Path) -> bool {
    let mut open = vec![(path.to_path_buf(), 0)];
    let mut looks = 0;
    while let Some((folder, deep)) = open.pop() {
        for e in std::fs::read_dir(folder).into_iter().flatten().flatten() {
            looks += 1;
            let name = e.file_name().to_string_lossy().to_ascii_lowercase();
            if [".glb", ".gltf", ".fbx", ".obj", ".kn5", ".bsp", ".ymap", ".ybn"].iter().any(|end| name.ends_with(end)) {
                return true;
            }
            if looks > 4000 {
                return false;
            }
            if deep < 3 && e.file_type().is_ok_and(|t| t.is_dir()) {
                open.push((e.path(), deep + 1));
            }
        }
    }
    false
}
/// How much there is of it, and how new it is.
fn stamp(path: &Path) -> Made {
    let mut out = Made::default();
    let mut open = vec![(path.to_path_buf(), 0)];
    while let Some((at, deep)) = open.pop() {
        let Ok(about) = std::fs::metadata(&at) else { continue };
        if about.is_dir() {
            if deep < 12 && out.files < 200_000 {
                open.extend(std::fs::read_dir(&at).into_iter().flatten().flatten().map(|e| (e.path(), deep + 1)));
            }
            continue;
        }
        out.files += 1;
        out.bytes += about.len();
        let time = about.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map_or(0, |t| t.as_millis() as u64);
        out.time = out.time.max(time);
    }
    out
}
/// The program that makes packages, and the words that come first.
#[derive(Clone, Debug)]
pub struct Builder {
    pub program: PathBuf,
    pub first: Vec<String>,
}
impl Builder {
    /// The one that was named, this program itself when it can do that, the one beside it, or the one that the system finds.
    pub fn find(wanted: Option<&Path>, able: bool) -> Option<Self> {
        let name = if cfg!(windows) { "multimap.exe" } else { "multimap" };
        let own = std::env::current_exe().ok();
        if wanted.is_none() && able {
            return Some(Self { program: own?, first: vec!["maps".into()] });
        }
        let beside = own.and_then(|p| p.parent().map(|p| p.join(name)));
        wanted
            .map(Path::to_path_buf)
            .into_iter()
            .chain(beside)
            .chain(std::env::var_os("PATH").iter().flat_map(std::env::split_paths).map(|p| p.join(name)))
            .find(|p| p.is_file())
            .map(|program| Self { program, first: Vec::new() })
    }
}

struct Watch {
    folder: PathBuf,
    builder: Option<Builder>,
    known: Packages,
    end: Arc<AtomicBool>,
    /// How each source looked the last time: one that is still being copied changes.
    seen: BTreeMap<PathBuf, Made>,
    failed: BTreeMap<PathBuf, Made>,
    told: bool,
}
impl Watch {
    fn over(&self) -> bool {
        self.end.load(Ordering::Relaxed)
    }
    fn run(mut self, mail: &Mutex<Option<Vec<Place>>>, every: Duration) {
        let mut before = self.known.clone();
        loop {
            self.sources();
            let now = packages(&self.folder);
            // Twice the same: nobody writes to it any more.
            if now != self.known && now == before {
                self.known = now.clone();
                let places = read_folder(&self.folder);
                *mail.lock().unwrap_or_else(|e| e.into_inner()) = Some(places);
            }
            before = now;
            for _ in 0..(every.as_millis() / 50).max(1) {
                if self.over() {
                    return;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    }
    /// Makes packages of what has none yet, or an old one.
    fn sources(&mut self) {
        let mut all: Vec<PathBuf> = std::fs::read_dir(&self.folder).into_iter().flatten().flatten().map(|e| e.path()).filter(|p| !p.file_name().is_some_and(|n| n.to_string_lossy().starts_with(['.', '_']))).filter(|p| is_source(p)).collect();
        all.sort();
        if all.is_empty() {
            return;
        }
        let (kept, words) = (read_kept(&self.folder), wishes(&self.folder).build);
        for source in all {
            if self.over() {
                return;
            }
            let name = source.file_name().map_or(String::new(), |n| n.to_string_lossy().to_string());
            let stem = if source.is_dir() { name.clone() } else { source.file_stem().map_or(name.clone(), |n| n.to_string_lossy().to_string()) };
            let target = self.folder.join(format!("{stem}.lmap"));
            let now = Made { words: words.get(&name).cloned().unwrap_or_default(), ..stamp(&source) };
            let there = std::fs::metadata(&target).ok();
            let done = match kept.made.get(&name) {
                Some(made) => there.is_some() && *made == now,
                // Somebody has made it himself.
                None => there.and_then(|t| t.modified().ok()).and_then(|t| t.duration_since(UNIX_EPOCH).ok()).is_some_and(|t| t.as_millis() as u64 >= now.time),
            };
            if done || self.failed.get(&source) == Some(&now) {
                continue;
            }
            if self.seen.insert(source.clone(), now.clone()) != Some(now.clone()) {
                continue;  // it is new, or somebody is still copying it: at the next look
            }
            let Some(builder) = &self.builder else {
                if !std::mem::replace(&mut self.told, true) {
                    warn!(target: "maps", "{name} could be a map, but the program that makes maps is not here: put multimap{} beside the server, or say where it is with --maps-builder", if cfg!(windows) { ".exe" } else { "" });
                }
                return;
            };
            info!(target: "maps", "making a map of {name}: that takes from a few seconds to some minutes, and nobody has to wait for it");
            let begin = std::time::Instant::now();
            match self.build(builder, &source, &target, &now.words) {
                Ok(()) => {
                    info!(target: "maps", "{name} is made into {stem}.lmap, in {:.0} s", begin.elapsed().as_secs_f32());
                    keep(&self.folder, |kept| drop(kept.made.insert(name, now)));
                }
                Err(_) if self.over() => return,
                Err(why) => {
                    warn!(target: "maps", "no map could be made of {name}: {why}");
                    self.failed.insert(source, now);
                }
            }
        }
    }
    fn build(&self, builder: &Builder, source: &Path, target: &Path, words: &[String]) -> Result<(), String> {
        let mut command = Command::new(&builder.program);
        command.args(&builder.first).arg("build").arg(source).arg("-o").arg(target).args(words).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::piped());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            // No window, and whoever plays goes first.
            command.creation_flags(0x0800_0000 | 0x0000_4000);
        }
        let mut child = command.spawn().map_err(|e| format!("{} does not start: {e}", builder.program.display()))?;
        // It says what it does while it does it.
        let words = child.stderr.take();
        let listen = std::thread::spawn(move || {
            use std::io::BufRead;
            let mut last = String::new();
            for line in words.into_iter().flat_map(|w| std::io::BufReader::new(w).split(b'\n')).map_while(Result::ok) {
                let line = String::from_utf8_lossy(&line).trim().to_string();
                if !line.is_empty() {
                    debug!(target: "maps", "{line}");
                    last = line;
                }
            }
            last
        });
        let done = loop {
            match child.try_wait() {
                Ok(Some(done)) => break done,
                Ok(None) if self.over() => {
                    child.kill().ok();
                    child.wait().ok();
                    return Err("the server ends".into());
                }
                Ok(None) => std::thread::sleep(Duration::from_millis(50)),
                Err(e) => return Err(e.to_string()),
            }
        };
        let last = listen.join().unwrap_or_default();
        if done.success() {
            return Ok(());
        }
        Err(clean_text(last.strip_prefix("multimap: ").unwrap_or(&last), 400))
    }
}
