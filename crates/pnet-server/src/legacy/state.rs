//! Authoritative server state. This module has no GNS or HTTP dependency so
//! the state machine can be tested at 2048-player scale without sockets.

use crate::auth::Identity;
use crate::cluster::packed::{Row, Rows};
use crate::charstore::CharacterStore;
use crate::database::{CharacterRow, CharacterSave};
use crate::extensions::{rights, WorldHold};
use crate::npc::{NpcRegistry, NpcStats, NPC_STALL_MS};
use crate::progress::{ProgressRecord, ProgressStore};
use crate::protocol::*;
use pnet_core::game_protocol as core_protocol;
use pnet_core::proto10::{PlayerState, RawState, StateLimits};
use pnet_core::proto11::IdHasher;
use pnet_core::zone::{self, ZoneId};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::path::Path;
use std::sync::Arc;

use parking_lot::Mutex;
use tracing::{debug, info, warn};

/// Players and vehicles by id. The ids are the server's own, so nobody can
/// choose them to collide.
type IdMap<V> = HashMap<u64, V, std::hash::BuildHasherDefault<IdHasher>>;

pub const PLAYER_INTEREST_RADIUS: f32 = 350.0;
pub const VEHICLE_INTEREST_RADIUS: f32 = 450.0;
/// Most players and vehicles in one protocol 9 snapshot, whatever the server's
/// view limits say: it repeats every field, so more would not fit a frame.
pub const MAX_SNAPSHOT_PLAYERS: usize = 64;
pub const MAX_SNAPSHOT_VEHICLES: usize = 128;
/// The same two limits above this many players online.
const CROWDED_SERVER: usize = 200;
const CROWDED_SNAPSHOT_PLAYERS: usize = 32;
const CROWDED_SNAPSHOT_VEHICLES: usize = 64;
/// Profiles sent in a Welcome. Clients use snapshots for the player view; a
/// full roster would make every join serialize and send the whole server.
pub const MAX_WELCOME_PEERS: usize = 256;
/// Snapshots carry every vehicle in view; far fewer than this fit a Welcome.
const MAX_WELCOME_VEHICLES: usize = 64;
/// Horizontal ground speed envelope on foot. Sprinting is ~7-8 m/s; the
/// headroom covers ladders, vaults and short ragdoll slides.
const MAX_FOOT_SPEED: f32 = 14.0;
/// Vertical envelope on foot: a fall from a roof reaches ~55 m/s.
const MAX_FOOT_VERTICAL_SPEED: f32 = 70.0;
/// Any validated vehicle occupant. Jets and fast helicopters are the upper
/// bound; cars, bikes and boats are far below it.
pub const MAX_VEHICLE_SPEED: f32 = 220.0;
const MAX_VEHICLE_VERTICAL_SPEED: f32 = 120.0;
/// The adapter sends up to 60 movement packets a second (30 before 0.5.0). A
/// line that stood still for a second brings those of two at once; more than
/// this is spam or a forged client.
const MAX_INPUTS_PER_SECOND: u32 = 150;
/// A velocity above this multiple of the envelope is a violation; the value is
/// clamped to the envelope either way.
const VELOCITY_VIOLATION_SCALE: f32 = 2.0;
/// A re-anchored move that jumps this far is a menu teleport, not a hitch.
/// Respawns and interior transitions are short; cheat menus cross the map.
const TELEPORT_STRIKE_DISTANCE: f32 = 250.0;
/// Teleports are counted apart from the other strikes, with this many times the strike budget. The game moves a player
/// across the map by itself (a story scene, a load, a hospital respawn), and with the shared budget of five a minute a
/// client whose game sat in its story mode was kicked for it (0.10.9). A teleport menu goes far past this.
const TELEPORT_STRIKE_FACTOR: u32 = 3;
/// Warps this soon after the player's first world position are the game placing them: not counted. A respawn gets no
/// such grace, because health is the client's word; its one warp fits the budget.
const SPAWN_WARP_GRACE_MS: u64 = 20_000;
/// The highest weapon id the protocol carries.
const MAX_WEAPON_ID: u32 = 255;
/// Fixed slack on top of the speed envelope (position noise, step-ups).
const MOVEMENT_SLACK: f32 = 3.0;
/// Packets can arrive bunched in one poll. Never judge a packet against less
/// than this much elapsed time, or a burst of honest packets is rejected.
const MIN_MOVE_WINDOW_MS: u64 = 150;
/// A long title hitch (streaming, shader compile) is still a legal gap.
const MAX_MOVE_WINDOW_MS: u64 = 5_000;
/// A transform the envelope refused is accepted after this many consecutive,
/// mutually consistent reports spanning RESYNC_MIN_MS. This is how a respawn,
/// a story teleport or an interior transition re-anchors the server instead of
/// freezing the player at a stale point forever (which used to make the client
/// reconcile yank the driver out of the car).
const RESYNC_CONSISTENT_PACKETS: u32 = 5;
const RESYNC_MIN_MS: u64 = 600;
/// Entering is validated against the vehicle's last and predicted position.
const MAX_VEHICLE_ENTRY_DISTANCE: f32 = 12.0;
/// A claim is the claimer's own report of the vehicle it is sitting in.
const MAX_VEHICLE_CLAIM_DISTANCE: f32 = 30.0;
/// Claimed vehicles per player. The oldest empty one is recycled first.
const MAX_CLAIMED_PER_PLAYER: usize = 6;
/// An empty claimed vehicle is removed after this long.
const CLAIMED_IDLE_DESPAWN_MS: u64 = 10 * 60_000;
/// An empty wreck goes sooner, so nobody who joins later finds a whole car in
/// its place.
const WRECK_DESPAWN_MS: u64 = 60_000;
/// Bits of `Vehicle::flags` (0.10.2). The client that runs the car packs its
/// damage in there: tyres, windows, doors, engine and body. The server reads
/// only these two.
pub const VEHICLE_WRECKED: u32 = 1 << 20;
pub const VEHICLE_DAMAGE_KNOWN: u32 = 1 << 31;
/// An empty vehicle whose claimer left is removed after this long by default.
pub const DEFAULT_VEHICLE_ORPHAN_MS: u64 = 30_000;
const MAX_XP_PER_PACKET: u32 = 5;
const XP_PER_METRE: f32 = 0.1;
const XP_PER_LEVEL: u32 = 500;
const CHAT_WINDOW_MS: u64 = 1_000;
const MAX_CHAT_PER_WINDOW: u8 = 3;
/// The companion keeps a small shared history. In-game chat and companion
/// chat both go into it, so either side sees the same conversation.
const MAX_COMPANION_CHAT: usize = 200;
const COMPANION_CHAT_INITIAL: usize = 50;
const COMPANION_CHAT_BATCH: usize = 100;
const COMPANION_CHAT_NAME_LEN: usize = 48;
/// One real second advances 30 in-game seconds: a full day is 48 real minutes.
const WORLD_CLOCK_SCALE: f64 = 30.0;
/// Weather is re-rolled once per in-game hour (two real minutes).
const WEATHER_BLOCK_SECONDS: u32 = 3_600;
pub const WEATHER_NAMES: [&str; 9] = [
    "EXTRASUNNY",
    "CLEAR",
    "CLOUDS",
    "OVERCAST",
    "FOGGY",
    "RAIN",
    "THUNDER",
    "SMOG",
    "WINDY",
];

fn weather_for_block(day: u32, block: u64) -> u8 {
    let mut hash = (day as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15)
        ^ block.wrapping_mul(0xD6E8_FEB8_6659_FD93);
    hash ^= hash >> 30;
    hash = hash.wrapping_mul(0xBF58_476D_1CE4_E5B9);
    hash ^= hash >> 27;
    hash = hash.wrapping_mul(0x94D0_49BB_1331_11EB);
    hash ^= hash >> 31;
    (hash % WEATHER_NAMES.len() as u64) as u8
}

/// Server-side envelope state for one moving thing (a player or a vehicle).
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct MoveGuard {
    /// Time of the last accepted transform; 0 before the first one.
    last_ms: u64,
    /// Consecutive refused transforms.
    streak: u32,
    streak_since_ms: u64,
    /// How many of the refused transforms in this streak agree with the one
    /// before them (a real warp produces a consistent new track).
    consistent: u32,
    last_rejected: Option<(Vec3, u64)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MoveVerdict {
    Accepted,
    /// Refused by the envelope but accepted as a re-anchor after a sustained,
    /// self-consistent track (respawn, story teleport, long hitch).
    Resynced,
    Rejected,
}

impl MoveGuard {
    fn window_secs(from_ms: u64, to_ms: u64) -> f32 {
        to_ms
            .saturating_sub(from_ms)
            .clamp(MIN_MOVE_WINDOW_MS, MAX_MOVE_WINDOW_MS) as f32
            / 1_000.0
    }

    fn within(from: Vec3, to: Vec3, secs: f32, horizontal: f32, vertical: f32) -> bool {
        let dx = to.x - from.x;
        let dy = to.y - from.y;
        let dz = (to.z - from.z).abs();
        let planar = (dx * dx + dy * dy).sqrt();
        planar.is_finite()
            && planar <= horizontal * secs + MOVEMENT_SLACK
            && dz <= vertical * secs + MOVEMENT_SLACK
    }

    fn check(
        &mut self,
        from: Vec3,
        to: Vec3,
        at_ms: u64,
        horizontal: f32,
        vertical: f32,
    ) -> MoveVerdict {
        if self.last_ms == 0 {
            self.accept(at_ms);
            return MoveVerdict::Accepted;
        }
        let secs = Self::window_secs(self.last_ms, at_ms);
        if Self::within(from, to, secs, horizontal, vertical) {
            self.accept(at_ms);
            return MoveVerdict::Accepted;
        }
        if self.streak == 0 {
            self.streak_since_ms = at_ms;
            self.consistent = 0;
        }
        self.streak += 1;
        if let Some((previous, previous_ms)) = self.last_rejected {
            let secs = Self::window_secs(previous_ms, at_ms);
            if Self::within(previous, to, secs, horizontal, vertical) {
                self.consistent += 1;
            } else {
                self.consistent = 0;
            }
        }
        self.last_rejected = Some((to, at_ms));
        if self.consistent >= RESYNC_CONSISTENT_PACKETS
            && at_ms.saturating_sub(self.streak_since_ms) >= RESYNC_MIN_MS
        {
            self.accept(at_ms);
            return MoveVerdict::Resynced;
        }
        MoveVerdict::Rejected
    }

    fn accept(&mut self, at_ms: u64) {
        self.last_ms = at_ms;
        self.streak = 0;
        self.consistent = 0;
        self.last_rejected = None;
    }
}

/// A player of another zone, as the gateway last saw him, while a message of
/// his about a player of this zone is handled.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Guest {
    pub id: u64,
    pub position: Vec3,
    pub health: f32,
    pub flags: u32,
}

/// Full live state moved between zones for one player and everything that
/// rides with them: the player record, the vehicle they sit in, and every
/// occupant of that vehicle (with any vehicle those occupants sit in).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ZoneTransfer {
    pub players: Vec<Player>,
    pub vehicles: Vec<Vehicle>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Player {
    pub profile: PlayerProfile,
    /// `normalized_name` of the profile's name, which never changes online.
    name_key: String,
    /// The name as state frames share it: one string, however often it is shown.
    #[serde(skip)]
    shown_name: std::sync::OnceLock<std::sync::Arc<str>>,
    /// Account owner when accounts are enabled. Carried across zone handoffs
    /// so the target zone can save the character without waiting for a sync.
    #[serde(default)]
    pub account_id: Option<u64>,
    pub position: Vec3,
    pub velocity: Vec3,
    pub yaw: f32,
    pub pitch: f32,
    pub health: f32,
    pub armor: f32,
    pub weapon: u32,
    pub flags: u32,
    pub vehicle_id: u64,
    pub seat: u8,
    pub seq: u32,
    pub character_hash: u32,
    pub model: u64,
    pub level: u16,
    pub xp: u32,
    /// A client may report the landing-screen placeholder before it enters the
    /// world. Until its first real position is accepted, allow that one world
    /// spawn jump; ordinary movement stays distance-checked afterwards.
    spawn_confirmed: bool,
    last_update_ms: u64,
    last_chat_ms: u64,
    chat_in_window: u8,
    metres_since_xp: f32,
    guard: MoveGuard,
    /// Anti-cheat strikes and the start of their window.
    ac_window_start_ms: u64,
    ac_violations: u32,
    /// Teleports since `teleport_window_start_ms` (see TELEPORT_STRIKE_FACTOR).
    #[serde(default)]
    teleport_window_start_ms: u64,
    /// An admin takes him there: where, and until when it may take.
    expected_at: Option<(Vec3, u64)>,
    #[serde(default)]
    teleports: u32,
    /// When the player's first world position was accepted.
    #[serde(default)]
    spawned_ms: u64,
    /// Movement packets counted in the current one-second window.
    input_window_start_ms: u64,
    input_count: u32,
}

/// Counts one teleport against its own, larger budget. Returns the kick reason when it is used up.
fn teleport_strike(
    player: &mut Player,
    at_ms: u64,
    strikes: u32,
    window_ms: u64,
) -> Option<&'static str> {
    if window_over(at_ms, player.teleport_window_start_ms, window_ms) {
        player.teleport_window_start_ms = at_ms;
        player.teleports = 0;
    }
    player.teleports = player.teleports.saturating_add(1);
    if strikes > 0 && player.teleports >= strikes.saturating_mul(TELEPORT_STRIKE_FACTOR) {
        player.teleports = 0;
        Some("teleport-sized movement")
    } else {
        None
    }
}

/// Counts one anti-cheat strike. Returns the reason when the player reaches the
/// configured strike count inside the window; the caller queues the kick.
fn ac_strike(
    player: &mut Player,
    at_ms: u64,
    strikes: u32,
    window_ms: u64,
    reason: &'static str,
) -> Option<&'static str> {
    if window_over(at_ms, player.ac_window_start_ms, window_ms) {
        player.ac_window_start_ms = at_ms;
        player.ac_violations = 0;
    }
    player.ac_violations = player.ac_violations.saturating_add(1);
    if strikes > 0 && player.ac_violations >= strikes {
        player.ac_violations = 0;
        Some(reason)
    } else {
        None
    }
}

/// Whether a client's state is not newer than the last one that counted; none
/// counted yet when that is 0. Clients since 0.4.0 number their states by a
/// clock that goes round after 99 days.
fn stale(seq: u32, last: u32) -> bool {
    last != 0 && seq.wrapping_sub(last) as i32 <= 0
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Vehicle {
    pub id: u64,
    pub model: u64,
    pub position: Vec3,
    pub rotation: Quat,
    pub velocity: Vec3,
    pub health: f32,
    pub doors: u8,
    pub honk: bool,
    pub engine: bool,
    pub flags: u32,
    pub driver: u64,
    /// Who drove it last. Nobody is at the wheel of a car that burns out after
    /// its driver got out; that player's game still runs it.
    last_driver: u64,
    /// Whose game moves it while nobody drives it (0: nobody's), and when it
    /// said so last.
    mover: u64,
    moved_ms: u64,
    /// The driver's last reported body state byte, so a driver's unchanged
    /// input cannot undo a passenger's door or window change.
    last_input_doors: u8,
    /// Claiming player, 0 for server/mod vehicles (which never despawn).
    pub owner: u64,
    /// The claimer's token for this vehicle, so a repeated claim is idempotent.
    pub claim: u32,
    pub occupants: [u64; MAX_VEHICLE_SEATS],
    pub seq: u32,
    last_update_ms: u64,
    last_occupied_ms: u64,
    created_ms: u64,
    guard: MoveGuard,
}

/// How far from an empty vehicle a player may be whose game moves it: whose
/// own car pushes it, and who jumped out while it was rolling.
const EMPTY_REACH: f32 = 40.0;
const EMPTY_REACH_DROVE: f32 = 200.0;
/// As long as nothing has come from the game that moves it, no other one may.
const EMPTY_HOLD_MS: u64 = 700;

/// The most health a vehicle may report next (one repair step, or anything
/// after it was at zero).
fn vehicle_health_cap(now: f32) -> f32 {
    if now <= 0.0 {
        5000.0
    } else {
        (now + 200.0).min(5000.0)
    }
}

impl Vehicle {
    /// The game that runs it says it blew up or burnt out.
    pub fn is_wrecked(&self) -> bool {
        self.flags & VEHICLE_DAMAGE_KNOWN != 0 && (self.flags & VEHICLE_WRECKED != 0 || self.health <= 0.0)
    }

    pub fn snapshot(&self) -> VehicleSnapshot {
        self.snapshot_at(now_ms())
    }

    pub fn snapshot_at(&self, at_ms: u64) -> VehicleSnapshot {
        VehicleSnapshot {
            id: self.id,
            model: self.model,
            position: self.position,
            rotation: self.rotation,
            velocity: self.velocity,
            health: self.health,
            doors: self.doors,
            honk: self.honk,
            engine: self.engine,
            flags: self.flags,
            driver: self.driver,
            owner: self.owner,
            occupants: self
                .occupants
                .iter()
                .enumerate()
                .filter(|(_, id)| **id != 0)
                .map(|(seat, id)| SeatOccupant {
                    seat: seat as u8,
                    player: *id,
                })
                .collect(),
            seq: self.seq,
            age_ms: age_ms(self.last_update_ms, at_ms),
        }
    }

    fn new(id: u64, model: u64, position: Vec3, at_ms: u64) -> Self {
        Self {
            id,
            model,
            position,
            rotation: Quat::IDENTITY,
            velocity: Vec3::new(0.0, 0.0, 0.0),
            health: 1000.0,
            doors: 0,
            honk: false,
            engine: false,
            flags: 0,
            driver: 0,
            last_driver: 0,
            mover: 0,
            moved_ms: 0,
            last_input_doors: 0,
            owner: 0,
            claim: 0,
            occupants: [0; MAX_VEHICLE_SEATS],
            seq: 0,
            last_update_ms: 0,
            last_occupied_ms: at_ms,
            created_ms: at_ms,
            guard: MoveGuard::default(),
        }
    }

    pub fn contains(&self, player_id: u64) -> bool {
        self.occupants.contains(&player_id)
    }

    pub fn is_empty(&self) -> bool {
        self.occupants.iter().all(|id| *id == 0)
    }

    /// Where the vehicle should be now, given its last report and velocity.
    fn predicted(&self, at_ms: u64) -> Vec3 {
        let age = at_ms.saturating_sub(self.last_update_ms).min(1_000) as f32 / 1_000.0;
        if self.last_update_ms == 0 || !self.velocity.is_finite() {
            return self.position;
        }
        Vec3::new(
            self.position.x + self.velocity.x * age,
            self.position.y + self.velocity.y * age,
            self.position.z + self.velocity.z * age,
        )
    }

    fn speed(&self) -> f32 {
        let v = self.velocity;
        let speed = (v.x * v.x + v.y * v.y + v.z * v.z).sqrt();
        if speed.is_finite() {
            speed
        } else {
            0.0
        }
    }
}

impl Player {
    #[allow(dead_code)]
    pub fn snapshot(&self) -> PlayerSnapshot {
        self.snapshot_at(now_ms())
    }

    pub fn snapshot_at(&self, at_ms: u64) -> PlayerSnapshot {
        PlayerSnapshot {
            id: self.profile.id,
            name: self.profile.name.clone(),
            position: self.position,
            velocity: self.velocity,
            yaw: self.yaw,
            pitch: self.pitch,
            health: self.health,
            armor: self.armor,
            weapon: self.weapon,
            flags: self.flags,
            vehicle_id: self.vehicle_id,
            seat: self.seat,
            seq: self.seq,
            age_ms: age_ms(self.last_update_ms, at_ms),
            character_hash: self.character_hash,
            model: self.model,
            level: self.level,
            xp: self.xp,
        }
    }
}

/// What a client event produced: events for everyone, and events only for
/// the sender (claim answers and enter rejections).
#[derive(Clone, Debug, Default)]
pub struct EventOutcome {
    pub broadcast: Vec<WorldEvent>,
    pub reply: Vec<WorldEvent>,
}

/// Who receives one world event (`Core::event_scope`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum EventScope {
    All,
    Player(u64),
    /// The players within `radius` of `position`, and `also` (0 = nobody).
    Near { position: Vec3, radius: f32, also: u64 },
}

/// A vehicle event reaches this much farther than the vehicle view radius:
/// a car seen at the edge of the view still gets its door, horn and removal.
pub const VEHICLE_EVENT_MARGIN: f32 = 150.0;
/// Most players one near vehicle event is sent to (the event's own player is
/// added by the caller). Every near event is a reliable message to each
/// player: in an overcrowded area, sending one VehicleEntered or VehicleSpawned
/// to every player within the view radius made a 30,000-bot crowd in one place
/// flood the gateway with millions of frames and drop sessions. The nearest
/// players get the event; snapshots still carry every vehicle and occupant.
pub const MAX_NEAR_EVENT_PLAYERS: usize = 64;
/// How long `event_scope` still knows where a removed vehicle stood.
const REMOVED_VEHICLE_MEMORY_MS: u64 = 10_000;
const MAX_REMEMBERED_REMOVALS: usize = 4_096;

impl EventOutcome {
    fn broadcast(event: WorldEvent) -> Self {
        Self {
            broadcast: vec![event],
            reply: Vec::new(),
        }
    }

    fn rejected(vehicle_id: u64, seat: u8, reason: impl Into<String>) -> Self {
        Self {
            broadcast: Vec::new(),
            reply: vec![WorldEvent::VehicleEnterRejected {
                vehicle_id,
                seat,
                reason: reason.into(),
            }],
        }
    }
}

/// Who may join by name. Bans and blocks outlive a restart (`--moderation`).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct NamePolicy {
    pub allowlist_only: bool,
    pub allowed: BTreeSet<String>,
    pub blocked: BTreeSet<String>,
    pub banned: BTreeSet<String>,
    /// The accounts behind banned names: another name does not bring them back (0.5.0).
    pub banned_accounts: BTreeMap<u64, String>,
    /// Admins added on the website (`roster.rs`), by `AdminEntry::key`. An
    /// entry decides for its player, also over `--admins`.
    pub admins: BTreeMap<String, AdminEntry>,
    /// Why nobody new gets in for now (`/v1/joins/pause`); empty: everybody
    /// does. Whoever is on stays, and admins always get in. Never kept in the
    /// file: a server that comes back is open.
    pub paused: String,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AdminRole {
    #[default]
    Moderator,
    Admin,
    /// Manages the other admins.
    Super,
}

/// One admin: who it is, what he may do, and who decided that.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AdminEntry {
    /// The account. 0 on a server without accounts: the name counts then.
    pub account_id: u64,
    pub username: String,
    /// The character's name, or what the account calls itself.
    pub name: String,
    pub role: AdminRole,
    /// `extensions::rights`.
    pub rights: u16,
    pub note: String,
    pub added_by: String,
    pub added_ms: u64,
    pub changed_by: String,
    pub changed_ms: u64,
    /// The rights end at this time; 0: they do not.
    pub until_ms: u64,
    /// Kept in the list, but without rights for now.
    pub suspended: bool,
}

impl AdminEntry {
    pub fn key(account_id: u64, name: &str) -> String {
        if account_id != 0 {
            format!("account:{account_id}")
        } else {
            format!("name:{}", Core::normalized_name(name))
        }
    }

    pub fn active(&self, now_ms: u64) -> bool {
        !self.suspended && (self.until_ms == 0 || now_ms < self.until_ms)
    }

    pub fn rights_at(&self, now_ms: u64) -> u16 {
        if self.active(now_ms) {
            self.rights
        } else {
            0
        }
    }
}

impl NamePolicy {
    /// A missing file is an empty policy; an unreadable one is an error, so a
    /// ban never disappears without a word.
    pub fn load(path: &Path) -> Result<Self, String> {
        match std::fs::read(path) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .map(|policy: Self| Self { paused: String::new(), ..policy })
                .map_err(|error| format!("{} is not a readable moderation file: {error}", path.display())),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(error) => Err(format!("could not read {}: {error}", path.display())),
        }
    }

    pub fn save(&self, path: &Path) -> Result<(), String> {
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let kept = Self { paused: String::new(), ..self.clone() };
        let text = serde_json::to_vec_pretty(&kept).map_err(|error| error.to_string())?;
        let temp = path.with_extension("json.tmp");
        std::fs::write(&temp, text)
            .and_then(|_| std::fs::rename(&temp, path))
            .map_err(|error| format!("could not write {}: {error}", path.display()))
    }

    /// The entry for a player with this name key and account.
    pub fn admin(&self, name_key: &str, account_id: Option<u64>) -> Option<&AdminEntry> {
        if self.admins.is_empty() {
            return None;
        }
        account_id
            .and_then(|id| self.admins.get(&AdminEntry::key(id, "")))
            .or_else(|| self.admins.get(&format!("name:{name_key}")))
    }

    pub fn allow(&mut self, key: &str) {
        self.lift(key);
        self.allowed.insert(key.to_string());
    }

    /// Bans a player: his name, and his account if he is signed in.
    pub fn ban(&mut self, key: &str, account_id: Option<u64>) {
        self.banned.insert(key.to_string());
        if let Some(account_id) = account_id {
            self.banned_accounts.insert(account_id, key.to_string());
        }
    }

    /// Takes a name off every list: a ban, a block, or the allow list. True when it was on one.
    pub fn lift(&mut self, key: &str) -> bool {
        let accounts = self.banned_accounts.len();
        self.banned_accounts.retain(|_, name| name != key);
        let on_a_list = [&mut self.banned, &mut self.blocked, &mut self.allowed].map(|list| list.remove(key));
        on_a_list.contains(&true) || self.banned_accounts.len() < accounts
    }

    pub fn block(&mut self, key: &str) {
        self.allowed.remove(key);
        self.blocked.insert(key.to_string());
    }
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CompanionChatEntry {
    pub id: u64,
    pub name: String,
    pub text: String,
    /// Unix milliseconds.
    pub at: u64,
    /// True when the line came from a player in the game, false when it came
    /// from the companion web client.
    pub from_game: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PlayerAdminView {
    pub id: u64,
    pub name: String,
    pub position: Vec3,
    pub health: f32,
    pub armor: f32,
    /// `FLAG_*` state bits (dead, in vehicle...), for the damage checks.
    pub flags: u32,
    pub vehicle_id: u64,
    pub seat: u8,
    pub balance: i64,
    /// Has any right in the game.
    pub admin: bool,
    /// `extensions::rights`, and the account behind the player (0: none).
    pub rights: u16,
    pub account_id: u64,
    pub level: u16,
    pub xp: u32,
}

#[derive(Clone, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AntiCheatStats {
    pub rejected_movement: u64,
    pub rejected_vehicle: u64,
    pub rejected_chat: u64,
    pub rejected_rate: u64,
    pub rejected_velocity: u64,
    pub rejected_teleport: u64,
    pub rejected_pitch: u64,
    pub rejected_weapon: u64,
    pub kicked: u64,
    pub xp_awarded: u64,
    /// Refused transforms later accepted as a re-anchor (respawn, teleport,
    /// long hitch). A steadily climbing value for one player is suspicious.
    pub resynced_movement: u64,
    pub resynced_vehicle: u64,
    pub vehicle_claims: u64,
    pub vehicle_enters: u64,
    pub vehicle_enter_rejected: u64,
    pub vehicles_despawned: u64,
}

/// One save of the progression file, taken from the game state.
pub struct ProgressionSave {
    store: Arc<Mutex<ProgressStore>>,
    changes: Vec<(String, ProgressRecord)>,
}

impl ProgressionSave {
    /// Returns the newer records of other zones, for `Core::adopt_progress`.
    pub fn write(self) -> Result<Vec<(String, ProgressRecord)>, String> {
        self.store.lock().save(self.changes)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum JoinError {
    Full,
    Blocked,
    NotAllowlisted,
    InvalidName,
    Banned,
    NameTaken,
    /// The name belongs to a pre-account character row with no owner.
    LegacyNameReserved,
    AuthRequired,
    /// The account plays on another server that shares this database.
    OnAnotherServer,
    /// He is on here already: his last visit has not ended yet, or he plays on another PC.
    StillOn,
    /// The name belongs to an account, and this is not it.
    NameOfAccount,
    /// The owners of the account service have closed this account.
    Suspended,
    /// Nobody new gets in for now, and why (`NamePolicy::paused`).
    Paused(String),
}

impl std::fmt::Display for JoinError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let text = match self {
            Self::Full => "server full",
            Self::Blocked => "join blocked",
            Self::NotAllowlisted => "not allowlisted",
            Self::InvalidName => "invalid name",
            Self::Banned => "banned",
            Self::NameTaken => "name already in use",
            // Keep this under 58 characters: the Eagle Eye kick card truncates
            // the reason field after 58 characters.
            Self::LegacyNameReserved => "old character holds this name; ask an admin to link it",
            Self::AuthRequired => "account token required",
            // The server waits some seconds before the player sees this.
            Self::OnAnotherServer => "still on another server; leave there, then join again",
            // The game asks again by itself at everything that begins with "still on".
            Self::StillOn => "still on this server from before",
            // "sign in" and "banned" are what the game's bridge stops trying at.
            Self::NameOfAccount => "this name belongs to an account; sign in to use it",
            Self::Suspended => "banned: this account is suspended",
            // The game asks again by itself, a little later each time.
            Self::Paused(why) => return write!(f, "{why}; this game keeps trying"),
        };
        f.write_str(text)
    }
}

impl std::error::Error for JoinError {}

/// Stands for the owner of a name that was given up. No account has this number.
const NOBODY: u64 = 0;

/// Somebody came with a name that is not his to have here. He plays all the same, under another one, and hears why.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OtherName {
    /// The name that he came with.
    pub wanted: String,
    /// The name that he has here.
    pub is: String,
    /// He had it before; otherwise it was made up for him just now.
    pub before: bool,
    pub why: WhyNot,
}

/// Why somebody does not have the name here that he came with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WhyNot {
    /// Somebody else has it.
    Taken,
    /// Nobody has it, but not everybody can have it: it is on a list of the server.
    Reserved,
    /// The name that he has here makes him an admin, and he would not be one under another.
    Admin,
}

impl std::fmt::Display for OtherName {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.why {
            WhyNot::Taken => write!(f, "Somebody else has the name {} here", self.wanted)?,
            WhyNot::Reserved => write!(f, "The name {} is reserved here", self.wanted)?,
            WhyNot::Admin => return write!(f, "As {} you are an admin here, so you keep this name.", self.is),
        }
        if self.before {
            write!(f, ". You are still {}.", self.is)
        } else {
            write!(f, ", so you are {}. You can choose another name in the launcher, under Names and account.", self.is)
        }
    }
}

pub struct Core {
    pub server_name: String,
    pub starting_balance: i64,
    players: IdMap<Player>,
    /// How many of `players` have this name key (one, or two for a moment
    /// while a player changes zones). Asking every player instead made a
    /// ramp of thousands of joins quadratic.
    online_names: HashMap<String, u32>,
    guest: Option<Guest>,
    vehicles: IdMap<Vehicle>,
    policy: NamePolicy,
    /// Names the server marks as admins. The client never sets this.
    admin_names: HashSet<String>,
    /// Usernames of `--owners`, in small letters.
    owner_names: HashSet<String>,
    pending_disconnects: Vec<u64>,
    /// Violations in one window that kick a player (0 = detect only).
    ac_strikes: u32,
    ac_window_ms: u64,
    /// Anti-cheat kicks waiting for the server loop, with their reason.
    pending_kicks: Vec<(u64, String)>,
    next_player_id: u32,
    next_vehicle_id: u32,
    /// Origin zone of new ids. Zero keeps the legacy sequential ids.
    zone_id: ZoneId,
    tick: u64,
    world_clock_seconds: f64,
    world_day: u32,
    world_weather: u8,
    world_weather_block: u64,
    /// World seconds for which a weather somebody set still holds.
    world_weather_hold: f64,
    world_held: WorldHold,
    world_revision: u64,
    world_last_ms: u64,
    /// The progression file, behind its own lock: only the thread that saves
    /// waits for the disk.
    progression: Option<Arc<Mutex<ProgressStore>>>,
    progress: HashMap<String, ProgressRecord>,
    /// Names in `progress` that changed since the last save.
    progress_changed: HashSet<String>,
    /// Account-owned characters, preloaded at startup and updated in memory,
    /// also with what other servers save (`merge_characters`).
    characters: HashMap<u64, CharacterRow>,
    /// Accounts that play on another server which shares the database.
    accounts_elsewhere: HashSet<u64>,
    /// Accounts that the owners of the account service have closed (`shard_sync`).
    suspended: HashSet<u64>,
    /// Players on their way out whose values the other server has: not saved.
    unsaved_players: HashSet<u64>,
    /// Players this zone received by live handoff. The cross-zone account sync
    /// must not treat their old source announcement as a competing login.
    handoff_imported: HashSet<u64>,
    /// Pre-account rows. They reserve their names but no account loads them.
    legacy_characters: Vec<CharacterRow>,
    /// Every known character name -> owner. `None` is a legacy, unowned row.
    character_names: HashMap<String, Option<u64>>,
    /// Accounts whose name somebody else wanted. The thread that asks the database looks whether they still have a character
    /// (`shard_sync.rs`): nobody tells a server about an account that was deleted.
    asked_owners: HashSet<u64>,
    /// Writer thread. Enqueue only; the game loop never calls MariaDB.
    character_store: Option<CharacterStore>,
    accounts_enabled: bool,
    stats: AntiCheatStats,
    /// Events produced by the tick (vehicle despawns) for the server loop.
    pending_events: Vec<WorldEvent>,
    /// Where recently removed vehicles stood, so their `VehicleRemoved` goes
    /// to the players around them (`event_scope`). Kept a few seconds.
    removed_vehicles: Vec<(u64, Vec3, u64)>,
    /// Shared chat history for the non-injected companion client.
    companion_chat: VecDeque<CompanionChatEntry>,
    companion_chat_next_id: u64,
    snapshot_hz: u16,
    /// How far and how much one player sees: `--radius`, `--entities`,
    /// `--vehicle-radius` and `--vehicles`. The same on both protocols.
    view: StateLimits,
    vehicle_orphan_ms: u64,
    /// Owners of cars here who left the whole cluster, as the gateway says. A
    /// zone alone cannot tell them from owners who walked across a border.
    owners_gone: HashSet<u64>,
    last_vehicle_sweep_ms: u64,
    /// Shared NPC population (protocol 6).
    npcs: NpcRegistry,
}

impl Core {
    pub fn new(server_name: impl Into<String>, starting_balance: i64) -> Self {
        Self {
            server_name: server_name.into(),
            starting_balance,
            players: IdMap::default(),
            online_names: HashMap::new(),
            guest: None,
            vehicles: IdMap::default(),
            policy: NamePolicy::default(),
            admin_names: HashSet::new(),
            owner_names: HashSet::new(),
            pending_disconnects: Vec::new(),
            ac_strikes: 0,
            ac_window_ms: 60_000,
            pending_kicks: Vec::new(),
            next_player_id: 1,
            next_vehicle_id: 1,
            zone_id: ZoneId(0),
            tick: 0,
            world_clock_seconds: 12.0 * 3600.0,
            world_day: 0,
            world_weather: weather_for_block(0, 12),
            world_weather_block: 12,
            world_weather_hold: 0.0,
            world_held: WorldHold::default(),
            world_revision: 1,
            world_last_ms: 0,
            progression: None,
            progress: HashMap::new(),
            progress_changed: HashSet::new(),
            characters: HashMap::new(),
            accounts_elsewhere: HashSet::new(),
            suspended: HashSet::new(),
            unsaved_players: HashSet::new(),
            handoff_imported: HashSet::new(),
            legacy_characters: Vec::new(),
            character_names: HashMap::new(),
            asked_owners: HashSet::new(),
            character_store: None,
            accounts_enabled: false,
            stats: AntiCheatStats::default(),
            pending_events: Vec::new(),
            removed_vehicles: Vec::new(),
            companion_chat: VecDeque::new(),
            companion_chat_next_id: 1,
            snapshot_hz: 20,
            view: StateLimits {
                player_radius: PLAYER_INTEREST_RADIUS,
                max_players: MAX_SNAPSHOT_PLAYERS,
                vehicle_radius: VEHICLE_INTEREST_RADIUS,
                max_vehicles: MAX_SNAPSHOT_VEHICLES,
            },
            vehicle_orphan_ms: DEFAULT_VEHICLE_ORPHAN_MS,
            owners_gone: HashSet::new(),
            last_vehicle_sweep_ms: 0,
            npcs: NpcRegistry::new(),
        }
    }

    pub fn set_snapshot_hz(&mut self, hz: u16) {
        self.snapshot_hz = hz.max(1);
    }

    /// Set the origin zone used for new player, vehicle and NPC ids. Zone 0
    /// keeps the legacy sequential ids.
    pub fn set_zone_id(&mut self, zone_id: ZoneId) {
        self.zone_id = zone_id;
        self.npcs.set_zone_id(zone_id);
    }

    #[allow(dead_code)]
    pub fn guest(&self) -> Option<Guest> {
        self.guest
    }

    pub fn set_guest(&mut self, guest: Option<Guest>) {
        self.guest = guest;
    }

    pub fn zone_id(&self) -> ZoneId {
        self.zone_id
    }

    /// The first local id this zone gives out. A player or a car keeps the id
    /// of the zone it came from, so a zone that restarts must not begin at 1
    /// again: the old id 1 may be alive in the next zone.
    pub fn start_ids_at(&mut self, local: u32) {
        let local = local.max(1);
        self.next_player_id = local;
        self.next_vehicle_id = local;
        self.npcs.start_ids_at(local);
    }

    fn alloc_player_id(&mut self) -> u64 {
        loop {
            let local = self.next_player_id;
            self.next_player_id = self.next_player_id.wrapping_add(1).max(1);
            let id = zone::entity_id(self.zone_id, local);
            if id != 0 && !self.players.contains_key(&id) {
                return id;
            }
        }
    }

    fn alloc_vehicle_id(&mut self) -> u64 {
        loop {
            let local = self.next_vehicle_id;
            self.next_vehicle_id = self.next_vehicle_id.wrapping_add(1).max(1);
            let id = zone::entity_id(self.zone_id, local);
            if id != 0 && !self.vehicles.contains_key(&id) {
                return id;
            }
        }
    }

    pub fn set_view(&mut self, view: StateLimits) {
        self.view = view;
    }

    pub fn set_vehicle_orphan_ms(&mut self, ms: u64) {
        self.vehicle_orphan_ms = ms;
    }

    pub fn take_events(&mut self) -> Vec<WorldEvent> {
        std::mem::take(&mut self.pending_events)
    }

    fn note_removed_vehicle(&mut self, vehicle_id: u64, position: Vec3, at_ms: u64) {
        self.removed_vehicles
            .retain(|(_, _, at)| at_ms.saturating_sub(*at) < REMOVED_VEHICLE_MEMORY_MS);
        if self.removed_vehicles.len() < MAX_REMEMBERED_REMOVALS {
            self.removed_vehicles.push((vehicle_id, position, at_ms));
        }
    }

    /// Who a world event is for. Vehicle events only matter to the players
    /// who can see the car: the game ignores `VehicleSpawned` (snapshots carry
    /// the car), logs entering and exiting, and needs `VehicleClaimed` only
    /// for its own claims. Sent to every player, each claim on a 30,000-player
    /// server was 60,000+ reliable messages; this sends them to the players
    /// within the vehicle view radius plus `VEHICLE_EVENT_MARGIN` instead.
    pub fn event_scope(&self, event: &WorldEvent) -> EventScope {
        let near = |position: Vec3, also: u64| EventScope::Near {
            position,
            radius: self.view.vehicle_radius.max(50.0) + VEHICLE_EVENT_MARGIN,
            also,
        };
        let vehicle_at = |vehicle_id: u64| -> Option<Vec3> {
            self.vehicles.get(&vehicle_id).map(|vehicle| vehicle.position).or_else(|| {
                self.removed_vehicles
                    .iter()
                    .rev()
                    .find(|(id, _, _)| *id == vehicle_id)
                    .map(|(_, position, _)| *position)
            })
        };
        let player_at = |player_id: u64| self.players.get(&player_id).map(|player| player.position);
        match event {
            WorldEvent::VehicleClaimed { player_id, .. } => EventScope::Player(*player_id),
            WorldEvent::VehicleSpawned { vehicle } => near(vehicle.position, vehicle.owner),
            WorldEvent::VehicleEntered { player_id, vehicle_id, .. }
            | WorldEvent::VehicleExited { player_id, vehicle_id } => {
                match vehicle_at(*vehicle_id).or_else(|| player_at(*player_id)) {
                    Some(position) => near(position, *player_id),
                    None => EventScope::Player(*player_id),
                }
            }
            WorldEvent::VehicleDoor { source, vehicle_id, .. }
            | WorldEvent::VehicleHonk { source, vehicle_id, .. } => {
                match vehicle_at(*vehicle_id).or_else(|| player_at(*source)) {
                    Some(position) => near(position, *source),
                    None => EventScope::Player(*source),
                }
            }
            // A removal nobody can place goes to everyone, as before.
            WorldEvent::VehicleRemoved { vehicle_id } => match vehicle_at(*vehicle_id) {
                Some(position) => near(position, 0),
                None => EventScope::All,
            },
            _ => EventScope::All,
        }
    }

    /// Players within `radius` metres of `position` (horizontal distance).
    pub fn players_near(&self, position: Vec3, radius: f32) -> Vec<u64> {
        let limit = radius * radius;
        let mut near: Vec<(f32, u64)> = self
            .players
            .values()
            .filter_map(|player| {
                let dx = player.position.x - position.x;
                let dy = player.position.y - position.y;
                let d2 = dx * dx + dy * dy;
                (d2 <= limit).then_some((d2, player.profile.id))
            })
            .collect();
        let order = |a: &(f32, u64), b: &(f32, u64)| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1));
        if near.len() > MAX_NEAR_EVENT_PLAYERS {
            near.select_nth_unstable_by(MAX_NEAR_EVENT_PLAYERS, order);
            near.truncate(MAX_NEAR_EVENT_PLAYERS);
        }
        near.sort_unstable_by(order);
        near.into_iter().map(|(_, id)| id).collect()
    }

    pub fn normalized_name(name: &str) -> String {
        name.trim().to_lowercase()
    }

    pub fn clean_chat_text(text: &str) -> Option<String> {
        let text: String = text
            .trim()
            .chars()
            .filter(|character| !character.is_control())
            .take(MAX_CHAT_LEN)
            .collect();
        if text.trim().is_empty() {
            None
        } else {
            Some(text)
        }
    }

    pub fn clean_companion_name(name: &str) -> Option<String> {
        let name: String = name
            .trim()
            .chars()
            .filter(|character| !character.is_control())
            .take(COMPANION_CHAT_NAME_LEN)
            .collect();
        if name.is_empty() {
            None
        } else if ["server", "broadcast"].contains(&name.trim().to_lowercase().as_str()) {
            // The game shows these two as the server's own words.
            Some(format!("{} (web)", name.trim()))
        } else {
            Some(name)
        }
    }

    pub fn clean_name(name: &str) -> Option<String> {
        let name = name.trim();
        if name.is_empty() || name.chars().count() > MAX_NAME_LEN {
            return None;
        }
        if name.chars().any(|c| c.is_control()) {
            return None;
        }
        Some(name.to_string())
    }

    pub fn player_count(&self) -> usize {
        self.players.len()
    }

    pub fn has_player(&self, player_id: u64) -> bool {
        self.players.contains_key(&player_id)
    }

    /// Names only. The companion must never receive positions, health or
    /// account data; it is a public chat client, not an admin tool.
    pub fn companion_players(&self) -> Vec<String> {
        let mut names: Vec<String> = self
            .players
            .values()
            .map(|player| player.profile.name.clone())
            .collect();
        names.sort();
        names
    }

    /// The newest chat id, even when the caller already has every message.
    /// The client uses this to notice a server restart and reset its cursor.
    pub fn companion_chat_latest_id(&self) -> u64 {
        self.companion_chat_next_id.saturating_sub(1)
    }

    /// Messages newer than `after`. A fresh client gets the last 50 lines;
    /// a polling client gets at most 100 so one request cannot grow without
    /// bound. The log itself is capped at 200 entries.
    pub fn companion_chat_since(&self, after: u64) -> Vec<CompanionChatEntry> {
        let mut entries: Vec<CompanionChatEntry> = self
            .companion_chat
            .iter()
            .filter(|entry| entry.id > after)
            .cloned()
            .collect();
        let limit = if after == 0 {
            COMPANION_CHAT_INITIAL
        } else {
            COMPANION_CHAT_BATCH
        };
        if entries.len() > limit {
            entries.drain(..entries.len() - limit);
        }
        entries
    }

    /// Add a companion message to the shared log and queue it for in-game
    /// clients. The caller supplies an already-authenticated display name.
    pub fn companion_chat_post(
        &mut self,
        name: &str,
        text: &str,
    ) -> Option<CompanionChatEntry> {
        let name = Self::clean_companion_name(name)?;
        let text = Self::clean_chat_text(text)?;
        let entry = self.push_companion_chat(&name, &text, false);
        self.pending_events.push(WorldEvent::Chat {
            from: 0,
            name,
            text,
        });
        Some(entry)
    }

    fn push_companion_chat(
        &mut self,
        name: &str,
        text: &str,
        from_game: bool,
    ) -> CompanionChatEntry {
        let entry = CompanionChatEntry {
            id: self.companion_chat_next_id,
            name: name.to_string(),
            text: text.to_string(),
            at: now_ms(),
            from_game,
        };
        self.companion_chat_next_id = self.companion_chat_next_id.wrapping_add(1).max(1);
        self.companion_chat.push_back(entry.clone());
        while self.companion_chat.len() > MAX_COMPANION_CHAT {
            self.companion_chat.pop_front();
        }
        entry
    }

    pub fn vehicle_count(&self) -> usize {
        self.vehicles.len()
    }

    pub fn tick(&mut self) {
        self.tick = self.tick.wrapping_add(1);
        let now = now_ms();
        self.advance_world(now);
        if now.saturating_sub(self.last_vehicle_sweep_ms) >= 1_000 {
            self.last_vehicle_sweep_ms = now;
            self.sweep_vehicles(now);
        }
        self.maintain_npcs_at(None, now);
    }

    /// Spawned players and where they stand, for NPC ownership decisions.
    fn npc_player_positions(&self) -> Vec<(u64, Vec3)> {
        self.players
            .values()
            .filter(|p| p.spawn_confirmed)
            .map(|p| (p.profile.id, p.position))
            .collect()
    }

    /// NPC timeouts and ownership changes; events go to `pending_events`.
    pub fn maintain_npcs_at(&mut self, left: Option<u64>, at_ms: u64) {
        if left.is_none() && !self.npcs.due(at_ms) {
            return;
        }
        let players = self.npc_player_positions();
        if left.is_none() {
            let quiet: Vec<u64> = self
                .players
                .values()
                .filter(|p| p.spawn_confirmed && at_ms.saturating_sub(p.last_update_ms) > NPC_STALL_MS)
                .map(|p| p.profile.id)
                .collect();
            self.npcs.set_silent(quiet, at_ms);
        }
        let events = self.npcs.maintain(&players, left, at_ms);
        for event in &events {
            match event {
                WorldEvent::NpcOwner { ids, owner } => {
                    info!(owner = *owner, count = ids.len(), "npc ownership moved")
                }
                WorldEvent::NpcRemoved { ids, reason } => {
                    debug!(reason = *reason, count = ids.len(), "npcs removed")
                }
                _ => {}
            }
        }
        self.pending_events.extend(events);
    }

    /// An `NpcClaim` batch from `player_id`.
    pub fn npc_claim_at(
        &mut self,
        player_id: u64,
        claims: &[NpcClaim],
        at_ms: u64,
    ) -> Vec<NpcClaimReply> {
        let position = match self.players.get(&player_id) {
            Some(player) if player.spawn_confirmed => player.position,
            _ => {
                return claims
                    .iter()
                    .map(|claim| NpcClaimReply {
                        key: claim.key,
                        id: 0,
                        reason: NPC_REJECT_TOO_FAR,
                    })
                    .collect();
            }
        };
        let replies = self.npcs.claim(player_id, position, claims, at_ms);
        let accepted = replies.iter().filter(|r| r.id != 0).count();
        debug!(
            player = player_id,
            claims = claims.len(),
            accepted,
            "npc claims"
        );
        replies
    }

    /// `player_id` fights, aims at or ran into these NPCs (the
    /// `leonida:npc:engage` script event): they move to that player's game.
    /// The ownership event goes out with the other world events.
    pub fn npc_engage_at(&mut self, player_id: u64, ids: &[u32], at_ms: u64) -> Result<usize, &'static str> {
        let position = match self.players.get(&player_id) {
            Some(player) if player.spawn_confirmed => player.position,
            _ => return Err("not in the world"),
        };
        let (event, refused) = self.npcs.engage(player_id, position, ids, at_ms);
        let moved = match &event {
            Some(WorldEvent::NpcOwner { ids, .. }) => ids.len(),
            _ => 0,
        };
        if moved > 0 || refused > 0 {
            info!(player = player_id, asked = ids.len(), moved, refused, "npc engage");
        }
        if let Some(event) = event {
            self.pending_events.push(event);
        }
        if moved == 0 && refused > 0 {
            return Err("too far, unknown, or another player is fighting it");
        }
        Ok(moved)
    }

    pub fn npc_states_at(&mut self, player_id: u64, batch: &NpcStateBatch, at_ms: u64) -> usize {
        self.npcs.apply_states(player_id, batch, at_ms)
    }

    pub fn npc_gone(&mut self, player_id: u64, ids: &[u32]) -> Option<WorldEvent> {
        self.npcs.gone(player_id, ids)
    }

    pub fn npc_snapshot_for(&self, player_id: u64, at_ms: u64) -> Option<NpcSnapshotBatch> {
        let player = self.players.get(&player_id)?;
        if !player.spawn_confirmed {
            return None;
        }
        Some(self.npcs.snapshot_for(player_id, player.position, at_ms))
    }

    pub fn npc_stats(&self) -> NpcStats {
        self.npcs.stats()
    }

    /// The player whose game runs this one.
    pub fn npc_owner(&self, id: u32) -> Option<u64> {
        self.npcs.get(id).map(|npc| npc.owner)
    }

    pub fn npc_count(&self) -> usize {
        self.npcs.len()
    }

    /// The owners the gateway of a cluster says are gone; see `owners_gone`.
    pub fn set_owners_gone(&mut self, owners_gone: HashSet<u64>) {
        self.owners_gone = owners_gone;
    }

    /// Removes empty claimed vehicles that nobody needs any more: idle for
    /// ten minutes (a wreck for one), or empty after their claimer left. Server/mod vehicles
    /// (owner 0) are permanent.
    pub fn sweep_vehicles(&mut self, at_ms: u64) {
        let orphan_ms = self.vehicle_orphan_ms;
        let doomed: Vec<u64> = self
            .vehicles
            .values()
            .filter(|vehicle| vehicle.owner != 0 && vehicle.is_empty())
            .filter(|vehicle| {
                let idle = at_ms.saturating_sub(vehicle.last_occupied_ms);
                idle >= CLAIMED_IDLE_DESPAWN_MS
                    || (vehicle.is_wrecked() && idle >= WRECK_DESPAWN_MS)
                    || (!self.players.contains_key(&vehicle.owner) && idle >= orphan_ms)
                    || (self.owners_gone.contains(&vehicle.owner) && idle >= DEFAULT_VEHICLE_ORPHAN_MS)
            })
            .map(|vehicle| vehicle.id)
            .collect();
        for vehicle_id in doomed {
            if let Some(vehicle) = self.vehicles.remove(&vehicle_id) {
                self.note_removed_vehicle(vehicle_id, vehicle.position, at_ms);
                self.stats.vehicles_despawned += 1;
                let empty_s = at_ms.saturating_sub(vehicle.last_occupied_ms) / 1_000;
                info!(
                    vehicle = vehicle_id,
                    owner = vehicle.owner,
                    model = format_args!("{:016x}", vehicle.model),
                    empty_s,
                    wrecked = vehicle.is_wrecked(),
                    "vehicle despawned (empty, idle or claimer gone)"
                );
                self.pending_events
                    .push(WorldEvent::VehicleRemoved { vehicle_id });
            }
        }
    }

    /// Damage a player's game reports for a vehicle outside the driver's
    /// stream: the car that burns or blows up after its driver got out. Only
    /// the driver may, or the last one while nobody is at the wheel.
    pub fn set_vehicle_damage_at(
        &mut self,
        player_id: u64,
        vehicle_id: u64,
        flags: u32,
        health: f32,
        at_ms: u64,
    ) -> Result<(), &'static str> {
        let Some(vehicle) = self.vehicles.get_mut(&vehicle_id) else {
            return Err("there is no such vehicle");
        };
        let allowed = vehicle.driver == player_id || (vehicle.driver == 0 && vehicle.last_driver == player_id);
        if !allowed {
            return Err("another player drives or drove it");
        }
        if !health.is_finite() {
            return Err("the health is not a number");
        }
        let was_wrecked = vehicle.is_wrecked();
        vehicle.health = health.clamp(0.0, vehicle_health_cap(vehicle.health));
        vehicle.flags = flags;
        vehicle.last_update_ms = at_ms;
        if vehicle.is_wrecked() && !was_wrecked {
            let at = vehicle.position;
            info!(vehicle = vehicle_id, player = player_id, at = ?(at.x, at.y, at.z), "vehicle wrecked");
        }
        Ok(())
    }

    /// A vehicle that nobody drives and a player's game moves: he pushes it
    /// with his own, or it rolls on after he jumped out. One game at a time
    /// says where it is; another one may when nothing has come for a while.
    pub fn move_empty_vehicle_at(
        &mut self,
        player_id: u64,
        moved: &crate::extensions::EmptyMove,
        at_ms: u64,
    ) -> Result<(), &'static str> {
        let Some(player) = self.players.get(&player_id) else {
            return Err("there is no such player");
        };
        let Some(vehicle) = self.vehicles.get_mut(&moved.vehicle) else {
            return Err("there is no such vehicle");
        };
        if vehicle.driver != 0 {
            return Err("somebody drives it");
        }
        let turn = moved.rotation;
        let length = turn.x * turn.x + turn.y * turn.y + turn.z * turn.z + turn.w * turn.w;
        if !moved.position.is_finite() || !moved.velocity.is_finite() || !(0.8..1.2).contains(&length) {
            return Err("that is no place");
        }
        let reach = if vehicle.last_driver == player_id { EMPTY_REACH_DROVE } else { EMPTY_REACH };
        if player.position.distance_sq(vehicle.position) > reach * reach {
            return Err("the player is too far away from it");
        }
        let since_ms = at_ms.saturating_sub(vehicle.moved_ms);
        if vehicle.mover != 0 && vehicle.mover != player_id && since_ms < EMPTY_HOLD_MS {
            return Err("another player's game moves it");
        }
        let speed_h = moved.velocity.x.hypot(moved.velocity.y);
        if speed_h > MAX_VEHICLE_SPEED || moved.velocity.z.abs() > MAX_VEHICLE_VERTICAL_SPEED {
            return Err("it cannot be that fast");
        }
        if !MoveGuard::within(
            vehicle.position,
            moved.position,
            MoveGuard::window_secs(vehicle.moved_ms, at_ms).min(1.0),
            MAX_VEHICLE_SPEED,
            MAX_VEHICLE_VERTICAL_SPEED,
        ) {
            return Err("it cannot have got there");
        }
        if vehicle.mover != player_id || since_ms > 3_000 {
            info!(vehicle = moved.vehicle, player = player_id, "an empty vehicle is moved");
        }
        vehicle.seq = if stale(moved.seq, vehicle.seq) {
            vehicle.seq.wrapping_add(1)
        } else {
            moved.seq
        };
        vehicle.position = moved.position;
        vehicle.rotation = turn;
        vehicle.velocity = moved.velocity;
        vehicle.mover = player_id;
        vehicle.moved_ms = at_ms;
        vehicle.last_update_ms = at_ms;
        Ok(())
    }

    /// The claimer's own game deleted this vehicle (the freeroam menu gives
    /// one at a time), so it leaves the server at once instead of standing
    /// around for everyone else until it idles out. Only the claimer may, and
    /// not while somebody else sits in it.
    pub fn discard_vehicle_at(
        &mut self,
        player_id: u64,
        vehicle_id: u64,
        at_ms: u64,
    ) -> Result<(), &'static str> {
        let Some(vehicle) = self.vehicles.get(&vehicle_id) else {
            return Err("there is no such vehicle");
        };
        if vehicle.owner != player_id {
            return Err("another player or the server owns it");
        }
        if vehicle.occupants.iter().any(|id| *id != 0 && *id != player_id) {
            return Err("somebody else is in it");
        }
        if vehicle.occupants.contains(&player_id) {
            let seated = self
                .players
                .get(&player_id)
                .is_some_and(|player| player.vehicle_id == vehicle_id);
            if seated {
                if let Some(event) = self.exit_vehicle_at(player_id, at_ms) {
                    self.pending_events.push(event);
                }
            }
        }
        let removed = self.vehicles.remove(&vehicle_id);
        if let Some(vehicle) = &removed {
            self.note_removed_vehicle(vehicle_id, vehicle.position, at_ms);
        }
        let model = removed.map(|vehicle| vehicle.model).unwrap_or(0);
        self.stats.vehicles_despawned += 1;
        info!(
            vehicle = vehicle_id,
            owner = player_id,
            model = format_args!("{model:016x}"),
            "vehicle despawned (its claimer removed it)"
        );
        self.pending_events.push(WorldEvent::VehicleRemoved { vehicle_id });
        Ok(())
    }

    /// Admin menu: take any vehicle off the server, whoever owns it and
    /// whoever is inside. Its occupants are put back on foot first, then
    /// `VehicleRemoved` clears the replica on every client.
    pub fn admin_remove_vehicle(&mut self, vehicle_id: u64, at_ms: u64) -> bool {
        let Some(occupants) = self.vehicles.get(&vehicle_id).map(|vehicle| vehicle.occupants) else {
            return false;
        };
        for player_id in occupants.iter().copied().filter(|player| *player != 0) {
            self.remove_from_vehicle(player_id, vehicle_id, at_ms);
            self.pending_events.push(WorldEvent::VehicleExited { player_id, vehicle_id });
        }
        let Some(vehicle) = self.vehicles.remove(&vehicle_id) else {
            return false;
        };
        self.note_removed_vehicle(vehicle_id, vehicle.position, at_ms);
        self.stats.vehicles_despawned += 1;
        info!(
            vehicle = vehicle_id,
            owner = vehicle.owner,
            model = format_args!("{:016x}", vehicle.model),
            "vehicle removed by an admin"
        );
        self.pending_events.push(WorldEvent::VehicleRemoved { vehicle_id });
        true
    }

    /// Advances the authoritative clock and resolves the weather block. The
    /// separate timestamp form keeps server tests deterministic.
    pub fn advance_world(&mut self, at_ms: u64) {
        if self.world_last_ms == 0 {
            self.world_last_ms = at_ms;
            return;
        }
        let elapsed_ms = at_ms.saturating_sub(self.world_last_ms).min(5_000);
        self.world_last_ms = at_ms;
        if !self.world_held.clock {
            self.world_clock_seconds += elapsed_ms as f64 / 1_000.0 * WORLD_CLOCK_SCALE;
        }
        let day_seconds = 86_400.0;
        while self.world_clock_seconds >= day_seconds {
            self.world_clock_seconds -= day_seconds;
            self.world_day = self.world_day.wrapping_add(1);
        }
        let block = (self.world_clock_seconds as u64) / WEATHER_BLOCK_SECONDS as u64;
        // A weather somebody set holds for one whole in-game hour, whenever in
        // the hour that was. Then the deterministic schedule goes on. (Until
        // 0.10.9 it went at the next full hour, which could be a second later.)
        if self.world_held.weather {
            return;
        }
        let held = self.world_weather_hold > 0.0;
        self.world_weather_hold = (self.world_weather_hold - elapsed_ms as f64 / 1_000.0 * WORLD_CLOCK_SCALE).max(0.0);
        if self.world_weather_hold > 0.0 {
            return;
        }
        if held || block != self.world_weather_block {
            self.world_weather_block = block;
            let weather = weather_for_block(self.world_day, block);
            if weather != self.world_weather {
                self.world_weather = weather;
                self.world_revision = self.world_revision.wrapping_add(1);
            }
        }
    }

    pub fn world_snapshot(&self) -> WorldSnapshot {
        WorldSnapshot {
            clock_seconds: self.world_clock_seconds as u32 % 86_400,
            day: self.world_day,
            weather: self.world_weather,
            revision: self.world_revision,
        }
    }

    /// Follow the world of the cluster: a zone that restarted has a morning of
    /// its own. An older revision, or a clock that is right to the minute,
    /// changes nothing.
    pub fn follow_world(&mut self, world: &WorldSnapshot) {
        if world.revision < self.world_revision {
            return;
        }
        let apart = (f64::from(world.clock_seconds) - self.world_clock_seconds).abs();
        let apart = apart.min((apart - 86_400.0).abs());
        if world.day == self.world_day && world.weather == self.world_weather && apart < 60.0 {
            return;
        }
        self.world_day = world.day;
        self.world_clock_seconds = f64::from(world.clock_seconds % 86_400);
        self.world_weather = world.weather;
        self.world_weather_block = (self.world_clock_seconds as u64) / WEATHER_BLOCK_SECONDS as u64;
        self.world_revision = world.revision;
    }

    /// Server-console control. Setting either value bumps the revision so
    /// every connected client applies it on the next snapshot.
    pub fn set_world_time(&mut self, hour: u32, minute: u32) -> bool {
        if hour > 23 || minute > 59 {
            return false;
        }
        self.world_clock_seconds = (hour * 3600 + minute * 60) as f64;
        self.world_weather_block = (self.world_clock_seconds as u64) / WEATHER_BLOCK_SECONDS as u64;
        if !self.world_held.weather {
            // Dropping an override must restore the schedule for the hour the
            // clock was just moved into, not leave the old override in place.
            self.world_weather_hold = 0.0;
            self.world_weather = weather_for_block(self.world_day, self.world_weather_block);
        }
        self.world_revision = self.world_revision.wrapping_add(1);
        true
    }

    /// An admin takes this player to a place: his game says so within a few
    /// seconds (it loads the streets there first), and that is no strike.
    pub fn expect_at(&mut self, player_id: u64, at: Vec3, at_ms: u64) -> bool {
        match self.players.get_mut(&player_id) {
            Some(player) => {
                player.expected_at = Some((at, at_ms + 30_000));
                true
            }
            None => false,
        }
    }

    /// What an admin holds: a clock that stands, a weather that stays.
    pub fn hold_world(&mut self, hold: WorldHold) {
        if self.world_held.weather && !hold.weather {
            // The schedule goes on with the hour the clock shows.
            self.world_weather_hold = 0.0;
            self.world_weather_block = u64::MAX;
        }
        self.world_held = hold;
    }

    pub fn world_held(&self) -> WorldHold {
        self.world_held
    }

    pub fn set_world_weather(&mut self, weather: u8) -> bool {
        if weather as usize >= WEATHER_NAMES.len() {
            return false;
        }
        self.world_weather_hold = f64::from(WEATHER_BLOCK_SECONDS);
        self.world_weather = weather;
        self.world_weather_block = (self.world_clock_seconds as u64) / WEATHER_BLOCK_SECONDS as u64;
        self.world_revision = self.world_revision.wrapping_add(1);
        true
    }

    pub fn current_tick(&self) -> u64 {
        self.tick
    }

    pub fn stats(&self) -> AntiCheatStats {
        self.stats.clone()
    }

    /// Loads the server-owned progression file. A missing file is a fresh
    /// server; a malformed file is an error instead of silently wiping XP.
    pub fn load_progression(&mut self, path: &Path) -> Result<(), String> {
        let store = ProgressStore::open(path)?;
        self.progress = store.records().clone();
        self.progression = Some(Arc::new(Mutex::new(store)));
        Ok(())
    }

    /// The records to save now: everyone online, and everyone who left since
    /// the last call. Quick; `save_progression_now` does the slow part.
    pub fn progression_changes(&mut self) -> Option<ProgressionSave> {
        let store = self.progression.clone()?;
        let now = now_ms();
        for player in self.players.values() {
            let key = Self::normalized_name(&player.profile.name);
            self.progress.insert(
                key.clone(),
                ProgressRecord {
                    name: player.profile.name.clone(),
                    xp: player.xp,
                    level: player.level,
                    balance: player.profile.balance,
                    last_seen_ms: now,
                    account: player.account_id,
                },
            );
            self.progress_changed.insert(key);
        }
        let changes = std::mem::take(&mut self.progress_changed)
            .into_iter()
            .filter_map(|key| self.progress.get(&key).cloned().map(|record| (key, record)))
            .collect();
        Some(ProgressionSave { store, changes })
    }

    /// Take over newer records that other zones put in the shared file.
    pub fn adopt_progress(&mut self, records: Vec<(String, ProgressRecord)>) {
        for (key, record) in records {
            let newer = self
                .progress
                .get(&key)
                .is_none_or(|known| known.last_seen_ms < record.last_seen_ms);
            if newer {
                self.progress.insert(key, record);
            }
        }
    }

    /// Persists every joined player's XP/balance and the last-known progress
    /// records, and waits for the disk. For a shutdown; the timer uses
    /// `progression_changes` and saves without the state lock.
    pub fn save_progression(&mut self) -> Result<(), String> {
        let Some(save) = self.progression_changes() else {
            return Ok(());
        };
        let newer = save.write()?;
        self.adopt_progress(newer);
        Ok(())
    }

    /// Queue a save for every online character. The 30-second timer calls
    /// this; a leave queues only the leaving player through `leave_inner`.
    pub fn save_characters(&mut self) {
        if self.character_store.is_none() {
            return;
        }
        let saves: Vec<CharacterSave> = self
            .players
            .values()
            .filter_map(|player| self.save_for_player(player))
            .collect();
        for save in saves {
            self.apply_save(save);
        }
    }

    /// Save every online character, then drain the writer before exit.
    pub fn shutdown_character_store(&mut self) {
        self.save_characters();
        self.character_store = None;
    }

    fn remember_progress(&mut self, player: &Player) {
        self.progress_changed
            .insert(Self::normalized_name(&player.profile.name));
        self.progress.insert(
            Self::normalized_name(&player.profile.name),
            ProgressRecord {
                name: player.profile.name.clone(),
                xp: player.xp,
                level: player.level,
                balance: player.profile.balance,
                last_seen_ms: now_ms(),
                account: player.account_id,
            },
        );
    }

    /// Whether this account may play here at all.
    fn check_account(&self, account_id: u64) -> Result<(), JoinError> {
        if self.suspended.contains(&account_id) {
            return Err(JoinError::Suspended);
        }
        if self.policy.banned_accounts.contains_key(&account_id) {
            return Err(JoinError::Banned);
        }
        Ok(())
    }

    /// The accounts that are closed now. Whoever plays with one of them has to go. Returns how many that were.
    pub fn set_suspended(&mut self, accounts: HashSet<u64>) -> usize {
        let new: Vec<u64> = self
            .players
            .iter()
            .filter(|(_, player)| player.account_id.is_some_and(|id| accounts.contains(&id) && !self.suspended.contains(&id)))
            .map(|(id, _)| *id)
            .collect();
        self.suspended = accounts;
        new.into_iter().filter(|id| self.kick_with_reason(*id, "banned: this account is suspended")).count()
    }

    /// Whether nobody at all may play under this name.
    fn check_name(&self, key: &str) -> Result<(), JoinError> {
        if self.policy.banned.contains(key) {
            return Err(JoinError::Banned);
        }
        if self.policy.blocked.contains(key) {
            return Err(JoinError::Blocked);
        }
        Ok(())
    }

    fn check_name_policy(&self, key: &str, account_id: Option<u64>) -> Result<(), JoinError> {
        self.check_name(key)?;
        if self.policy.allowlist_only && !self.policy.allowed.contains(key) {
            return Err(JoinError::NotAllowlisted);
        }
        if !self.policy.paused.is_empty() && self.rights_for(key, account_id) == 0 {
            return Err(JoinError::Paused(self.policy.paused.clone()));
        }
        Ok(())
    }

    #[cfg(test)]
    pub fn join(&mut self, name: &str) -> Result<(u64, PlayerProfile), JoinError> {
        self.join_account(name, None)
    }

    /// Join with an account already verified by the in-memory session cache.
    /// Characters and name ownership are in memory, so this does no database
    /// work and cannot stall on MariaDB. Without accounts the server keeps the
    /// name-based behaviour for local tests.
    #[cfg(test)]
    pub fn join_account(
        &mut self,
        hello_name: &str,
        account: Option<&Identity>,
    ) -> Result<(u64, PlayerProfile), JoinError> {
        self.join_as(hello_name, account, false).map(|(id, profile, _)| (id, profile))
    }

    /// The same, and what became of the name. `taken`: the gateway knows somebody who plays under this name in another zone.
    ///
    /// Whoever is signed in gets in, whatever he is called. Until 0.6.0 a server with a database turned a new player away whose
    /// name somebody else had ("name already in use"), and a player who had a character already kept its first name for good,
    /// whichever name he chose in the launcher.
    pub fn join_as(
        &mut self,
        hello_name: &str,
        account: Option<&Identity>,
        taken: bool,
    ) -> Result<(u64, PlayerProfile, Option<OtherName>), JoinError> {
        if self.players.len() >= MAX_PLAYERS {
            return Err(JoinError::Full);
        }
        let Some(requested) = Self::clean_name(hello_name) else {
            return Err(JoinError::InvalidName);
        };
        if let Some(identity) = account {
            self.check_account(identity.account_id)?;
        } else if taken {
            return Err(JoinError::NameTaken);
        }
        let mut resolved_name = requested.clone();
        let mut other_name = None;
        let mut character: Option<CharacterRow> = None;
        if self.accounts_enabled {
            let Some(identity) = account else {
                return Err(JoinError::AuthRequired);
            };
            if self.accounts_elsewhere.contains(&identity.account_id) {
                return Err(JoinError::OnAnotherServer);
            }
            let row = match self.characters.get(&identity.account_id).cloned() {
                Some(mut row) => {
                    debug!(
                        "account {} ({}) loads {}",
                        identity.username, identity.display_name, row.name
                    );
                    other_name = self.name_character(&mut row, &requested, identity, taken)?;
                    row
                }
                None => {
                    let key = Self::normalized_name(&requested);
                    // Check policy before the first-character insert, or a
                    // banned name would create an owned row that can never
                    // join.
                    self.check_name_policy(&key, Some(identity.account_id))?;
                    // An unowned legacy row is a linking problem, not somebody
                    // else's name: an admin can give it to its player.
                    if self.character_names.get(&key) == Some(&None) {
                        return Err(JoinError::LegacyNameReserved);
                    }
                    if !self.may_have_name(&key, identity, taken) {
                        self.asked_owners.extend(self.character_names.get(&key).copied().flatten());
                        resolved_name = self.another_name(&requested, identity).ok_or(JoinError::NameTaken)?;
                        let why = self.why_not(&key, taken);
                        other_name = Some(OtherName { wanted: requested, is: resolved_name.clone(), before: false, why });
                    }
                    let key = Self::normalized_name(&resolved_name);
                    let saved = self.progress_of(&key, identity.account_id).cloned();
                    let xp = saved.as_ref().map(|record| record.xp).unwrap_or(0);
                    let balance = saved
                        .as_ref()
                        .map(|record| record.balance)
                        .unwrap_or(self.starting_balance);
                    let last_seen_ms = saved
                        .as_ref()
                        .map(|record| record.last_seen_ms)
                        .unwrap_or(0);
                    let row = CharacterRow {
                        id: 0,
                        account_id: Some(identity.account_id),
                        name: resolved_name.clone(),
                        xp,
                        level: level_for_xp(xp),
                        balance,
                        character_hash: 0,
                        model: 0,
                        position: Vec3::new(0.0, 0.0, 0.0),
                        health: 100.0,
                        armor: 0.0,
                        // As it goes to the database: see `merge_characters`.
                        last_seen_ms: last_seen_ms.max(1),
                    };
                    self.characters.insert(identity.account_id, row.clone());
                    self.character_names.insert(key, Some(identity.account_id));
                    // The writer upserts, so this is also the first insert.
                    self.enqueue_save(&row, true);
                    row
                }
            };
            resolved_name = row.name.clone();
            character = Some(row);
        } else if let Some(identity) = account {
            let key = Self::normalized_name(&requested);
            let theirs = self
                .progress
                .get(&key)
                .is_some_and(|record| record.account.is_some_and(|owner| owner != identity.account_id && owner != NOBODY));
            // Somebody plays under it now. Is it himself, from another place, he has to leave there first.
            let mine = self.progress_of(&key, identity.account_id).is_some_and(|record| record.account.is_some());
            if theirs || (!mine && (taken || self.online_names.contains_key(&key))) {
                self.check_name_policy(&key, Some(identity.account_id))?;
                resolved_name = self.another_name(&requested, identity).ok_or(JoinError::NameTaken)?;
                other_name = Some(OtherName { wanted: requested, is: resolved_name.clone(), before: false, why: WhyNot::Taken });
            } else if taken {
                // It is his, so it is he who plays under it.
                return Err(JoinError::StillOn);
            }
        }
        let Some(name) = Self::clean_name(&resolved_name) else {
            return Err(JoinError::InvalidName);
        };
        let key = Self::normalized_name(&name);
        self.check_name_policy(&key, account.map(|identity| identity.account_id))?;
        if self.online_names.contains_key(&key) {
            let himself = account.is_some_and(|identity| {
                self.players.values().any(|player| player.name_key == key && player.account_id == Some(identity.account_id))
            });
            return Err(if himself { JoinError::StillOn } else { JoinError::NameTaken });
        }
        let saved = self.progress.get(&key).cloned();
        if !self.accounts_enabled {
            // Without a database a name and its progress belong to the first account that plays with it.
            let owner = saved.as_ref().and_then(|record| record.account).filter(|owner| *owner != NOBODY);
            if owner.is_some() && owner != account.map(|identity| identity.account_id) {
                return Err(JoinError::NameOfAccount);
            }
        }

        let id = self.alloc_player_id();
        let mut xp = saved.as_ref().map(|record| record.xp).unwrap_or(0);
        let mut balance = saved
            .as_ref()
            .map(|record| record.balance)
            .unwrap_or(self.starting_balance);
        let mut level = level_for_xp(xp);
        let mut character_hash = 0;
        let mut model = 0;
        let mut position = Vec3::new(0.0, 0.0, 0.0);
        let mut health = 100.0;
        let mut armor = 0.0;
        if let Some(row) = character {
            xp = row.xp;
            level = level_for_xp(xp);
            balance = row.balance;
            character_hash = row.character_hash;
            model = row.model;
            position = row.position;
            health = row.health.clamp(1.0, 100.0);
            armor = row.armor.clamp(0.0, 100.0);
            debug!("character {name} loaded for account");
        }
        let owner_account = account.map(|identity| identity.account_id);
        let profile = PlayerProfile {
            id,
            name,
            admin: self.rights_for(&key, owner_account) & rights::TOOLS != 0,
            balance,
            level,
            xp,
            character_hash,
            model,
        };
        self.put_player(
            id,
            Player {
                profile: profile.clone(),
                name_key: key,
                shown_name: std::sync::OnceLock::new(),
                account_id: owner_account,
                position,
                velocity: Vec3::new(0.0, 0.0, 0.0),
                yaw: 0.0,
                pitch: 0.0,
                health,
                armor,
                weapon: 0,
                flags: 1,
                vehicle_id: 0,
                seat: 0,
                seq: 0,
                character_hash,
                model,
                level,
                xp,
                spawn_confirmed: false,
                last_update_ms: 0,
                last_chat_ms: 0,
                chat_in_window: 0,
                metres_since_xp: 0.0,
                guard: MoveGuard::default(),
                ac_window_start_ms: 0,
                teleport_window_start_ms: 0,
                expected_at: None,
                teleports: 0,
                spawned_ms: 0,
                ac_violations: 0,
                input_window_start_ms: 0,
                input_count: 0,
            },
        );
        Ok((id, profile, other_name))
    }

    /// What is known under this name, unless it is another account's.
    fn progress_of(&self, key: &str, account_id: u64) -> Option<&ProgressRecord> {
        self.progress.get(key).filter(|record| record.account.is_none_or(|owner| owner == account_id))
    }

    /// Whether this account can have this name here. Somebody else's name is his, also while he is away. A name of `--admins` that
    /// nobody has yet is not for everybody, because whoever has it is an admin: only the owners of the server can take it, or, on a
    /// server that names none, the account with this username.
    fn may_have_name(&self, key: &str, identity: &Identity, taken: bool) -> bool {
        if taken || self.online_names.contains_key(key) {
            return false;
        }
        if self.accounts_enabled {
            match self.character_names.get(key) {
                Some(owner) => *owner == Some(identity.account_id),
                None if self.admin_names.contains(key) => {
                    let username = identity.username.to_lowercase();
                    if self.owner_names.is_empty() { username == key } else { self.owner_names.contains(&username) }
                }
                None => true,
            }
        } else {
            // Also not one that somebody has played with who was not signed in: his money hangs on it.
            self.progress.get(key).is_none_or(|record| record.account == Some(identity.account_id) || record.account == Some(NOBODY))
        }
    }

    /// Somebody else is Ghost: the first of Ghost2, Ghost3 and so on that this account can have.
    fn another_name(&self, wanted: &str, identity: &Identity) -> Option<String> {
        let between = if wanted.ends_with(|last: char| last.is_ascii_digit()) { "_" } else { "" };
        (2..=99).find_map(|number| {
            let end = format!("{between}{number}");
            let begin: String = wanted.chars().take(MAX_NAME_LEN - end.len()).collect();
            let name = format!("{}{end}", begin.trim_end());
            let key = Self::normalized_name(&name);
            let free = self.may_have_name(&key, identity, false) && self.check_name_policy(&key, Some(identity.account_id)).is_ok();
            free.then_some(name)
        })
    }

    /// Somebody who has a character here comes with a name: it gets this name, if he can have it. Otherwise he keeps the one that it has.
    fn name_character(
        &mut self,
        row: &mut CharacterRow,
        wanted: &str,
        identity: &Identity,
        taken: bool,
    ) -> Result<Option<OtherName>, JoinError> {
        let (key, own) = (Self::normalized_name(wanted), Self::normalized_name(&row.name));
        // A new name does not take anybody past a ban or a block that goes by his old one.
        self.check_name(&own)?;
        // Two servers can give one name away in the same moment. The database keeps it for the first one.
        let lost = self.character_names.get(&own).is_some_and(|owner| *owner != Some(identity.account_id));
        if row.name == wanted && !lost {
            return Ok(None);
        }
        if !lost && key != own && self.admin_by_name(&own, identity.account_id) {
            return Ok(Some(OtherName { wanted: wanted.to_string(), is: row.name.clone(), before: true, why: WhyNot::Admin }));
        }
        let can = if key == own {
            !lost
        } else {
            self.may_have_name(&key, identity, taken) && self.check_name_policy(&key, Some(identity.account_id)).is_ok()
        };
        if can {
            self.rename_character(row, wanted.to_string());
            return Ok(None);
        }
        self.asked_owners.extend(self.character_names.get(&key).copied().flatten().filter(|owner| *owner != identity.account_id));
        if lost {
            let name = self.another_name(&row.name, identity).ok_or(JoinError::NameTaken)?;
            self.rename_character(row, name.clone());
            return Ok(Some(OtherName { wanted: wanted.to_string(), is: name, before: false, why: WhyNot::Taken }));
        }
        Ok(Some(OtherName { wanted: wanted.to_string(), is: row.name.clone(), before: true, why: self.why_not(&key, taken) }))
    }

    /// Why a name is not to be had: a character has it, somebody plays under it, or it is on a list.
    fn why_not(&self, key: &str, taken: bool) -> WhyNot {
        if taken || self.online_names.contains_key(key) || self.character_names.contains_key(key) {
            WhyNot::Taken
        } else {
            WhyNot::Reserved
        }
    }

    /// Whether somebody is an admin because of his name, and not because of his account.
    fn admin_by_name(&self, key: &str, account_id: u64) -> bool {
        !self.policy.admins.contains_key(&AdminEntry::key(account_id, ""))
            && (self.admin_names.contains(key) || self.policy.admins.contains_key(&format!("name:{key}")))
    }

    fn rename_character(&mut self, row: &mut CharacterRow, name: String) {
        let account = row.account_id;
        let (old, key) = (Self::normalized_name(&row.name), Self::normalized_name(&name));
        info!("the character of account {} is called {name} now, not {}", account.unwrap_or(0), row.name);
        if old != key {
            if self.character_names.get(&old).is_some_and(|owner| *owner == account) {
                self.character_names.remove(&old);
            }
            self.nobodys_progress(&old, account);
        }
        self.character_names.insert(key, account);
        row.name = name;
        // The other servers take over what is newer than what they know.
        row.last_seen_ms = now_ms().max(row.last_seen_ms + 1);
        if let Some(account) = account {
            self.characters.insert(account, row.clone());
        }
        self.enqueue_save(row, true);
    }

    /// Money and experience of a character go with its account, not with the name that it has given up: whoever takes that name begins anew.
    fn nobodys_progress(&mut self, key: &str, was: Option<u64>) {
        let Some(record) = self.progress.get_mut(key) else {
            return;
        };
        if record.account.is_some() && record.account != was {
            return;
        }
        *record = ProgressRecord {
            name: record.name.clone(),
            xp: 0,
            level: level_for_xp(0),
            balance: self.starting_balance,
            last_seen_ms: now_ms().max(record.last_seen_ms + 1),
            account: Some(NOBODY),
        };
        self.progress_changed.insert(key.to_string());
    }

    /// The accounts whose name somebody else wanted since the last call.
    pub fn take_asked_owners(&mut self) -> Vec<u64> {
        std::mem::take(&mut self.asked_owners).into_iter().collect()
    }

    /// What the database says about these accounts now. One without a character there was deleted, and its name is free. Returns how
    /// many names that are.
    pub fn owners_looked_up(&mut self, asked: &[u64], rows: Vec<CharacterRow>) -> usize {
        let there: HashSet<u64> = rows.iter().filter_map(|row| row.account_id).collect();
        self.take_over(rows);
        let here = self.accounts_here();
        let mut free = 0;
        // Somebody who plays here is in the database a moment later.
        for account in asked.iter().filter(|account| !there.contains(account) && !here.contains_key(account)) {
            let Some(row) = self.characters.remove(account) else {
                continue;
            };
            let key = Self::normalized_name(&row.name);
            if self.character_names.get(&key) == Some(&Some(*account)) {
                self.character_names.remove(&key);
                self.nobodys_progress(&key, Some(*account));
                info!("the account of {} is gone: the name is free", row.name);
                free += 1;
            }
        }
        free
    }

    /// The names that did not get into the database: two servers gave one away in the same moment.
    pub fn take_lost_names(&mut self) -> Vec<u64> {
        self.character_store.as_ref().map(|store| store.take_lost_names()).unwrap_or_default()
    }

    /// These accounts have another name in the database than here, or none. Whoever plays goes on under the one that everybody sees
    /// until he leaves; his character gets a name that nobody else has, so that it is saved.
    pub fn names_lost(&mut self, accounts: &[u64], rows: Vec<CharacterRow>) {
        let stored: HashMap<u64, String> = rows.into_iter().filter_map(|row| Some((row.account_id?, row.name))).collect();
        for account in accounts {
            let Some(mut row) = self.characters.get(account).cloned() else {
                continue;
            };
            let key = Self::normalized_name(&row.name);
            if self.character_names.get(&key) == Some(&Some(*account)) {
                // Whose it is comes with the next look at the characters.
                self.character_names.insert(key, Some(NOBODY));
            }
            let identity = Identity { account_id: *account, username: String::new(), display_name: String::new() };
            let name = match stored.get(account) {
                Some(name) => name.clone(),
                None => match self.another_name(&row.name, &identity) {
                    Some(name) => name,
                    None => continue,
                },
            };
            warn!("somebody else has the name {} in the database: the character of account {account} is {name}", row.name);
            self.character_names.insert(Self::normalized_name(&name), Some(*account));
            row.name = name;
            self.characters.insert(*account, row.clone());
            self.enqueue_save(&row, !stored.contains_key(account));
        }
    }

    /// Names of `--admins` that nobody has here: whoever comes first with one of them is an admin, on a server without a database.
    pub fn admin_names_of_nobody(&self) -> Vec<String> {
        self.admin_name_list()
            .into_iter()
            .filter(|key| {
                if self.accounts_enabled {
                    !self.character_names.contains_key(key)
                } else {
                    self.progress.get(key).is_none_or(|record| record.account.is_none_or(|owner| owner == NOBODY))
                }
            })
            .collect()
    }

    /// The only way into `players`: keeps `online_names` right.
    fn put_player(&mut self, id: u64, player: Player) -> Option<Player> {
        *self.online_names.entry(player.name_key.clone()).or_default() += 1;
        let old = self.players.insert(id, player);
        if let Some(old) = &old {
            self.forget_online_name(&old.name_key);
        }
        old
    }

    /// The only way out of `players`.
    fn take_player(&mut self, id: u64) -> Option<Player> {
        let player = self.players.remove(&id)?;
        self.forget_online_name(&player.name_key);
        Some(player)
    }

    fn forget_online_name(&mut self, key: &str) {
        if let Some(count) = self.online_names.get_mut(key) {
            *count -= 1;
            if *count == 0 {
                self.online_names.remove(key);
            }
        }
    }

    pub fn leave(&mut self, player_id: u64) {
        self.leave_many(&[player_id]);
    }

    /// Several players leave together. What each of them costs does not depend
    /// on how many are here: on 24 December 2026 every one took a look at all
    /// 15,000 of a zone (2.5 ms), and when the players of a server that had
    /// been out of breath for a moment came back all at once, the zones did
    /// nothing else for minutes.
    pub fn leave_many(&mut self, players: &[u64]) {
        let left: HashSet<u64> = players.iter().copied().filter(|id| self.players.contains_key(id)).collect();
        for player_id in players {
            self.leave_inner(*player_id);
        }
        // Their NPCs go to whoever is nearest now.
        if !left.is_empty() && self.npcs.forget(&left) {
            self.maintain_npcs_at(Some(0), now_ms());
        }
    }

    fn leave_inner(&mut self, player_id: u64) {
        self.handoff_imported.remove(&player_id);
        if let Some(player) = self.take_player(player_id) {
            if !self.unsaved_players.contains(&player_id) {
                self.persist_character(&player);
                self.remember_progress(&player);
            }
            self.unsaved_players.remove(&player_id);
            if player.vehicle_id != 0 {
                // The player is already out of the map; clear the seat only.
                let now = now_ms();
                if let Some(vehicle) = self.vehicles.get_mut(&player.vehicle_id) {
                    for seat in 0..MAX_VEHICLE_SEATS {
                        if vehicle.occupants[seat] == player_id {
                            vehicle.occupants[seat] = 0;
                        }
                    }
                    if vehicle.driver == player_id {
                        vehicle.driver = 0;
                        vehicle.last_input_doors = 0;
                        vehicle.velocity = Vec3::new(0.0, 0.0, 0.0);
                        // Nobody is left to hold the horn.
                        vehicle.honk = false;
                    }
                    vehicle.last_occupied_ms = now;
                }
            }
        }
    }

    pub fn welcome(&self, player_id: u64) -> Option<ServerMessage> {
        let player = self.players.get(&player_id)?;
        Some(ServerMessage::Welcome {
            player_id,
            tick_hz: 30,
            snapshot_hz: self.snapshot_hz,
            server_name: self.server_name.clone(),
            admin: self.rights_for(&player.name_key, player.account_id) & rights::TOOLS != 0,
            // The welcome is not a roster: snapshots carry the players each
            // client needs. Cap the list so a 2048-player join stays small.
            peers: self
                .players
                .values()
                .filter(|p| p.profile.id != player_id)
                .take(MAX_WELCOME_PEERS)
                .map(|p| p.profile.clone())
                .collect(),
            vehicles: self
                .vehicles
                .values()
                .take(MAX_WELCOME_VEHICLES)
                .map(Vehicle::snapshot)
                .collect(),
            world: self.world_snapshot(),
        })
    }

    /// Everyone on the server, by id: what `leonida:population` tells the games
    /// (snapshots carry only the players within each one's view radius).
    pub fn roster(&self) -> Vec<(u64, String)> {
        let mut all: Vec<(u64, String)> = self
            .players
            .values()
            .map(|p| (p.profile.id, p.profile.name.clone()))
            .collect();
        all.sort_unstable_by_key(|(id, _)| *id);
        all
    }

    /// Server-side proximity filter for voice. The source must be in the
    /// world; every other player within the range receives the packet.
    pub fn voice_targets(&self, source: u64, range_metres: f32) -> Vec<u64> {
        let Some(source_player) = self.players.get(&source) else {
            return Vec::new();
        };
        let range = if range_metres.is_finite() {
            range_metres.clamp(0.0, 500.0)
        } else {
            crate::protocol::DEFAULT_VOICE_RANGE_METRES
        };
        if range <= 0.0 {
            return Vec::new();
        }
        let limit = range * range;
        self.players
            .values()
            .filter(|player| {
                player.profile.id != source
                    && player.position.distance_sq(source_player.position) <= limit
            })
            .map(|player| player.profile.id)
            .collect()
    }

    pub fn apply_player_input(&mut self, player_id: u64, input: PlayerInput) -> bool {
        self.apply_player_input_at(player_id, input, now_ms())
    }

    /// Deterministic form used by the tests and the server loop. Movement is
    /// validated against elapsed time so one packet cannot cross the map, but
    /// a refused track that stays self-consistent re-anchors the player (see
    /// `MoveGuard`) instead of freezing them at a stale point.
    pub fn apply_player_input_at(
        &mut self,
        player_id: u64,
        input: PlayerInput,
        at_ms: u64,
    ) -> bool {
        let Some(player) = self.players.get_mut(&player_id) else {
            return false;
        };
        if stale(input.seq, player.seq) {
            return false;
        }
        if input.pitch.abs() > 90.0 {
            self.stats.rejected_pitch += 1;
            player.seq = input.seq;
            let kick = ac_strike(
                player,
                at_ms,
                self.ac_strikes,
                self.ac_window_ms,
                "pitch outside -90..90",
            );
            if let Some(reason) = kick {
                self.queue_ac_kick(player_id, reason);
            }
            return false;
        }
        if input.weapon > MAX_WEAPON_ID {
            self.stats.rejected_weapon += 1;
            player.seq = input.seq;
            let kick = ac_strike(
                player,
                at_ms,
                self.ac_strikes,
                self.ac_window_ms,
                "weapon id out of range",
            );
            if let Some(reason) = kick {
                self.queue_ac_kick(player_id, reason);
            }
            return false;
        }
        if window_over(at_ms, player.input_window_start_ms, 1_000) {
            player.input_window_start_ms = at_ms;
            player.input_count = 0;
        }
        player.input_count = player.input_count.saturating_add(1);
        if player.input_count > MAX_INPUTS_PER_SECOND {
            self.stats.rejected_rate += 1;
            player.seq = input.seq;
            let kick = ac_strike(
                player,
                at_ms,
                self.ac_strikes,
                self.ac_window_ms,
                "too many movement packets",
            );
            if let Some(reason) = kick {
                self.queue_ac_kick(player_id, reason);
            }
            return false;
        }
        if !input.position.is_finite()
            || !input.velocity.is_finite()
            || !input.yaw.is_finite()
            || !input.pitch.is_finite()
            || !input.health.is_finite()
            || !input.armor.is_finite()
        {
            return false;
        }
        let first_packet = player.last_update_ms == 0;
        let landing_placeholder = is_landing_placeholder(player.position);
        let world_spawn = !player.spawn_confirmed
            && landing_placeholder
            && !is_landing_placeholder(input.position);
        // Only the server's validated enter event may unlock vehicle pace.
        // `input.flags`/`input.vehicle_id` are client-authored and cannot be
        // trusted to choose the movement envelope.
        let in_vehicle = player.vehicle_id != 0;
        let (horizontal, vertical) = if in_vehicle {
            (MAX_VEHICLE_SPEED, MAX_VEHICLE_VERTICAL_SPEED)
        } else {
            (MAX_FOOT_SPEED, MAX_FOOT_VERTICAL_SPEED)
        };
        let mut late_kick: Option<&'static str> = None;
        if first_packet || world_spawn {
            player.spawned_ms = at_ms;
            player.guard.accept(at_ms);
        } else if player.profile.admin {
            // The F4 menu's tools fly and teleport. Held back like anybody
            // else, an admin stood still for the others after every teleport,
            // and was kicked after a few (until 0.5.0).
            player.guard.accept(at_ms);
        } else if player
            .expected_at
            .is_some_and(|(to, until)| at_ms < until && to.distance_sq(input.position) < 60.0 * 60.0)
        {
            player.expected_at = None;
            player.guard.accept(at_ms);
        } else {
            let from = player.position;
            match player
                .guard
                .check(from, input.position, at_ms, horizontal, vertical)
            {
                MoveVerdict::Accepted => {}
                MoveVerdict::Resynced => {
                    self.stats.resynced_movement += 1;
                    let jump = from.distance_sq(input.position).sqrt();
                    if jump >= TELEPORT_STRIKE_DISTANCE {
                        self.stats.rejected_teleport += 1;
                        if at_ms.saturating_sub(player.spawned_ms) >= SPAWN_WARP_GRACE_MS {
                            late_kick = teleport_strike(
                                player,
                                at_ms,
                                self.ac_strikes,
                                self.ac_window_ms,
                            );
                        }
                    }
                    info!(
                        player = player_id,
                        name = %player.profile.name,
                        in_vehicle,
                        from = ?(from.x, from.y, from.z),
                        to = ?(input.position.x, input.position.y, input.position.z),
                        distance = jump,
                        "movement re-anchored after a sustained consistent track"
                    );
                }
                MoveVerdict::Rejected => {
                    self.stats.rejected_movement += 1;
                    if player.guard.streak == 1 {
                        debug!(
                            player = player_id,
                            in_vehicle,
                            distance = from.distance_sq(input.position).sqrt(),
                            "movement outside the envelope; holding until it is consistent"
                        );
                    }
                    // Keep the sequence so stale packets are still refused,
                    // but do not move the authoritative position.
                    player.seq = input.seq;
                    return false;
                }
            }
        }
        if !is_landing_placeholder(input.position) {
            player.spawn_confirmed = true;
        }
        let distance = player.position.distance_sq(input.position).sqrt();
        player.seq = input.seq;
        player.position = input.position;
        // The relayed velocity is client data too: clamp it to the movement
        // envelope so a forged value cannot fling remote bodies or the camera.
        let speed_h = input.velocity.x.hypot(input.velocity.y);
        let speed_v = input.velocity.z.abs();
        let velocity = if speed_h > horizontal || speed_v > vertical {
            let scale = if speed_h > horizontal {
                horizontal / speed_h
            } else {
                1.0
            };
            Vec3::new(
                input.velocity.x * scale,
                input.velocity.y * scale,
                input.velocity.z.clamp(-vertical, vertical),
            )
        } else {
            input.velocity
        };
        // Whoever a fast car or an explosion throws through the air is faster than anybody can run, for several
        // packets in a row. Everybody else gets the clamped velocity, so it is no strike against him.
        let thrown = input.flags & (FLAG_RAGDOLL | FLAG_DEAD | FLAG_FALLING) != 0;
        let kick = if !thrown
            && (speed_h > horizontal * VELOCITY_VIOLATION_SCALE + 5.0
                || speed_v > vertical * VELOCITY_VIOLATION_SCALE + 5.0)
        {
            self.stats.rejected_velocity += 1;
            ac_strike(
                player,
                at_ms,
                self.ac_strikes,
                self.ac_window_ms,
                "velocity outside the envelope",
            )
        } else {
            None
        };
        player.velocity = velocity;
        player.yaw = input.yaw;
        player.pitch = input.pitch;
        // Health and armour can fall freely, but a packet cannot restore a
        // large pool. A respawn is allowed when the previous value was zero.
        let health_cap = if player.health <= 0.0 {
            100.0
        } else {
            player.health + 50.0
        };
        let armor_cap = if player.armor <= 0.0 {
            100.0
        } else {
            player.armor + 50.0
        };
        player.health = input.health.clamp(0.0, health_cap.min(100.0));
        player.armor = input.armor.clamp(0.0, armor_cap.min(100.0));
        player.weapon = input.weapon;
        // Vehicle membership is server-owned: keep the in-vehicle bit in step
        // with the validated seat no matter what the client reported, while
        // relaying its gait/enter/exit bits for the remote animation.
        player.flags = if player.vehicle_id != 0 {
            (input.flags | FLAG_IN_VEHICLE) & !FLAG_ON_FOOT
        } else {
            input.flags & !FLAG_IN_VEHICLE
        };
        player.character_hash = input.character_hash;
        if input.model != 0 {
            player.model = input.model;
        }
        player.profile.character_hash = player.character_hash;
        player.profile.model = player.model;
        player.last_update_ms = at_ms;
        if distance.is_finite() && distance > 0.01 && distance < 50.0 {
            player.metres_since_xp += distance;
            let whole = (player.metres_since_xp * XP_PER_METRE).floor() as u32;
            if whole > 0 {
                let gain = whole.min(MAX_XP_PER_PACKET);
                player.metres_since_xp -= gain as f32 / XP_PER_METRE;
                player.xp = player.xp.saturating_add(gain);
                player.level = level_for_xp(player.xp);
                player.profile.xp = player.xp;
                player.profile.level = player.level;
                self.stats.xp_awarded += gain as u64;
            }
        }
        if let Some(reason) = kick.or(late_kick) {
            self.queue_ac_kick(player_id, reason);
        }
        true
    }

    pub fn apply_vehicle_input(&mut self, player_id: u64, input: VehicleInput) -> bool {
        self.apply_vehicle_input_at(player_id, input, now_ms())
    }

    pub fn apply_vehicle_input_at(
        &mut self,
        player_id: u64,
        input: VehicleInput,
        at_ms: u64,
    ) -> bool {
        let Some(vehicle) = self.vehicles.get_mut(&input.vehicle_id) else {
            return false;
        };
        if vehicle.driver != player_id || stale(input.seq, vehicle.seq) {
            return false;
        }
        if !input.position.is_finite()
            || !input.velocity.is_finite()
            || !input.rotation.is_finite()
            || !input.health.is_finite()
        {
            return false;
        }
        let from = vehicle.position;
        if self.players.get(&player_id).is_some_and(|player| player.profile.admin) {
            vehicle.guard.last_ms = 0; // the next place is taken as it is
        }
        match vehicle.guard.check(
            from,
            input.position,
            at_ms,
            MAX_VEHICLE_SPEED,
            MAX_VEHICLE_VERTICAL_SPEED,
        ) {
            MoveVerdict::Accepted => {}
            MoveVerdict::Resynced => {
                self.stats.resynced_vehicle += 1;
                info!(
                    vehicle = vehicle.id,
                    driver = player_id,
                    distance = from.distance_sq(input.position).sqrt(),
                    "vehicle re-anchored after a sustained consistent track"
                );
            }
            MoveVerdict::Rejected => {
                // A vehicle that jumps more than a plausible distance in one
                // packet is held, not silently snapped.
                self.stats.rejected_vehicle += 1;
                vehicle.seq = input.seq;
                return false;
            }
        }
        vehicle.seq = input.seq;
        vehicle.position = input.position;
        vehicle.rotation = input.rotation;
        let speed_h = input.velocity.x.hypot(input.velocity.y);
        let speed_v = input.velocity.z.abs();
        vehicle.velocity = if speed_h > MAX_VEHICLE_SPEED || speed_v > MAX_VEHICLE_VERTICAL_SPEED {
            let scale = if speed_h > MAX_VEHICLE_SPEED {
                MAX_VEHICLE_SPEED / speed_h
            } else {
                1.0
            };
            Vec3::new(
                input.velocity.x * scale,
                input.velocity.y * scale,
                input
                    .velocity
                    .z
                    .clamp(-MAX_VEHICLE_VERTICAL_SPEED, MAX_VEHICLE_VERTICAL_SPEED),
            )
        } else {
            input.velocity
        };
        let forged_speed = speed_h > MAX_VEHICLE_SPEED * VELOCITY_VIOLATION_SCALE + 5.0
            || speed_v > MAX_VEHICLE_VERTICAL_SPEED * VELOCITY_VIOLATION_SCALE + 5.0;
        // Asked before the new health is in, or a car that burns out under its
        // driver would have been a wreck already.
        let was_wrecked = vehicle.is_wrecked();
        vehicle.health = input.health.clamp(0.0, vehicle_health_cap(vehicle.health));
        // Only the bits the driver changed since its last packet are applied:
        // a passenger's door, hood, trunk or window bit must survive the
        // driver's next state packet.
        let changed_doors = input.doors ^ vehicle.last_input_doors;
        vehicle.last_input_doors = input.doors;
        vehicle.doors = (vehicle.doors & !changed_doors) | (input.doors & changed_doors);
        vehicle.honk = input.honk;
        vehicle.engine = input.engine;
        vehicle.flags = input.flags;
        if vehicle.is_wrecked() && !was_wrecked {
            let at = vehicle.position;
            info!(vehicle = vehicle.id, driver = player_id, at = ?(at.x, at.y, at.z), "vehicle wrecked");
        }
        vehicle.last_update_ms = at_ms;
        vehicle.last_occupied_ms = at_ms;
        if forged_speed {
            self.stats.rejected_velocity += 1;
            let kick = self.players.get_mut(&player_id).and_then(|player| {
                ac_strike(
                    player,
                    at_ms,
                    self.ac_strikes,
                    self.ac_window_ms,
                    "vehicle velocity outside the envelope",
                )
            });
            if let Some(reason) = kick {
                self.queue_ac_kick(player_id, reason);
            }
        }
        true
    }

    /// Seats `player_id` in `vehicle_id`. Returns the broadcast events on
    /// success, or a human-readable reason that is sent back to the client.
    #[cfg(test)]
    pub fn enter_vehicle(
        &mut self,
        player_id: u64,
        vehicle_id: u64,
        seat: u8,
    ) -> Option<WorldEvent> {
        self.enter_vehicle_at(player_id, vehicle_id, seat, now_ms())
            .ok()
            .and_then(|events| events.into_iter().last())
    }

    pub fn enter_vehicle_at(
        &mut self,
        player_id: u64,
        vehicle_id: u64,
        seat: u8,
        at_ms: u64,
    ) -> Result<Vec<WorldEvent>, String> {
        self.take_seat(player_id, vehicle_id, seat, at_ms, MAX_VEHICLE_ENTRY_DISTANCE)
    }

    /// `reach`: how far the player may be from the vehicle, by what the server
    /// has of both, when it stands still.
    fn take_seat(
        &mut self,
        player_id: u64,
        vehicle_id: u64,
        seat: u8,
        at_ms: u64,
        reach: f32,
    ) -> Result<Vec<WorldEvent>, String> {
        if seat as usize >= MAX_VEHICLE_SEATS {
            return Err(format!("seat {seat} is out of range"));
        }
        let player = self
            .players
            .get(&player_id)
            .ok_or_else(|| "unknown player".to_string())?;
        let player_position = player.position;
        let old_vehicle = player.vehicle_id;
        let old_seat = player.seat;
        let vehicle = self
            .vehicles
            .get(&vehicle_id)
            .ok_or_else(|| format!("vehicle {vehicle_id} does not exist"))?;
        // A moving vehicle is checked against its last report and where its
        // velocity says it is now; the faster it moves, the more latency.
        let near_last = player_position.distance_sq(vehicle.position).sqrt();
        let near_predicted = player_position.distance_sq(vehicle.predicted(at_ms)).sqrt();
        let entry_distance = near_last.min(near_predicted);
        let allowed = reach + vehicle.speed() * 0.5;
        if !entry_distance.is_finite() || entry_distance > allowed {
            return Err(format!(
                "too far from vehicle {vehicle_id} ({entry_distance:.1} m, limit {allowed:.1} m)"
            ));
        }
        if old_vehicle == vehicle_id
            && old_seat == seat
            && vehicle.occupants[seat as usize] == player_id
        {
            return Ok(Vec::new());
        }
        let holder = vehicle.occupants[seat as usize];
        if holder != 0 && holder != player_id {
            let name = self
                .players
                .get(&holder)
                .map(|p| p.profile.name.clone())
                .unwrap_or_else(|| holder.to_string());
            return Err(format!(
                "seat {seat} of vehicle {vehicle_id} is taken by {name}"
            ));
        }
        let mut events = Vec::new();
        if old_vehicle != 0 && old_vehicle != vehicle_id {
            self.remove_from_vehicle(player_id, old_vehicle, at_ms);
            events.push(WorldEvent::VehicleExited {
                player_id,
                vehicle_id: old_vehicle,
            });
        }
        let vehicle = self
            .vehicles
            .get_mut(&vehicle_id)
            .ok_or_else(|| format!("vehicle {vehicle_id} does not exist"))?;
        // A seat shuffle inside the same vehicle frees the old seat first.
        for (index, occupant) in vehicle.occupants.iter_mut().enumerate() {
            if *occupant == player_id && index != seat as usize {
                *occupant = 0;
            }
        }
        if vehicle.driver == player_id && seat != 0 {
            vehicle.driver = 0;
            vehicle.last_input_doors = 0;
        }
        vehicle.occupants[seat as usize] = player_id;
        if seat == 0 {
            if vehicle.last_driver != player_id || vehicle.mover != 0 {
                // They number their states by themselves. Before 0.4.0 the car
                // stood still for everybody until the new driver had sent more
                // of them than the one before: minutes, after a long drive.
                vehicle.seq = 0;
            }
            vehicle.driver = player_id;
            vehicle.last_driver = player_id;
            vehicle.mover = 0;
            vehicle.last_input_doors = 0;
            // A new driver owns the transform from its first packet; do not
            // judge it against the previous driver's last report time.
            vehicle.guard.last_ms = 0;
        }
        vehicle.last_occupied_ms = at_ms;
        if let Some(player) = self.players.get_mut(&player_id) {
            player.vehicle_id = vehicle_id;
            player.seat = seat;
            player.flags = (player.flags | FLAG_IN_VEHICLE) & !FLAG_ON_FOOT;
        }
        self.stats.vehicle_enters += 1;
        events.push(WorldEvent::VehicleEntered {
            player_id,
            vehicle_id,
            seat,
        });
        Ok(events)
    }

    /// Creates a network vehicle for a game vehicle the claimer is entering or
    /// sitting in, and seats the claimer. A repeated claim with the same token
    /// returns the existing vehicle.
    pub fn claim_vehicle_at(
        &mut self,
        player_id: u64,
        claim: u32,
        model: u64,
        position: Vec3,
        rotation: Quat,
        seat: u8,
        npc: u32,
        at_ms: u64,
    ) -> EventOutcome {
        if seat as usize >= MAX_VEHICLE_SEATS {
            return EventOutcome::rejected(0, seat, format!("seat {seat} is out of range"));
        }
        if model == 0 || !position.is_finite() || !rotation.is_finite() {
            return EventOutcome::rejected(0, seat, "invalid vehicle claim");
        }
        let Some(player) = self.players.get(&player_id) else {
            return EventOutcome::default();
        };
        if !player.spawn_confirmed {
            return EventOutcome::rejected(0, seat, "player has not entered the world yet");
        }
        let distance = player.position.distance_sq(position).sqrt();
        if !distance.is_finite() || distance > MAX_VEHICLE_CLAIM_DISTANCE {
            return EventOutcome::rejected(
                0,
                seat,
                format!("claimed vehicle is {distance:.1} m away"),
            );
        }
        if let Some(existing) = self
            .vehicles
            .values()
            .find(|vehicle| vehicle.owner == player_id && vehicle.claim == claim)
            .map(|vehicle| vehicle.id)
        {
            let mut outcome = EventOutcome::default();
            match self.take_seat(player_id, existing, seat, at_ms, MAX_VEHICLE_CLAIM_DISTANCE) {
                Ok(events) => outcome.broadcast = events,
                Err(reason) => {
                    return EventOutcome::rejected(existing, seat, reason);
                }
            }
            outcome.reply.push(WorldEvent::VehicleClaimed {
                player_id,
                claim,
                vehicle_id: existing,
                seat,
            });
            return outcome;
        }
        let mut outcome = EventOutcome::default();
        // Recycle the claimer's oldest empty vehicle past the per-player cap.
        let mut owned: Vec<(u64, u64, bool)> = self
            .vehicles
            .values()
            .filter(|vehicle| vehicle.owner == player_id)
            .map(|vehicle| (vehicle.created_ms, vehicle.id, vehicle.is_empty()))
            .collect();
        owned.sort_unstable();
        while owned.len() >= MAX_CLAIMED_PER_PLAYER {
            let Some(index) = owned.iter().position(|(_, _, empty)| *empty) else {
                return EventOutcome::rejected(
                    0,
                    seat,
                    "too many occupied vehicles claimed by this player",
                );
            };
            let (_, vehicle_id, _) = owned.remove(index);
            if let Some(vehicle) = self.vehicles.remove(&vehicle_id) {
                self.note_removed_vehicle(vehicle_id, vehicle.position, at_ms);
            }
            self.stats.vehicles_despawned += 1;
            info!(
                vehicle = vehicle_id,
                owner = player_id,
                "recycled oldest empty claimed vehicle"
            );
            outcome
                .broadcast
                .push(WorldEvent::VehicleRemoved { vehicle_id });
        }
        if self.vehicles.len() >= MAX_VEHICLES {
            return EventOutcome::rejected(0, seat, "server vehicle limit reached");
        }
        if npc != 0 {
            // A player got into a shared NPC car (carjack or boarding): it
            // leaves the NPC population and becomes this player vehicle.
            if let Some(event) = self.npcs.take_over_vehicle(npc, position) {
                info!(
                    player = player_id,
                    npc, "npc vehicle taken over by a player"
                );
                outcome.broadcast.push(event);
            }
        }
        let id = self.alloc_vehicle_id();
        let mut vehicle = Vehicle::new(id, model, position, at_ms);
        vehicle.rotation = rotation;
        vehicle.owner = player_id;
        vehicle.claim = claim;
        vehicle.last_update_ms = at_ms;
        self.vehicles.insert(id, vehicle);
        self.stats.vehicle_claims += 1;
        let snapshot = self.vehicles[&id].snapshot();
        outcome
            .broadcast
            .push(WorldEvent::VehicleSpawned { vehicle: snapshot });
        // Whoever claims a vehicle sits in it already, in his own game. A car from the menu stands some way off with him at the
        // wheel, and the server hears of his step to it a few packets later. Until 0.5.0 the limit for walking up to a car (12 m)
        // counted here too: the claim was refused, and the others saw him in no car until his game had asked again.
        match self.take_seat(player_id, id, seat, at_ms, MAX_VEHICLE_CLAIM_DISTANCE) {
            Ok(events) => outcome.broadcast.extend(events),
            Err(reason) => {
                // Cannot happen for a fresh vehicle, but never leave a claim half-done.
                warn!(vehicle = id, player = player_id, %reason, "claim could not seat its claimer");
                self.vehicles.remove(&id);
                outcome.broadcast.clear();
                outcome.reply.push(WorldEvent::VehicleEnterRejected {
                    vehicle_id: 0,
                    seat,
                    reason,
                });
                return outcome;
            }
        }
        info!(
            vehicle = id,
            owner = player_id,
            claim,
            seat,
            model = format_args!("{model:016x}"),
            at = ?(position.x, position.y, position.z),
            "vehicle claimed"
        );
        outcome.reply.push(WorldEvent::VehicleClaimed {
            player_id,
            claim,
            vehicle_id: id,
            seat,
        });
        outcome
    }

    #[allow(dead_code)]
    pub fn exit_vehicle(&mut self, player_id: u64) -> Option<WorldEvent> {
        self.exit_vehicle_at(player_id, now_ms())
    }

    pub fn exit_vehicle_at(&mut self, player_id: u64, at_ms: u64) -> Option<WorldEvent> {
        let vehicle_id = self.players.get(&player_id)?.vehicle_id;
        if vehicle_id == 0 {
            return None;
        }
        self.remove_from_vehicle(player_id, vehicle_id, at_ms);
        Some(WorldEvent::VehicleExited {
            player_id,
            vehicle_id,
        })
    }

    fn remove_from_vehicle(&mut self, player_id: u64, vehicle_id: u64, at_ms: u64) {
        if let Some(vehicle) = self.vehicles.get_mut(&vehicle_id) {
            for seat in 0..MAX_VEHICLE_SEATS {
                if vehicle.occupants[seat] == player_id {
                    vehicle.occupants[seat] = 0;
                }
            }
            if vehicle.driver == player_id {
                vehicle.driver = 0;
                vehicle.last_input_doors = 0;
                // A parked vehicle keeps its last transform but no velocity,
                // so entry prediction does not drift it down the road. Nobody
                // is left to hold the horn either.
                vehicle.velocity = Vec3::new(0.0, 0.0, 0.0);
                vehicle.honk = false;
            }
            vehicle.last_occupied_ms = at_ms;
        }
        if let Some(player) = self.players.get_mut(&player_id) {
            player.vehicle_id = 0;
            player.seat = 0;
            player.flags &= !FLAG_IN_VEHICLE;
            // Leaving a fast vehicle: the next on-foot packet is judged from
            // here with the vehicle envelope already spent.
            player.guard.last_ms = 0;
        }
    }

    #[allow(dead_code)]
    pub fn vehicle_event(&mut self, player_id: u64, event: ClientEvent) -> Option<WorldEvent> {
        self.vehicle_event_at(player_id, event, now_ms())
    }

    /// Compatibility form: the first event to broadcast, if any.
    #[allow(dead_code)]
    pub fn vehicle_event_at(
        &mut self,
        player_id: u64,
        event: ClientEvent,
        at_ms: u64,
    ) -> Option<WorldEvent> {
        self.client_event_at(player_id, event, at_ms)
            .broadcast
            .into_iter()
            .last()
    }

    pub fn client_event(&mut self, player_id: u64, event: ClientEvent) -> EventOutcome {
        self.client_event_at(player_id, event, now_ms())
    }

    pub fn client_event_at(
        &mut self,
        player_id: u64,
        event: ClientEvent,
        at_ms: u64,
    ) -> EventOutcome {
        match event {
            ClientEvent::EnterVehicle { vehicle_id, seat } => {
                match self.enter_vehicle_at(player_id, vehicle_id, seat, at_ms) {
                    Ok(events) => {
                        if !events.is_empty() {
                            info!(
                                player = player_id,
                                vehicle = vehicle_id,
                                seat,
                                "vehicle entered"
                            );
                        }
                        EventOutcome {
                            broadcast: events,
                            reply: Vec::new(),
                        }
                    }
                    Err(reason) => {
                        self.stats.vehicle_enter_rejected += 1;
                        info!(player = player_id, vehicle = vehicle_id, seat, %reason, "vehicle enter rejected");
                        EventOutcome::rejected(vehicle_id, seat, reason)
                    }
                }
            }
            ClientEvent::ClaimVehicle {
                claim,
                model,
                position,
                rotation,
                seat,
                npc,
            } => {
                let outcome = self.claim_vehicle_at(
                    player_id, claim, model, position, rotation, seat, npc, at_ms,
                );
                for event in &outcome.reply {
                    if let WorldEvent::VehicleEnterRejected { reason, .. } = event {
                        self.stats.vehicle_enter_rejected += 1;
                        info!(player = player_id, claim, %reason, "vehicle claim rejected");
                    }
                }
                outcome
            }
            ClientEvent::ExitVehicle => {
                // Out of what, where, how fast it was and whether it was whole:
                // whoever is thrown out of his car asks why.
                let left = self.players.get(&player_id).and_then(|player| {
                    let vehicle = self.vehicles.get(&player.vehicle_id)?;
                    let (at, v) = (vehicle.position, vehicle.velocity);
                    let speed = (v.x * v.x + v.y * v.y + v.z * v.z).sqrt();
                    Some((vehicle.id, player.seat, at, speed, vehicle.health, vehicle.is_wrecked()))
                });
                match self.exit_vehicle_at(player_id, at_ms) {
                    Some(event) => {
                        if let Some((vehicle, seat, at, speed, health, wrecked)) = left {
                            info!(
                                player = player_id,
                                vehicle,
                                seat,
                                at = ?(at.x, at.y, at.z),
                                speed = format_args!("{speed:.1}"),
                                health = format_args!("{health:.0}"),
                                wrecked,
                                "vehicle exited"
                            );
                        } else {
                            info!(player = player_id, "vehicle exited");
                        }
                        EventOutcome::broadcast(event)
                    }
                    None => EventOutcome::default(),
                }
            }
            ClientEvent::Door { vehicle_id, doors } => {
                let Some(vehicle) = self.vehicles.get_mut(&vehicle_id) else {
                    return EventOutcome::default();
                };
                if !vehicle.contains(player_id) {
                    return EventOutcome::default();
                }
                vehicle.doors = doors;
                EventOutcome::broadcast(WorldEvent::VehicleDoor {
                    source: player_id,
                    vehicle_id,
                    doors: vehicle.doors,
                })
            }
            ClientEvent::Honk { vehicle_id, honk } => {
                let Some(vehicle) = self.vehicles.get_mut(&vehicle_id) else {
                    return EventOutcome::default();
                };
                if !vehicle.contains(player_id) {
                    return EventOutcome::default();
                }
                vehicle.honk = honk;
                EventOutcome::broadcast(WorldEvent::VehicleHonk {
                    source: player_id,
                    vehicle_id,
                    honk,
                })
            }
            ClientEvent::Chat { text } => {
                let Some(player) = self.players.get_mut(&player_id) else {
                    return EventOutcome::default();
                };
                if at_ms.saturating_sub(player.last_chat_ms) >= CHAT_WINDOW_MS {
                    player.last_chat_ms = at_ms;
                    player.chat_in_window = 0;
                }
                if player.chat_in_window >= MAX_CHAT_PER_WINDOW {
                    self.stats.rejected_chat += 1;
                    return EventOutcome::default();
                }
                player.chat_in_window += 1;
                let Some(text) = Self::clean_chat_text(&text) else {
                    return EventOutcome::default();
                };
                let name = player.profile.name.clone();
                self.push_companion_chat(&name, &text, true);
                EventOutcome::broadcast(WorldEvent::Chat {
                    from: player_id,
                    name,
                    text,
                })
            }
            ClientEvent::Ping { .. } => EventOutcome::default(),
        }
    }

    pub fn snapshot_for(&self, player_id: u64) -> Option<ServerSnapshot> {
        self.snapshot_source().snapshot_for(player_id)
    }

    /// Everything protocol 10 sends, copied in one pass. `names` shares one
    /// `Arc` per player between passes, so this does not allocate a string for
    /// every player at 20 Hz.
    pub fn raw_state(&self) -> RawState {
        let now = now_ms();
        RawState {
            tick: self.tick,
            server_time_ms: now,
            world: to_core_world(self.world_snapshot()),
            players: self
                .players
                .values()
                .map(|p| {
                    let shown = p.shown_name.get_or_init(|| p.profile.name.as_str().into());
                    let name = if **shown == *p.profile.name {
                        shown.clone()
                    } else {
                        p.profile.name.as_str().into()
                    };
                    PlayerState {
                        id: p.profile.id,
                        name,
                        position: to_core_vec(p.position),
                        velocity: to_core_vec(p.velocity),
                        yaw: p.yaw,
                        pitch: p.pitch,
                        health: p.health,
                        armor: p.armor,
                        weapon: p.weapon,
                        flags: p.flags,
                        vehicle_id: p.vehicle_id,
                        seat: p.seat,
                        seq: p.seq,
                        age_ms: age_ms(p.last_update_ms, now),
                        character_hash: p.character_hash,
                        model: p.model,
                        level: p.level,
                        xp: p.xp,
                    }
                })
                .collect(),
            vehicles: self
                .vehicles
                .values()
                .map(|v| to_core_vehicle(v.snapshot_at(now)))
                .collect(),
            npcs: self
                .npcs
                .all_snapshots(now)
                .map(to_core_npc)
                .collect(),
        }
    }

    /// The same for a zone's gateway, as flat rows: the shortest hold of the
    /// lock there is.
    pub fn raw_rows(&self) -> Rows {
        let now = now_ms();
        let mut rows = Rows::with_capacity(self.players.len());
        rows.tick = self.tick;
        rows.server_time_ms = now;
        rows.world = to_core_world(self.world_snapshot());
        for p in self.players.values() {
            rows.push(&Row {
                id: p.profile.id,
                position: [p.position.x, p.position.y, p.position.z],
                velocity: [p.velocity.x, p.velocity.y, p.velocity.z],
                yaw: p.yaw,
                pitch: p.pitch,
                health: p.health,
                armor: p.armor,
                weapon: p.weapon,
                flags: p.flags,
                vehicle_id: p.vehicle_id,
                seat: p.seat,
                seq: p.seq,
                age_ms: age_ms(p.last_update_ms, now),
                character_hash: p.character_hash,
                model: p.model,
                level: p.level,
                xp: p.xp,
            });
        }
        rows.vehicles = self.vehicles.values().map(|v| to_core_vehicle(v.snapshot_at(now))).collect();
        rows.npcs = self.npcs.all_snapshots(now).map(to_core_npc).collect();
        rows
    }

    /// The names of these players, for `raw_rows`.
    pub fn names_of(&self, ids: &[u64]) -> Vec<Option<String>> {
        ids.iter().map(|id| self.players.get(id).map(|p| p.profile.name.clone())).collect()
    }

    /// Every player id and the position used for zone ownership. A seated
    /// player is at the vehicle's position, not at the last on-foot report.
    /// Where each player stands for zone ownership. A player who has not sent
    /// a position since joining (still at the join placeholder) is left out:
    /// it stays in the zone that admitted it until it reports where it is, so
    /// a cluster can spread its joins over every zone.
    pub fn zone_anchors(&self) -> Vec<(u64, Vec3)> {
        self.players
            .values()
            .filter(|player| player.spawn_confirmed || player.vehicle_id != 0)
            .map(|player| {
                let position = if player.vehicle_id != 0 {
                    self.vehicles
                        .get(&player.vehicle_id)
                        .map(|vehicle| vehicle.position)
                        .unwrap_or(player.position)
                } else {
                    player.position
                };
                (player.profile.id, position)
            })
            .collect()
    }

    /// Position of one player, preferring the vehicle while seated.
    #[allow(dead_code)]
    pub fn zone_anchor(&self, player_id: u64) -> Option<Vec3> {
        let player = self.players.get(&player_id)?;
        if player.vehicle_id != 0 {
            if let Some(vehicle) = self.vehicles.get(&player.vehicle_id) {
                return Some(vehicle.position);
            }
        }
        Some(player.position)
    }

    /// Copy the live state that crosses a zone border with this player: the
    /// player, the vehicle they sit in, every occupant of that vehicle, and
    /// any vehicle an occupant sits in. Does not change this Core.
    pub fn export_zone_transfer(&self, player_id: u64) -> Option<ZoneTransfer> {
        let first = self.players.get(&player_id)?.clone();
        let mut players = vec![first.clone()];
        let mut vehicles = Vec::new();
        let mut seen_players: HashSet<u64> = HashSet::from([player_id]);
        let mut seen_vehicles: HashSet<u64> = HashSet::new();
        let mut queue: VecDeque<Player> = VecDeque::from([first]);
        while let Some(player) = queue.pop_front() {
            if player.vehicle_id == 0 || !seen_vehicles.insert(player.vehicle_id) {
                continue;
            }
            let Some(vehicle) = self.vehicles.get(&player.vehicle_id) else {
                continue;
            };
            vehicles.push(vehicle.clone());
            let riders = vehicle
                .occupants
                .iter()
                .copied()
                .chain(std::iter::once(vehicle.driver));
            for occupant in riders {
                if occupant == 0 || !seen_players.insert(occupant) {
                    continue;
                }
                if let Some(record) = self.players.get(&occupant) {
                    players.push(record.clone());
                    queue.push_back(record.clone());
                }
            }
        }
        Some(ZoneTransfer { players, vehicles })
    }

    /// Insert a live transfer from another zone. Ids keep their origin zone,
    /// so the moved player and vehicle stay globally unique. If every id in
    /// the transfer is already here, the transfer is an idempotent replay (the
    /// target committed earlier but the source did not get the reply) and
    /// succeeds without changing anything. A partial collision fails without
    /// changing anything.
    pub fn import_zone_transfer(&mut self, transfer: ZoneTransfer) -> Result<Vec<u64>, String> {
        let mut player_ids = HashSet::new();
        let mut vehicle_ids = HashSet::new();
        for player in &transfer.players {
            let id = player.profile.id;
            if id == 0 || !player_ids.insert(id) {
                return Err(format!("invalid or duplicate player id {id}"));
            }
        }
        for vehicle in &transfer.vehicles {
            let id = vehicle.id;
            if id == 0 || !vehicle_ids.insert(id) {
                return Err(format!("invalid or duplicate vehicle id {id}"));
            }
        }
        let players_present = transfer
            .players
            .iter()
            .filter(|player| self.players.contains_key(&player.profile.id))
            .count();
        let vehicles_present = transfer
            .vehicles
            .iter()
            .filter(|vehicle| self.vehicles.contains_key(&vehicle.id))
            .count();
        if players_present == transfer.players.len() && vehicles_present == transfer.vehicles.len() {
            // The source kept authority while its reply was lost, so its
            // retry has the newest live state. Refresh the target in place.
            for vehicle in transfer.vehicles {
                self.vehicles.insert(vehicle.id, vehicle);
            }
            let mut replay = Vec::with_capacity(transfer.players.len());
            for player in transfer.players {
                let id = player.profile.id;
                replay.push(id);
                self.note_imported_player(&player);
                self.put_player(id, player);
            }
            replay.sort_unstable();
            return Ok(replay);
        }
        if players_present > 0 || vehicles_present > 0 {
            return Err(format!(
                "transfer partially exists in zone {} ({} players, {} vehicles present)",
                self.zone_id, players_present, vehicles_present
            ));
        }
        for vehicle in transfer.vehicles {
            self.vehicles.insert(vehicle.id, vehicle);
        }
        let mut imported = Vec::with_capacity(transfer.players.len());
        for player in transfer.players {
            let id = player.profile.id;
            imported.push(id);
            self.note_imported_player(&player);
            self.put_player(id, player);
        }
        imported.sort_unstable();
        Ok(imported)
    }

    /// Remove transferred players and vehicles from this zone after the target
    /// zone committed them. No leave event is produced; progress is remembered
    /// in this zone's map so a later JSON backup cannot forget the player.
    pub fn remove_zone_transfer(&mut self, transfer: &ZoneTransfer) -> usize {
        let mut removed = 0;
        for vehicle in &transfer.vehicles {
            self.vehicles.remove(&vehicle.id);
        }
        for player in &transfer.players {
            let id = player.profile.id;
            if let Some(removed_player) = self.take_player(id) {
                self.remember_progress(&removed_player);
                removed += 1;
            }
            self.unsaved_players.remove(&id);
            self.handoff_imported.remove(&id);
        }
        removed
    }

    /// The read-only state a snapshot needs. The server builds and encodes
    /// snapshots on several threads, so this borrows only the maps and copies
    /// the small world value instead of requiring the whole `Core` to be Sync.
    pub fn snapshot_source(&self) -> SnapshotSource<'_> {
        SnapshotSource {
            players: &self.players,
            vehicles: &self.vehicles,
            tick: self.tick,
            world: self.world_snapshot(),
            view: self.view,
        }
    }

    /// Takes the empty vehicles away that this admin had put into the world
    /// (`admin_spawn_vehicle`). Says how many that were.
    pub fn admin_tidy_vehicles(&mut self, by: u64, at_ms: u64) -> usize {
        let before: Vec<u64> = self
            .vehicles
            .values()
            .filter(|vehicle| vehicle.owner == by && vehicle.claim == 0 && vehicle.is_empty())
            .map(|vehicle| vehicle.id)
            .collect();
        for vehicle_id in &before {
            self.admin_remove_vehicle(*vehicle_id, at_ms);
        }
        before.len()
    }

    /// A vehicle an admin puts at a place, for everybody. It is theirs, so it
    /// goes like any other that nobody uses, and once they have left. Unless
    /// `keep`, the empty ones they had put there before go first.
    pub fn admin_spawn_vehicle(
        &mut self,
        by: u64,
        model: u64,
        position: Vec3,
        yaw: f32,
        keep: bool,
        at_ms: u64,
    ) -> Option<VehicleSnapshot> {
        if !position.is_finite() || !yaw.is_finite() || model == 0 {
            return None;
        }
        if !keep {
            self.admin_tidy_vehicles(by, at_ms);
        }
        if self.vehicles.len() >= MAX_VEHICLES {
            return None;
        }
        let half = yaw.to_radians() / 2.0;
        let id = self.alloc_vehicle_id();
        let mut vehicle = Vehicle::new(id, model, position, at_ms);
        vehicle.rotation = Quat {
            x: 0.0,
            y: 0.0,
            z: half.sin(),
            w: half.cos(),
        };
        vehicle.owner = by;
        vehicle.last_update_ms = at_ms;
        let snapshot = vehicle.snapshot_at(at_ms);
        self.vehicles.insert(id, vehicle);
        info!(
            vehicle = id,
            owner = by,
            model = format_args!("{model:016x}"),
            at = ?(position.x, position.y, position.z),
            "vehicle spawned by an admin"
        );
        self.pending_events.push(WorldEvent::VehicleSpawned {
            vehicle: snapshot.clone(),
        });
        Some(snapshot)
    }

    /// Server/mod/admin vehicle. These have no owner and never despawn.
    pub fn spawn_vehicle(&mut self, model: u64, position: Vec3) -> Option<VehicleSnapshot> {
        if self.vehicles.len() >= MAX_VEHICLES || !position.is_finite() || model == 0 {
            return None;
        }
        let id = self.alloc_vehicle_id();
        let vehicle = Vehicle::new(id, model, position, now_ms());
        let snapshot = vehicle.snapshot();
        self.vehicles.insert(id, vehicle);
        Some(snapshot)
    }

    #[allow(dead_code)]
    pub fn vehicle_count_owned_by(&self, player_id: u64) -> usize {
        self.vehicles
            .values()
            .filter(|vehicle| vehicle.owner == player_id)
            .count()
    }

    pub fn vehicle_snapshots(&self) -> Vec<VehicleSnapshot> {
        self.vehicles.values().map(Vehicle::snapshot).collect()
    }

    pub fn players_view(&self) -> Vec<PlayerAdminView> {
        self.players
            .values()
            .map(|p| PlayerAdminView {
                id: p.profile.id,
                name: p.profile.name.clone(),
                position: p.position,
                health: p.health,
                armor: p.armor,
                flags: p.flags,
                vehicle_id: p.vehicle_id,
                seat: p.seat,
                balance: p.profile.balance,
                admin: self.rights_for(&p.name_key, p.account_id) & rights::IN_GAME != 0,
                rights: self.rights_for(&p.name_key, p.account_id),
                account_id: p.account_id.unwrap_or(0),
                level: p.level,
                xp: p.xp,
            })
            .collect()
    }

    /// A kick with its own reason (server scripts).
    pub fn kick_with_reason(&mut self, player_id: u64, reason: &str) -> bool {
        if !self.players.contains_key(&player_id) {
            return false;
        }
        self.pending_kicks.push((player_id, reason.to_string()));
        self.pending_disconnects.push(player_id);
        true
    }

    #[cfg(test)]
    pub fn admin_kick(&mut self, player_id: u64) -> bool {
        if !self.players.contains_key(&player_id) {
            return false;
        }
        self.pending_kicks
            .push((player_id, "kicked by a server administrator".to_string()));
        self.pending_disconnects.push(player_id);
        true
    }

    pub fn admin_ban(&mut self, player_id: u64) -> bool {
        let Some(player) = self.players.get(&player_id) else {
            return false;
        };
        self.policy.ban(&player.name_key, player.account_id);
        self.pending_kicks
            .push((player_id, "banned by a server administrator".to_string()));
        self.pending_disconnects.push(player_id);
        true
    }

    /// Attach the characters preloaded at startup and start the writer. The
    /// game loop never loads or saves a character through MariaDB again.
    pub fn set_character_store(&mut self, rows: Vec<CharacterRow>, store: CharacterStore) {
        self.accounts_enabled = true;
        self.character_store = Some(store);
        for row in rows {
            self.install_character(row);
        }
    }

    fn install_character(&mut self, mut row: CharacterRow) {
        let key = Self::normalized_name(&row.name);
        if let Some(account_id) = row.account_id {
            self.character_names.insert(key.clone(), Some(account_id));
            // Until 0.6.0 the file did not say whose a record is when there was a database.
            if let Some(record) = self.progress.get_mut(&key).filter(|record| record.account.is_none()) {
                record.account = Some(account_id);
            }
            if let Some(saved) = self.progress_of(&key, account_id).cloned() {
                if saved.last_seen_ms > row.last_seen_ms {
                    row.xp = saved.xp;
                    row.level = level_for_xp(saved.xp);
                    row.balance = saved.balance;
                    row.last_seen_ms = saved.last_seen_ms;
                    self.enqueue_save(&row, false);
                }
            }
            self.characters.insert(account_id, row);
        } else {
            // A pre-account row reserves its name but no account loads it.
            self.character_names.insert(key, None);
            self.legacy_characters.push(row);
        }
    }

    fn account_of(&self, player: &Player) -> Option<u64> {
        player
            .account_id
            .or_else(|| self.character_names.get(&player.name_key).copied().flatten().filter(|owner| *owner != NOBODY))
    }

    /// True when this zone received the player by live handoff. Used by the
    /// cluster account sync so the source's old announcement does not kick the
    /// player after a border crossing.
    pub fn is_handoff_imported(&self, player_id: u64) -> bool {
        self.handoff_imported.contains(&player_id)
    }

    /// Carry account ownership, progression backup and a fresh character save
    /// across a handoff. Runs after the target accepts the live records.
    fn note_imported_player(&mut self, player: &Player) {
        let id = player.profile.id;
        self.handoff_imported.insert(id);
        self.remember_progress(player);
        let Some(account_id) = player.account_id else {
            return;
        };
        let key = player.name_key.clone();
        let mut save = Self::character_save(player, account_id, now_ms());
        let previous = self.characters.get(&account_id).map(|row| row.name.clone());
        if self.character_names.get(&key).is_some_and(|owner| *owner != Some(account_id)) {
            // Over his head is a name that he has lost to somebody else (`names_lost`).
            save.name = previous.unwrap_or(save.name);
        } else {
            let previous_key = previous.map(|name| Self::normalized_name(&name));
            save.named = previous_key.as_ref() != Some(&key);
            if let Some(old) = previous_key.filter(|old| *old != key && self.character_names.get(old) == Some(&Some(account_id))) {
                self.character_names.remove(&old);
            }
            self.character_names.insert(key, Some(account_id));
        }
        let row = CharacterRow {
            id: self.characters.get(&account_id).map(|row| row.id).unwrap_or(0),
            account_id: Some(account_id),
            name: save.name.clone(),
            xp: save.xp,
            level: save.level,
            balance: save.balance,
            character_hash: save.character_hash,
            model: save.model,
            position: save.position,
            health: save.health,
            armor: save.armor,
            last_seen_ms: save.saved_ms,
        };
        self.characters.insert(account_id, row);
        if let Some(store) = &self.character_store {
            store.save(save);
        }
    }

    fn character_save(player: &Player, account_id: u64, saved_ms: u64) -> CharacterSave {
        CharacterSave {
            account_id,
            name: player.profile.name.clone(),
            xp: player.xp,
            level: player.level,
            balance: player.profile.balance,
            character_hash: player.character_hash,
            model: player.model,
            position: player.position,
            health: player.health,
            armor: player.armor,
            saved_ms,
            named: false,
        }
    }

    /// Accounts this server answers for: (account, player id). A player who
    /// left stays, with player id 0, until the last save is in the database.
    pub fn accounts_here(&self) -> HashMap<u64, u64> {
        let mut here: HashMap<u64, u64> = self
            .character_store
            .as_ref()
            .map(|store| store.unsaved())
            .unwrap_or_default()
            .into_iter()
            .map(|account| (account, 0))
            .collect();
        for player in self.players.values() {
            if let Some(account) = self.account_of(player) {
                here.insert(account, player.profile.id);
            }
        }
        here
    }

    /// What other servers have done since the last call: who plays there, and
    /// the characters they saved. A save by this server is never newer in the
    /// database than in memory, so a newer row is another server's: it counts,
    /// also for a player who came back before this server heard of the visit.
    /// Returns how many characters changed.
    pub fn merge_characters(
        &mut self,
        elsewhere: HashSet<u64>,
        rows: Vec<CharacterRow>,
    ) -> usize {
        self.accounts_elsewhere = elsewhere;
        self.take_over(rows)
    }

    fn take_over(&mut self, rows: Vec<CharacterRow>) -> usize {
        let here = self.accounts_here();
        let mut changed = 0;
        for row in rows {
            let Some(account) = row.account_id else {
                let key = Self::normalized_name(&row.name);
                self.character_names.entry(key).or_insert(None);
                continue;
            };
            let known = self.characters.get(&account);
            if known.is_some_and(|known| known.last_seen_ms >= row.last_seen_ms) {
                continue;
            }
            if let Some(player) = here.get(&account).and_then(|id| self.players.get_mut(id)) {
                // An imported player has newer live state than the database
                // row the source may still have announced. Keep the live
                // values; the target zone saves them itself.
                if !self.handoff_imported.contains(&player.profile.id) {
                    player.xp = row.xp;
                    player.level = row.level;
                    player.profile.xp = row.xp;
                    player.profile.level = row.level;
                    player.profile.balance = row.balance;
                }
            }
            let key = Self::normalized_name(&row.name);
            // He has another name on the other server: the one that he had is free here too.
            let old = known.map(|known| Self::normalized_name(&known.name)).filter(|old| *old != key);
            if let Some(old) = old.filter(|old| self.character_names.get(old) == Some(&Some(account))) {
                self.character_names.remove(&old);
                self.nobodys_progress(&old, Some(account));
            }
            self.character_names.insert(key, Some(account));
            self.characters.insert(account, row);
            changed += 1;
        }
        changed
    }

    /// Test-only: account-enabled core with no database behind it.
    #[cfg(test)]
    pub fn enable_test_accounts(&mut self) {
        self.accounts_enabled = true;
    }

    #[cfg(test)]
    pub fn set_test_characters(&mut self, rows: Vec<CharacterRow>) {
        self.accounts_enabled = true;
        for row in rows {
            self.install_character(row);
        }
    }

    /// The account was on another server first. The player goes, and what this
    /// server has of him is not saved over what he does there.
    pub fn send_away_unsaved(&mut self, player_id: u64, reason: &str) -> bool {
        let sent = self.kick_with_reason(player_id, reason);
        if sent {
            self.unsaved_players.insert(player_id);
        }
        sent
    }

    fn save_for_player(&self, player: &Player) -> Option<CharacterSave> {
        if self.unsaved_players.contains(&player.profile.id) {
            return None;
        }
        let account_id = self.account_of(player)?;
        let mut save = Self::character_save(player, account_id, now_ms());
        // Not always the one over his head: see `names_lost`.
        if let Some(row) = self.characters.get(&account_id) {
            save.name.clone_from(&row.name);
        }
        Some(save)
    }

    /// `named`: the database does not know the character under this name yet.
    fn enqueue_save(&self, row: &CharacterRow, named: bool) {
        let (Some(account_id), Some(store)) = (row.account_id, &self.character_store) else {
            return;
        };
        store.save(CharacterSave {
            account_id,
            name: row.name.clone(),
            xp: row.xp,
            level: row.level,
            balance: row.balance,
            character_hash: row.character_hash,
            model: row.model,
            position: row.position,
            health: row.health,
            armor: row.armor,
            saved_ms: row.last_seen_ms,
            named,
        });
    }

    fn apply_save(&mut self, mut save: CharacterSave) {
        if let Some(row) = self.characters.get_mut(&save.account_id) {
            // Newer than what it was made from, also when that came from a server whose clock is ahead: the newest one wins everywhere.
            save.saved_ms = save.saved_ms.max(row.last_seen_ms + 1);
            row.xp = save.xp;
            row.level = save.level;
            row.balance = save.balance;
            row.character_hash = save.character_hash;
            row.model = save.model;
            row.position = save.position;
            row.health = save.health;
            row.armor = save.armor;
            row.last_seen_ms = save.saved_ms;
        }
        if let Some(store) = &self.character_store {
            store.save(save);
        }
    }

    fn persist_character(&mut self, player: &Player) {
        if let Some(save) = self.save_for_player(player) {
            self.apply_save(save);
        }
    }

    /// True when characters live in a database.
    pub fn accounts_enabled(&self) -> bool {
        self.accounts_enabled
    }

    /// Character list from memory, for the read-only admin endpoint.
    pub fn character_rows(&self, limit: u32) -> Result<Vec<CharacterRow>, String> {
        if !self.accounts_enabled {
            return Err("no character database is configured".to_string());
        }
        let mut rows: Vec<CharacterRow> = self.characters.values().cloned().collect();
        rows.extend(self.legacy_characters.iter().cloned());
        rows.sort_by(|left, right| right.last_seen_ms.cmp(&left.last_seen_ms));
        rows.truncate(limit.clamp(1, 500) as usize);
        Ok(rows)
    }

    /// Replace the admin list from a comma-separated setting. Names use the
    /// same cleaning and case folding as joins, so `--admins Alice` matches
    /// `alice` when she connects.
    pub fn set_admins(&mut self, names: &str) {
        self.admin_names.clear();
        for part in names.split(',') {
            let Some(name) = Self::clean_name(part) else {
                continue;
            };
            self.admin_names.insert(Self::normalized_name(&name));
        }
        // A player already online keeps the flag they joined with; the next
        // join picks the new list up.
    }

    /// The accounts of `--owners`: usernames, separated by commas.
    pub fn set_owners(&mut self, usernames: &str) {
        self.owner_names = usernames.split(',').map(|name| name.trim().to_lowercase()).filter(|name| !name.is_empty()).collect();
    }

    pub fn admin_names(&self) -> usize {
        self.admin_names.len()
    }

    /// The names of `--admins`.
    pub fn admin_name_list(&self) -> Vec<String> {
        let mut names: Vec<String> = self.admin_names.iter().cloned().collect();
        names.sort();
        names
    }

    /// Says at the start which names of `--admins` are still to be had, and by whom.
    pub fn tell_admin_names_of_nobody(&self) {
        for name in self.admin_names_of_nobody() {
            if self.accounts_enabled {
                let who = if self.owner_names.is_empty() { "the account with this username" } else { "an account of --owners" };
                info!("--admins: nobody is called {name} here yet. Only {who} can take the name.");
            } else {
                warn!(
                    "--admins: nobody who is signed in has played as {name} here yet, and whoever does is an admin. \
                     Sign in in the launcher and join with this name before somebody else does."
                );
            }
        }
    }

    /// What this player may do as an admin (`extensions::rights`).
    pub fn rights_for(&self, name_key: &str, account_id: Option<u64>) -> u16 {
        match self.policy.admin(name_key, account_id) {
            Some(entry) => entry.rights_at(now_ms()),
            None if self.admin_names.contains(name_key) => rights::IN_GAME,
            None => 0,
        }
    }

    pub fn player_rights(&self, player_id: u64) -> u16 {
        self.players
            .get(&player_id)
            .map(|player| self.rights_for(&player.name_key, player.account_id))
            .unwrap_or(0)
    }

    pub fn player_account(&self, player_id: u64) -> Option<u64> {
        self.players.get(&player_id).and_then(|player| player.account_id)
    }

    pub fn change_admins(&mut self, change: impl FnOnce(&mut BTreeMap<String, AdminEntry>)) {
        change(&mut self.policy.admins);
        let flags: Vec<(u64, bool)> = self
            .players
            .iter()
            .map(|(id, player)| (*id, self.rights_for(&player.name_key, player.account_id) & rights::TOOLS != 0))
            .collect();
        for (id, admin) in flags {
            if let Some(player) = self.players.get_mut(&id) {
                player.profile.admin = admin;
            }
        }
    }

    pub fn admin_allow(&mut self, name: &str) -> bool {
        let Some(name) = Self::clean_name(name) else {
            return false;
        };
        let key = Self::normalized_name(&name);
        self.policy.allow(&key);
        true
    }

    /// Takes a ban or a block back. False when there was none.
    pub fn admin_lift(&mut self, name: &str) -> bool {
        Self::clean_name(name).is_some_and(|name| self.policy.lift(&Self::normalized_name(&name)))
    }

    pub fn admin_block(&mut self, name: &str) -> bool {
        let Some(name) = Self::clean_name(name) else {
            return false;
        };
        let key = Self::normalized_name(&name);
        self.policy.block(&key);
        let affected: Vec<u64> = self
            .players
            .values()
            .filter(|p| Self::normalized_name(&p.profile.name) == key)
            .map(|p| p.profile.id)
            .collect();
        self.pending_disconnects.extend(affected);
        true
    }

    pub fn set_allowlist_only(&mut self, value: bool) {
        self.policy.allowlist_only = value;
    }

    /// Why nobody new gets in for now; empty: the door is open.
    pub fn set_paused(&mut self, why: &str) {
        self.policy.paused = why.to_string();
    }

    /// Bans, blocks and the allowlist.
    pub fn policy(&self) -> &NamePolicy {
        &self.policy
    }

    pub fn set_policy(&mut self, mut policy: NamePolicy) {
        let admins = std::mem::take(&mut policy.admins);
        let changed = admins != self.policy.admins;
        policy.admins = std::mem::take(&mut self.policy.admins);
        self.policy = policy;
        if changed {
            self.change_admins(|mine| *mine = admins);
        }
    }

    pub fn allowlist_only(&self) -> bool {
        self.policy.allowlist_only
    }

    pub fn allowed_name_count(&self) -> usize {
        self.policy.allowed.len()
    }

    pub fn blocked_name_count(&self) -> usize {
        self.policy.blocked.len()
    }

    #[cfg(test)]
    pub fn take_disconnects(&mut self) -> Vec<u64> {
        std::mem::take(&mut self.pending_disconnects)
    }

    /// Anti-cheat strikes and window. `strikes` 0 keeps every violation in the
    /// stats and log only; any higher value kicks on that count.
    pub fn set_ac(&mut self, strikes: u32, window_ms: u64) {
        self.ac_strikes = strikes;
        self.ac_window_ms = window_ms.max(1_000);
    }

    pub fn take_kicks(&mut self) -> Vec<(u64, String)> {
        std::mem::take(&mut self.pending_kicks)
    }

    fn queue_ac_kick(&mut self, player_id: u64, reason: &'static str) {
        self.stats.kicked += 1;
        warn!(player = player_id, "anti-cheat kick: {reason}");
        self.pending_kicks
            .push((player_id, format!("anti-cheat: {reason}")));
        if !self.pending_disconnects.contains(&player_id) {
            self.pending_disconnects.push(player_id);
        }
    }

    pub fn economy_grant(&mut self, player_id: u64, amount: i64) -> bool {
        if amount == 0 {
            return false;
        }
        let Some(player) = self.players.get_mut(&player_id) else {
            return false;
        };
        let Some(next) = player.profile.balance.checked_add(amount) else {
            return false;
        };
        player.profile.balance = next;
        true
    }

    pub fn economy_transfer(&mut self, from: u64, to: u64, amount: i64) -> bool {
        if from == to || amount <= 0 {
            return false;
        }
        let Some(balance) = self.players.get(&from).map(|p| p.profile.balance) else {
            return false;
        };
        if balance < amount || !self.players.contains_key(&to) {
            return false;
        }
        let Some(to_balance) = self.players.get(&to).map(|p| p.profile.balance) else {
            return false;
        };
        let Some(next_to) = to_balance.checked_add(amount) else {
            return false;
        };
        if let Some(player) = self.players.get_mut(&from) {
            player.profile.balance -= amount;
        }
        if let Some(player) = self.players.get_mut(&to) {
            player.profile.balance = next_to;
        }
        true
    }
}

pub fn level_for_xp(xp: u32) -> u16 {
    (1 + xp / XP_PER_LEVEL).min(100) as u16
}

/// Borrowed, read-only view used to build snapshots outside the core lock on
/// one or more worker threads. It stays `Sync`, so the network loop can build
/// every player's snapshot in parallel while holding the same read guard.
pub struct SnapshotSource<'a> {
    pub players: &'a IdMap<Player>,
    pub vehicles: &'a IdMap<Vehicle>,
    pub tick: u64,
    pub world: WorldSnapshot,
    pub view: StateLimits,
}

impl SnapshotSource<'_> {
    pub fn snapshot_for(&self, player_id: u64) -> Option<ServerSnapshot> {
        let now = now_ms();
        let player = self.players.get(&player_id)?;
        let origin = player.position;
        // At high population, keep each client's outgoing snapshot bounded so
        // the server can sustain the snapshot rate instead of serializing the
        // entire neighbourhood for every player.
        let (most_players, most_vehicles) = if self.players.len() > CROWDED_SERVER {
            (CROWDED_SNAPSHOT_PLAYERS, CROWDED_SNAPSHOT_VEHICLES)
        } else {
            (MAX_SNAPSHOT_PLAYERS, MAX_SNAPSHOT_VEHICLES)
        };
        let max_players = self.view.max_players.min(most_players);
        let max_vehicles = self.view.max_vehicles.min(most_vehicles);
        let own_vehicle = player.vehicle_id;
        let player_radius = self.view.player_radius * self.view.player_radius;
        let vehicle_radius = self.view.vehicle_radius * self.view.vehicle_radius;
        // The receiver, its own vehicle and everyone sharing that vehicle are
        // always in the snapshot: a passenger must never lose its driver to
        // the interest radius or the player cap.
        let pinned = |other: &Player| {
            other.profile.id == player_id || (own_vehicle != 0 && other.vehicle_id == own_vehicle)
        };
        // Keep references, not cloned snapshots. A dense group has hundreds of
        // players in range for every receiver; cloning all of them and then
        // dropping all but 32 name strings was a large part of the per-tick
        // cost above 1,000 players.
        let mut candidates: Vec<(f32, &Player)> = self
            .players
            .values()
            .filter(|other| pinned(other) || other.position.distance_sq(origin) <= player_radius)
            .map(|other| {
                let rank = if pinned(other) {
                    // Sort ahead of every real distance, including a crowd of
                    // players standing at exactly the same point as us.
                    f32::NEG_INFINITY
                } else {
                    other.position.distance_sq(origin)
                };
                (rank, other)
            })
            .collect();
        // Select the nearest `max_players` in linear time, then serialize only
        // that bounded set. The old full sort cloned every candidate first.
        if candidates.len() > max_players {
            candidates.select_nth_unstable_by(max_players, |a, b| a.0.total_cmp(&b.0));
            candidates.truncate(max_players);
        }
        candidates.sort_by(|a, b| a.0.total_cmp(&b.0));
        let players: Vec<PlayerSnapshot> = candidates
            .into_iter()
            .map(|(_, p)| p.snapshot_at(now))
            .collect();

        let mut candidates: Vec<(f32, &Vehicle)> = self
            .vehicles
            .values()
            .filter(|vehicle| {
                vehicle.id == own_vehicle || vehicle.position.distance_sq(origin) <= vehicle_radius
            })
            .map(|vehicle| {
                let rank = if vehicle.id == own_vehicle {
                    f32::NEG_INFINITY
                } else {
                    vehicle.position.distance_sq(origin)
                };
                (rank, vehicle)
            })
            .collect();
        if candidates.len() > max_vehicles {
            candidates.select_nth_unstable_by(max_vehicles, |a, b| a.0.total_cmp(&b.0));
            candidates.truncate(max_vehicles);
        }
        candidates.sort_by(|a, b| a.0.total_cmp(&b.0));
        let vehicles: Vec<VehicleSnapshot> = candidates
            .into_iter()
            .map(|(_, v)| v.snapshot_at(now))
            .collect();

        Some(ServerSnapshot {
            tick: self.tick,
            server_time_ms: now,
            players,
            vehicles,
            world: self.world,
        })
    }
}

// This crate and pnet-core each carry the same protocol 9 structs. These
// conversions are the one place where they meet.
fn to_core_vec(v: Vec3) -> core_protocol::Vec3 {
    core_protocol::Vec3::new(v.x, v.y, v.z)
}

fn to_core_world(w: WorldSnapshot) -> core_protocol::WorldSnapshot {
    core_protocol::WorldSnapshot {
        clock_seconds: w.clock_seconds,
        day: w.day,
        weather: w.weather,
        revision: w.revision,
    }
}

fn to_core_vehicle(v: VehicleSnapshot) -> core_protocol::VehicleSnapshot {
    core_protocol::VehicleSnapshot {
        id: v.id,
        model: v.model,
        position: to_core_vec(v.position),
        rotation: core_protocol::Quat {
            x: v.rotation.x,
            y: v.rotation.y,
            z: v.rotation.z,
            w: v.rotation.w,
        },
        velocity: to_core_vec(v.velocity),
        health: v.health,
        doors: v.doors,
        honk: v.honk,
        engine: v.engine,
        flags: v.flags,
        driver: v.driver,
        owner: v.owner,
        occupants: v
            .occupants
            .into_iter()
            .map(|o| core_protocol::SeatOccupant {
                seat: o.seat,
                player: o.player,
            })
            .collect(),
        seq: v.seq,
        age_ms: v.age_ms,
    }
}

fn to_core_npc(n: NpcSnapshot) -> core_protocol::NpcSnapshot {
    core_protocol::NpcSnapshot {
        id: n.id,
        kind: n.kind,
        model: n.model,
        owner: n.owner,
        position: to_core_vec(n.position),
        velocity: to_core_vec(n.velocity),
        yaw: n.yaw,
        pitch: n.pitch,
        flags: n.flags,
        vehicle: n.vehicle,
        seat: n.seat,
        age_ms: n.age_ms,
    }
}

/// The landing screen uses this exact placeholder ped position. It is not a
/// valid world spawn and must not anchor the server's movement envelope.
fn is_landing_placeholder(position: Vec3) -> bool {
    position.x.abs() < 0.01 && position.y.abs() < 0.01 && (position.z - 1.0).abs() < 0.01
}

/// Age of a state in milliseconds, saturated to u16 (never-updated = max).
fn age_ms(updated_ms: u64, at_ms: u64) -> u16 {
    if updated_ms == 0 {
        return u16::MAX;
    }
    at_ms.saturating_sub(updated_ms).min(u16::MAX as u64) as u16
}

/// Whether a stretch of time in which something is counted is through. Also when it began later than now: then the two times are of
/// different clocks, and it would not end for as long as they are apart.
fn window_over(at_ms: u64, start_ms: u64, window_ms: u64) -> bool {
    at_ms < start_ms || at_ms - start_ms >= window_ms
}

/// Milliseconds since 1970: what the clock on the wall said when this program started, and from there on by a clock that nobody sets.
/// The one on the wall is put back or ahead now and then. Until 0.16.0 everything here went by it: when Windows put a PC back by
/// 11.6 seconds, the second in which a player's packets are counted did not end for that long, and everybody on the server was thrown
/// out for "too many movement packets" (31 December 2026).
pub fn now_ms() -> u64 {
    static START: std::sync::OnceLock<(std::time::Instant, u64)> = std::sync::OnceLock::new();
    let (start, wall_ms) = START.get_or_init(|| {
        let wall = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
        (std::time::Instant::now(), wall.map(|d| d.as_millis() as u64).unwrap_or(0))
    });
    wall_ms + start.elapsed().as_millis() as u64
}

#[cfg(test)]
mod tests {
    use super::*;

    fn add_players(core: &mut Core, count: usize) -> Vec<u64> {
        (0..count)
            .map(|i| {
                let (id, _) = core.join(&format!("p{i}")).unwrap();
                let input = PlayerInput {
                    seq: 1,
                    position: Vec3::new((i % 25) as f32 * 20.0, 0.0, (i / 25) as f32 * 20.0),
                    velocity: Vec3::new(0.0, 0.0, 0.0),
                    yaw: 0.0,
                    pitch: 0.0,
                    health: 100.0,
                    armor: 0.0,
                    weapon: 1,
                    flags: 1,
                    vehicle_id: 0,
                    seat: 0,
                    character_hash: 0,
                    model: 0x6B13B6B43F959856,
                };
                assert!(core.apply_player_input(id, input));
                id
            })
            .collect()
    }

    /// The players of a zone time out together. Every one of them took a look
    /// at all the others (24 December 2026: 2.5 ms each with 15,000 of them).
    #[test]
    fn thousands_leave_together_and_their_npcs_go_on() {
        let mut core = Core::new("test", 0);
        let ids = add_players(&mut core, 6_000);
        let at = now_ms();
        let mut claimed = 0;
        for (i, id) in ids.iter().enumerate().take(600) {
            let claim = NpcClaim {
                key: 1,
                kind: NPC_KIND_PED,
                model: 0x1111 + i as u64,
                position: Vec3::new((i % 25) as f32 * 20.0 + 5.0, 0.0, (i / 25) as f32 * 20.0),
                yaw: 0.0,
                vehicle_key: 0,
                seat: 0,
            };
            claimed += core.npc_claim_at(*id, &[claim], at).iter().filter(|reply| reply.id != 0).count();
        }
        assert!(claimed > 20, "{claimed}");
        core.take_events();
        let (stays, leave) = ids.split_first().unwrap();
        let began = std::time::Instant::now();
        core.leave_many(leave);
        assert!(began.elapsed().as_millis() < 1_500, "{:?}", began.elapsed());
        assert_eq!(core.player_count(), 1);
        // Those near the one who stays are his now; nobody is near the others.
        let (mut his, mut gone) = (0, 0);
        for event in core.take_events() {
            match event {
                WorldEvent::NpcOwner { ids, owner } => {
                    assert_eq!(owner, *stays);
                    his += ids.len();
                }
                WorldEvent::NpcRemoved { ids, .. } => gone += ids.len(),
                _ => {}
            }
        }
        assert!(his > 0 && core.npc_count() < claimed, "{his} his, {gone} gone, {} of {claimed} left", core.npc_count());
        // Nobody left owns one: a second time costs and changes nothing.
        core.leave_many(leave);
        assert!(core.take_events().is_empty());
    }

    #[test]
    fn joins_are_capped_at_max_players() {
        let mut core = Core::new("test", 0);
        add_players(&mut core, MAX_PLAYERS);
        assert_eq!(core.player_count(), MAX_PLAYERS);
        assert_eq!(core.join("overflow"), Err(JoinError::Full));
    }

    #[test]
    fn only_server_named_admins_get_the_admin_flag() {
        let mut core = Core::new("test", 0);
        core.set_admins("Undisclosedstoner710, Nightwatch");
        assert_eq!(core.admin_names(), 2);

        let (admin_id, admin) = core.join("undisclosedstoner710").unwrap();
        assert!(admin.admin);
        let (player_id, player) = core.join("regular").unwrap();
        assert!(!player.admin);

        let Some(ServerMessage::Welcome { admin, peers, .. }) = core.welcome(admin_id) else {
            panic!("welcome was not built");
        };
        assert!(admin, "the admin's welcome carries the flag");
        assert!(peers.iter().any(|p| p.id == player_id && !p.admin));
        let Some(ServerMessage::Welcome { admin, .. }) = core.welcome(player_id) else {
            panic!("welcome was not built");
        };
        assert!(!admin, "a normal player's welcome does not");
    }

    #[test]
    fn welcome_peer_list_is_bounded() {
        let mut core = Core::new("test", 0);
        let ids = add_players(&mut core, MAX_PLAYERS);
        let Some(ServerMessage::Welcome { peers, .. }) = core.welcome(ids[0]) else {
            panic!("welcome was not built");
        };
        assert_eq!(peers.len(), MAX_WELCOME_PEERS);
        assert!(peers.iter().all(|p| p.id != ids[0]));
    }

    #[test]
    fn interest_snapshot_is_bounded() {
        let mut core = Core::new("test", 0);
        let ids = add_players(&mut core, 500);
        let snap = core.snapshot_for(ids[0]).unwrap();
        assert!(snap.players.len() <= MAX_SNAPSHOT_PLAYERS);
        assert!(snap.players.iter().any(|p| p.id == ids[0]));
    }

    /// `--radius`, `--entities`, `--vehicle-radius` and `--vehicles` hold for
    /// protocol 9 too; before, only protocol 10 looked at them.
    #[test]
    fn the_view_limits_hold_for_full_snapshots() {
        let mut core = Core::new("test", 0);
        let mut ids = Vec::new();
        for i in 0..20u32 {
            let (id, _) = core.join(&format!("p{i}")).unwrap();
            // One player every 20 m: 0, 20, 40 .. 380 m away from the first.
            core.players.get_mut(&id).unwrap().position = Vec3::new(i as f32 * 20.0, 0.0, 0.0);
            ids.push(id);
        }
        let seen = |core: &Core| core.snapshot_for(ids[0]).unwrap().players.len();
        // Without flags, what it always was: 350 m, so 0..=340 m.
        assert_eq!(seen(&core), 18);
        let mut view = core.view;
        view.player_radius = 100.0;
        core.set_view(view);
        assert_eq!(seen(&core), 6);
        view.max_players = 3;
        core.set_view(view);
        let snap = core.snapshot_for(ids[0]).unwrap();
        let nearest: Vec<u64> = snap.players.iter().map(|p| p.id).collect();
        assert_eq!(nearest, ids[..3]);
        // More than one protocol 9 frame can hold is cut to what it can.
        view.max_players = 5_000;
        view.player_radius = 10_000.0;
        core.set_view(view);
        for i in 20..100 {
            core.join(&format!("p{i}")).unwrap();
        }
        assert_eq!(seen(&core), MAX_SNAPSHOT_PLAYERS);
    }

    #[test]
    fn stale_player_input_is_ignored() {
        let mut core = Core::new("test", 0);
        let (id, _) = core.join("V").unwrap();
        let mut input = PlayerInput {
            seq: 2,
            position: Vec3::new(1.0, 0.0, 0.0),
            velocity: Vec3::new(0.0, 0.0, 0.0),
            yaw: 0.0,
            pitch: 0.0,
            health: 100.0,
            armor: 0.0,
            weapon: 1,
            flags: 1,
            vehicle_id: 0,
            seat: 0,
            character_hash: 0,
            model: 0x6B13B6B43F959856,
        };
        assert!(core.apply_player_input(id, input.clone()));
        input.seq = 1;
        input.position = Vec3::new(99.0, 0.0, 0.0);
        assert!(!core.apply_player_input(id, input));
        assert_eq!(core.snapshot_for(id).unwrap().players[0].position.x, 1.0);
    }

    #[test]
    fn vehicle_doors_and_honk_are_stateful() {
        let mut core = Core::new("test", 0);
        let ids = add_players(&mut core, 2);
        let vehicle = core.spawn_vehicle(1234, Vec3::new(0.0, 0.0, 0.0)).unwrap();
        assert!(core.enter_vehicle(ids[0], vehicle.id, 0).is_some());
        let door = core
            .vehicle_event(
                ids[0],
                ClientEvent::Door {
                    vehicle_id: vehicle.id,
                    doors: 0b0101,
                },
            )
            .unwrap();
        assert!(matches!(door, WorldEvent::VehicleDoor { doors: 5, .. }));
        let honk = core
            .vehicle_event(
                ids[0],
                ClientEvent::Honk {
                    vehicle_id: vehicle.id,
                    honk: true,
                },
            )
            .unwrap();
        assert!(matches!(honk, WorldEvent::VehicleHonk { honk: true, .. }));
        let snap = core.snapshot_for(ids[1]).unwrap();
        let v = snap.vehicles.iter().find(|v| v.id == vehicle.id).unwrap();
        assert_eq!(v.doors, 5);
        assert!(v.honk);
    }

    #[test]
    fn a_distant_vehicle_cannot_be_entered_remotely() {
        let mut core = Core::new("test", 0);
        let ids = add_players(&mut core, 1);
        let vehicle = core
            .spawn_vehicle(1234, Vec3::new(100.0, 0.0, 0.0))
            .unwrap();
        assert!(core.enter_vehicle(ids[0], vehicle.id, 0).is_none());
        assert_eq!(core.players_view()[0].vehicle_id, 0);
    }

    #[test]
    fn economy_rejects_overdraft() {
        let mut core = Core::new("test", 100);
        let ids = add_players(&mut core, 2);
        assert!(core.economy_transfer(ids[0], ids[1], 50));
        assert!(!core.economy_transfer(ids[0], ids[1], 500));
        assert_eq!(
            core.players_view()
                .iter()
                .find(|p| p.id == ids[1])
                .unwrap()
                .balance,
            150
        );
    }

    #[test]
    fn ban_blocks_rejoin_by_name() {
        let mut core = Core::new("test", 0);
        let (id, _) = core.join("Trouble").unwrap();
        assert!(core.admin_ban(id));
        assert_eq!(core.join("trouble"), Err(JoinError::Banned));
        let kicks = core.take_kicks();
        assert_eq!(kicks.len(), 1);
        assert!(kicks[0].1.contains("banned"));
    }

    #[test]
    fn an_online_name_cannot_be_impersonated() {
        let mut core = Core::new("test", 0);
        core.join("Unique").unwrap();
        assert_eq!(core.join("unique"), Err(JoinError::NameTaken));
    }

    fn test_input(seq: u32, x: f32, y: f32, z: f32) -> PlayerInput {
        PlayerInput {
            seq,
            position: Vec3::new(x, y, z),
            velocity: Vec3::new(0.0, 0.0, 0.0),
            yaw: 0.0,
            pitch: 0.0,
            health: 100.0,
            armor: 0.0,
            weapon: 1,
            flags: 1,
            vehicle_id: 0,
            seat: 0,
            character_hash: 7,
            model: 0x6B13B6B43F959856,
        }
    }

    #[test]
    fn landing_placeholder_does_not_block_the_world_spawn() {
        let mut core = Core::new("test", 0);
        let (id, _) = core.join("Spawner").unwrap();
        assert!(core.apply_player_input_at(id, test_input(1, 0.0, 0.0, 1.0), 1_000));
        assert!(core.apply_player_input_at(id, test_input(2, -2337.4, -5538.0, 2.9), 1_100));
        assert_eq!(
            core.snapshot_for(id).unwrap().players[0].position.x,
            -2337.4
        );
        assert_eq!(core.stats().rejected_movement, 0);
    }

    #[test]
    fn voice_targets_use_proximity() {
        let mut core = Core::new("test", 0);
        let (alice, _) = core.join("Alice").unwrap();
        let (bob, _) = core.join("Bob").unwrap();
        let (carol, _) = core.join("Carol").unwrap();
        assert!(core.apply_player_input_at(alice, test_input(1, 0.0, 0.0, 0.0), 1_000));
        assert!(core.apply_player_input_at(bob, test_input(1, 10.0, 0.0, 0.0), 1_000));
        assert!(core.apply_player_input_at(carol, test_input(1, 200.0, 0.0, 0.0), 1_000));
        let targets = core.voice_targets(alice, 60.0);
        assert!(targets.contains(&bob));
        assert!(!targets.contains(&carol));
        assert!(!targets.contains(&alice));
        assert!(core.voice_targets(carol, 60.0).is_empty());
        assert!(core.voice_targets(alice, 0.0).is_empty());
        assert!(core.voice_targets(alice, -10.0).is_empty());
    }

    #[test]
    fn teleport_between_packets_is_rejected() {
        let mut core = Core::new("test", 0);
        let (id, _) = core.join("Runner").unwrap();
        assert!(core.apply_player_input_at(id, test_input(1, 0.0, 0.0, 0.0), 1_000));
        assert!(!core.apply_player_input_at(id, test_input(2, 500.0, 0.0, 0.0), 1_100));
        assert_eq!(core.stats().rejected_movement, 1);
        assert_eq!(core.snapshot_for(id).unwrap().players[0].position.x, 0.0);
    }

    #[test]
    fn forged_vehicle_flags_do_not_unlock_vehicle_speed() {
        let mut core = Core::new("test", 0);
        let (id, _) = core.join("Runner").unwrap();
        assert!(core.apply_player_input_at(id, test_input(1, 0.0, 0.0, 0.0), 1_000));
        let mut forged = test_input(2, 50.0, 0.0, 0.0);
        forged.flags = 32;
        forged.vehicle_id = 999;
        assert!(!core.apply_player_input_at(id, forged, 2_000));
        assert_eq!(core.stats().rejected_movement, 1);
    }

    #[test]
    fn anti_cheat_pitch_violations_kick() {
        let mut core = Core::new("test", 0);
        core.set_ac(3, 60_000);
        let (id, _) = core.join("Cheater").unwrap();
        assert!(core.apply_player_input_at(id, test_input(1, 0.0, 0.0, 0.0), 1_000));
        for seq in 2..=4 {
            let mut bad = test_input(seq, 0.0, 0.0, 0.0);
            bad.pitch = 200.0;
            assert!(!core.apply_player_input_at(id, bad, 1_000 + u64::from(seq) * 50));
        }
        assert_eq!(core.stats().rejected_pitch, 3);
        assert_eq!(core.stats().kicked, 1);
        assert_eq!(core.take_disconnects(), vec![id]);
        let kicks = core.take_kicks();
        assert_eq!(kicks.len(), 1);
        assert_eq!(kicks[0].0, id);
        assert!(kicks[0].1.contains("anti-cheat"));
    }

    /// Warps `jumps` times, one every `every_ms`, each held by the game for a second.
    fn warp_around(core: &mut Core, id: u64, jumps: usize, every_ms: u64) {
        // The first position starts the spawn grace; the warps start after it.
        let mut t = 1_000;
        let mut seq = 1;
        assert!(core.apply_player_input_at(id, test_input(seq, 0.0, 0.0, 0.0), t));
        t += SPAWN_WARP_GRACE_MS;
        for jump in 0..jumps {
            let x = 1_000.0 * (jump + 1) as f32;
            for _ in 0..8 {
                t += 150;
                seq += 1;
                core.apply_player_input_at(id, test_input(seq, x, 0.0, 0.0), t);
            }
            t += every_ms.saturating_sub(1_200);
        }
    }

    #[test]
    fn anti_cheat_teleport_spam_kicks() {
        let mut core = Core::new("test", 0);
        core.set_ac(5, 60_000);
        let (id, _) = core.join("Teleporter").unwrap();
        warp_around(&mut core, id, 15, 1_500);
        assert_eq!(core.stats().rejected_teleport, 15);
        assert_eq!(core.stats().kicked, 1);
        let kicks = core.take_kicks();
        assert_eq!(kicks.len(), 1);
        assert_eq!(kicks[0].0, id);
        assert!(kicks[0].1.contains("teleport"));
    }

    /// 0.10.9: a client whose game runs its story scripts is moved across the map several times a minute.
    #[test]
    fn story_script_warps_do_not_kick() {
        let mut core = Core::new("test", 0);
        core.set_ac(5, 60_000);
        let (id, _) = core.join("Story").unwrap();
        warp_around(&mut core, id, 40, 6_000);
        assert_eq!(core.stats().rejected_teleport, 40);
        assert_eq!(core.stats().kicked, 0);
        assert!(core.take_kicks().is_empty());
        // The position still follows the game.
        assert_eq!(core.players[&id].position.x, 40_000.0);
    }

    /// The load of a story scene right after the join is not counted at all.
    #[test]
    fn warps_while_the_game_places_the_player_do_not_count() {
        let mut core = Core::new("test", 0);
        core.set_ac(1, 60_000);
        let (id, _) = core.join("Loading").unwrap();
        let mut t = 1_000;
        let mut seq = 1;
        core.apply_player_input_at(id, test_input(seq, 0.0, 0.0, 0.0), t);
        for jump in 1..=5 {
            for _ in 0..8 {
                t += 150;
                seq += 1;
                core.apply_player_input_at(id, test_input(seq, 1_000.0 * jump as f32, 0.0, 0.0), t);
            }
        }
        assert_eq!(core.stats().rejected_teleport, 5);
        assert_eq!(core.stats().kicked, 0);
    }

    /// Sixty packets a second, and the clock of the PC is put back in the middle of it: nobody is thrown out for that.
    #[test]
    fn a_clock_that_is_put_back_throws_nobody_out() {
        let mut core = Core::new("test", 0);
        core.set_ac(3, 10_000);
        let (id, _) = core.join("Patient").unwrap();
        let mut seq = 0;
        for (from, seconds) in [(60_000u64, 5u64), (53_400, 30), (200_000, 5)] {
            for step in 0..seconds * 60 {
                seq += 1;
                core.apply_player_input_at(id, test_input(seq, 0.0, 0.0, 0.0), from + step * 1_000 / 60);
            }
        }
        assert_eq!(core.stats().rejected_rate, 0);
        assert!(core.take_kicks().is_empty());
    }

    /// The server's own clock: ahead by as much as has gone by, whatever becomes of the one on the wall.
    #[test]
    fn the_servers_clock_only_runs_on() {
        let (from, at) = (now_ms(), std::time::Instant::now());
        let mut last = from;
        while at.elapsed().as_millis() < 120 {
            let now = now_ms();
            assert!(now >= last);
            last = now;
        }
        assert!((last - from).abs_diff(120) < 20, "{} ms instead of 120", last - from);
        assert!(from > 1_700_000_000_000, "since 1970");
    }

    #[test]
    fn anti_cheat_rate_limit_rejects_a_burst() {
        let mut core = Core::new("test", 0);
        let (id, _) = core.join("Spammer").unwrap();
        for seq in 1..=MAX_INPUTS_PER_SECOND {
            assert!(core.apply_player_input_at(id, test_input(seq, 0.0, 0.0, 0.0), 1_000));
        }
        assert!(!core.apply_player_input_at(
            id,
            test_input(MAX_INPUTS_PER_SECOND + 1, 0.0, 0.0, 0.0),
            1_000
        ));
        assert_eq!(core.stats().rejected_rate, 1);
    }

    #[test]
    fn anti_cheat_velocity_is_clamped() {
        let mut core = Core::new("test", 0);
        let (id, _) = core.join("Rocket").unwrap();
        let mut fast = test_input(1, 0.0, 0.0, 0.0);
        fast.velocity = Vec3::new(5_000.0, 0.0, 500.0);
        assert!(core.apply_player_input_at(id, fast, 1_000));
        assert_eq!(core.stats().rejected_velocity, 1);
        let velocity = core.snapshot_for(id).unwrap().players[0].velocity;
        assert!(velocity.x <= MAX_FOOT_SPEED);
        assert!(velocity.z <= MAX_FOOT_VERTICAL_SPEED);
    }

    /// Run over at full speed: he flies faster than the envelope for a second.
    /// That clamps what the others see, and is no reason to kick him.
    #[test]
    fn anti_cheat_does_not_kick_who_was_run_over() {
        let mut core = Core::new("test", 0);
        core.set_ac(3, 10_000);
        let (id, _) = core.join("Pedestrian").unwrap();
        let thrown = |core: &mut Core, seq: u32, flags: u32| {
            let mut input = test_input(seq, 0.0, 0.0, 0.0);
            input.velocity = Vec3::new(45.0, 0.0, 12.0);
            input.flags = flags;
            core.apply_player_input_at(id, input, 1_000 + 33 * u64::from(seq));
        };
        for seq in 1..=30 {
            thrown(&mut core, seq, if seq < 15 { FLAG_RAGDOLL } else { FLAG_DEAD });
        }
        assert_eq!(core.stats().rejected_velocity, 0);
        assert_eq!(core.stats().kicked, 0);
        assert!(core.take_kicks().is_empty());
        let velocity = core.snapshot_for(id).unwrap().players[0].velocity;
        assert!(velocity.x < MAX_FOOT_SPEED + 0.1);
        for seq in 31..=34 {
            thrown(&mut core, seq, 0);
        }
        assert_eq!(core.take_kicks().len(), 1);
    }

    #[test]
    fn companion_chat_is_shared_and_capped() {
        let mut core = Core::new("test", 0);
        let entry = core
            .companion_chat_post("Companion", "  hello  ")
            .expect("valid companion chat");
        assert_eq!(entry.text, "hello");
        assert!(!entry.from_game);
        for (name, shown) in [("SERVER", "SERVER (web)"), (" Broadcast ", "Broadcast (web)"), ("Serverina", "Serverina")] {
            assert_eq!(Core::clean_companion_name(name).as_deref(), Some(shown), "nobody writes as the server");
        }
        assert_eq!(core.companion_chat_since(0).len(), 1);
        let events = core.take_events();
        assert!(matches!(
            events.as_slice(),
            [WorldEvent::Chat { from: 0, name, text }]
                if name == "Companion" && text == "hello"
        ));
        for i in 0..(MAX_COMPANION_CHAT + 5) {
            assert!(core
                .companion_chat_post("Companion", &format!("message {i}"))
                .is_some());
        }
        assert_eq!(core.companion_chat.len(), MAX_COMPANION_CHAT);
        assert_eq!(core.companion_chat_since(0).len(), COMPANION_CHAT_INITIAL);
    }

    #[test]
    fn chat_is_rate_limited() {
        let mut core = Core::new("test", 0);
        let (id, _) = core.join("Chatty").unwrap();
        for i in 0..MAX_CHAT_PER_WINDOW {
            assert!(core
                .vehicle_event_at(
                    id,
                    ClientEvent::Chat {
                        text: format!("hello {i}")
                    },
                    1_000
                )
                .is_some());
        }
        assert!(core
            .vehicle_event_at(
                id,
                ClientEvent::Chat {
                    text: "too fast".into()
                },
                1_000
            )
            .is_none());
        assert_eq!(core.stats().rejected_chat, 1);
        assert!(core
            .vehicle_event_at(
                id,
                ClientEvent::Chat {
                    text: "later".into()
                },
                2_001
            )
            .is_some());
        let mirrored = core.companion_chat_since(0);
        assert!(mirrored
            .iter()
            .any(|entry| entry.from_game && entry.name == "Chatty" && entry.text == "later"));
    }

    #[test]
    fn progression_and_balance_survive_a_restart() {
        let path = std::env::temp_dir().join(format!(
            "pnet-progression-test-{}.json",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        let mut core = Core::new("test", 100);
        core.load_progression(&path).unwrap();
        let (id, _) = core.join("Persistent").unwrap();
        let mut seq = 1;
        for step in 1..=60 {
            assert!(core.apply_player_input_at(
                id,
                test_input(seq, step as f32 * 0.5, 0.0, 0.0),
                1_000 + u64::from(seq) * 200
            ));
            seq += 1;
        }
        let before = core.snapshot_for(id).unwrap().players[0].xp;
        assert!(before > 0);
        core.save_progression().unwrap();
        let mut restarted = Core::new("test", 0);
        restarted.load_progression(&path).unwrap();
        let (_, profile) = restarted.join("Persistent").unwrap();
        assert_eq!(profile.xp, before);
        assert_eq!(profile.level, level_for_xp(before));
        assert_eq!(profile.balance, 100);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn world_clock_advances_at_thirty_x_and_wraps() {
        let mut core = Core::new("test", 0);
        core.advance_world(1_000);
        core.advance_world(2_000);
        assert_eq!(core.world_snapshot().clock_seconds, 12 * 3600 + 30);
        assert!(core.set_world_time(23, 59));
        core.advance_world(3_000);
        core.advance_world(4_000);
        let world = core.world_snapshot();
        assert_eq!(world.clock_seconds, 0);
        assert_eq!(world.day, 1);
    }

    /// What an admin holds stays, whatever he sets meanwhile, until he lets go.
    #[test]
    fn a_held_clock_stands_and_a_held_weather_stays() {
        let mut core = Core::new("test", 0);
        core.advance_world(1_000);
        assert!(core.set_world_weather(6));
        core.hold_world(WorldHold { clock: true, weather: true });
        assert!(core.set_world_time(3, 30));
        for second in 2..600u64 {
            core.advance_world(second * 1_000);
        }
        let world = core.world_snapshot();
        assert_eq!((world.clock_seconds, world.weather), (3 * 3600 + 30 * 60, 6));
        core.hold_world(WorldHold { clock: false, weather: true });
        for second in 600..1_200u64 {
            core.advance_world(second * 1_000);
        }
        let world = core.world_snapshot();
        assert_eq!((world.clock_seconds, world.weather), (3 * 3600 + 30 * 60 + 600 * 30, 6));
        // Let go: the schedule of that hour.
        core.hold_world(WorldHold::default());
        core.advance_world(1_201_000);
        let world = core.world_snapshot();
        let block = u64::from(world.clock_seconds) / WEATHER_BLOCK_SECONDS as u64;
        assert_eq!(world.weather, weather_for_block(world.day, block));
    }

    /// The F4 menu's tools teleport and fly: an admin is where his game says,
    /// at once, however often. Anybody else is held, and kicked in the end.
    #[test]
    fn an_admin_may_teleport_and_a_player_may_not() {
        let mut core = Core::new("test", 0);
        core.set_admins("Admin");
        core.set_ac(5, 60_000);
        let (admin, _) = core.join("Admin").unwrap();
        let (player, _) = core.join("Player").unwrap();
        warp_around(&mut core, admin, 15, 1_500);
        let stats = core.stats();
        assert_eq!((stats.kicked, stats.rejected_teleport, stats.rejected_movement), (0, 0, 0));
        warp_around(&mut core, player, 15, 1_500);
        assert_eq!(core.stats().kicked, 1);
        assert_eq!(core.take_kicks()[0].0, player);
        // With the first word of his game he is there, not after a while.
        assert!(core.apply_player_input_at(admin, test_input(90_000, -4_000.0, 10.0, 10.0), 900_000));
        assert_eq!(core.players[&admin].position.x, -4_000.0);
    }

    /// A player an admin takes somewhere is there at once, once.
    #[test]
    fn a_player_an_admin_brings_is_there_at_once() {
        let mut core = Core::new("test", 0);
        let (player, _) = core.join("Player").unwrap();
        assert!(core.apply_player_input_at(player, test_input(1, 10.0, 10.0, 10.0), 1_000));
        assert!(!core.apply_player_input_at(player, test_input(2, 2_000.0, 10.0, 10.0), 1_100));
        assert!(core.apply_player_input_at(player, test_input(3, 10.5, 10.0, 10.0), 1_200));
        assert!(core.expect_at(player, Vec3::new(2_000.0, 10.0, 10.0), 1_200));
        // Until his game has him there he is where he was.
        assert!(core.apply_player_input_at(player, test_input(4, 11.0, 10.0, 10.0), 1_300));
        assert!(core.apply_player_input_at(player, test_input(5, 2_010.0, 12.0, 10.0), 3_000));
        assert_eq!(core.players[&player].position.x, 2_010.0);
        // Once: the way back is a jump like any other.
        assert!(!core.apply_player_input_at(player, test_input(6, 11.0, 10.0, 10.0), 3_100));
        assert!(!core.expect_at(99, Vec3::new(0.0, 0.0, 0.0), 1_200));
    }

    /// For everybody, his own, and never more than he wants to keep.
    #[test]
    fn what_an_admin_spawns_is_his_and_goes() {
        let mut core = Core::new("test", 0);
        let (admin, _) = core.join("Admin").unwrap();
        let (guest, _) = core.join("Guest").unwrap();
        assert!(core.apply_player_input_at(admin, test_input(1, 0.0, 0.0, 0.0), 1_000));
        assert!(core.apply_player_input_at(guest, test_input(1, 4.0, 0.0, 0.0), 1_000));
        let put = |core: &mut Core, x: f32, keep: bool| {
            core.admin_spawn_vehicle(admin, 77, Vec3::new(x, 0.0, 0.0), 90.0, keep, 1_000).map(|vehicle| vehicle.id)
        };
        let first = put(&mut core, 5.0, false).unwrap();
        let seen = core.snapshot_for(guest).unwrap().vehicles;
        let car = seen.iter().find(|vehicle| vehicle.id == first).expect("the guest sees it");
        assert_eq!((car.owner, car.model), (admin, 77));
        assert!((car.rotation.z - 0.5f32.sqrt()).abs() < 1e-4 && (car.rotation.w - 0.5f32.sqrt()).abs() < 1e-4);
        assert!(core.take_events().iter().any(|event| matches!(event, WorldEvent::VehicleSpawned { vehicle } if vehicle.id == first)));
        // The next one replaces it, unless he keeps it; one somebody sits in stays anyway.
        let second = put(&mut core, 6.0, false).unwrap();
        assert!(!core.vehicles.contains_key(&first));
        assert!(core.enter_vehicle_at(guest, second, 0, 1_100).is_ok());
        let third = put(&mut core, 8.0, false).unwrap();
        let fourth = put(&mut core, 12.0, true).unwrap();
        assert!([second, third, fourth].iter().all(|id| core.vehicles.contains_key(id)));
        assert_eq!(core.admin_tidy_vehicles(admin, 1_200), 2);
        assert!(core.vehicles.contains_key(&second));
        // Nobody needs it any more: gone like any other after ten minutes.
        assert!(core.exit_vehicle_at(guest, 1_300).is_some());
        core.sweep_vehicles(1_300 + CLAIMED_IDLE_DESPAWN_MS + 1);
        assert!(!core.vehicles.contains_key(&second));
        assert!(core.admin_spawn_vehicle(admin, 0, Vec3::new(0.0, 0.0, 0.0), 0.0, true, 1).is_none());
        assert!(core.admin_spawn_vehicle(admin, 7, Vec3::new(f32::NAN, 0.0, 0.0), 0.0, true, 1).is_none());
    }

    #[test]
    fn manual_weather_holds_for_its_hour_then_resumes_schedule() {
        let mut core = Core::new("test", 0);
        core.advance_world(1_000);
        assert!(core.set_world_weather(5));
        let revision = core.world_snapshot().revision;
        core.advance_world(2_000);
        assert_eq!(core.world_snapshot().weather, 5);
        assert!(core.world_snapshot().revision >= revision);
        assert!(core.set_world_time(12, 59));
        core.advance_world(3_000);
        core.advance_world(4_000);
        let world = core.world_snapshot();
        assert_eq!(world.clock_seconds, 13 * 3600);
        assert_eq!(world.weather, weather_for_block(0, 13));
    }

    #[test]
    fn a_name_is_free_again_after_its_player_left() {
        let mut core = Core::new("test", 0);
        let (first, _) = core.join("Alpha").unwrap();
        assert!(matches!(core.join(" alpha "), Err(JoinError::NameTaken)));
        core.leave(first);
        core.leave(first);
        let (second, _) = core.join("ALPHA").unwrap();
        assert_ne!(first, second);
        assert_eq!(core.online_names.len(), core.players.len());
        core.leave(second);
        assert!(core.online_names.is_empty());
    }

    /// Thousands join in the same seconds after a restart.
    #[test]
    fn joining_does_not_get_slower_with_the_players_online() {
        let mut core = Core::new("test", 0);
        let mut batch = |from: usize, to: usize| {
            let started = std::time::Instant::now();
            for n in from..to {
                core.join(&format!("bot-{n}")).unwrap();
            }
            started.elapsed()
        };
        let first = batch(0, 2_000);
        batch(2_000, 6_000);
        let last = batch(6_000, 8_000);
        println!("2,000 joins: {first:?} on an empty server, {last:?} with 6,000 online");
        assert!(last < first * 6 + std::time::Duration::from_millis(50), "{first:?} then {last:?}");
    }

    #[test]
    fn weather_set_just_before_the_hour_still_holds_for_an_hour() {
        let mut core = Core::new("test", 0);
        core.advance_world(1);
        core.set_world_time(13, 59);
        let set = (weather_for_block(core.world_snapshot().day, 14) + 1) % WEATHER_NAMES.len() as u8;
        core.set_world_weather(set);
        // 30 world seconds a second: 100 s is 50 minutes there, 130 s is 65.
        for second in 1..=100 {
            core.advance_world(1 + second * 1_000);
            assert_eq!(core.world_snapshot().weather, set, "after {second} s");
        }
        for second in 101..=130 {
            core.advance_world(1 + second * 1_000);
        }
        let world = core.world_snapshot();
        assert_eq!(world.weather, weather_for_block(world.day, u64::from(world.clock_seconds) / 3_600));
    }

    #[test]
    fn setting_time_clears_weather_override_to_the_new_hour() {
        let mut core = Core::new("test", 0);
        assert!(core.set_world_weather(5));
        assert!(core.set_world_time(18, 30));
        let world = core.world_snapshot();
        assert_eq!(world.weather, weather_for_block(0, 18));
    }

    #[test]
    fn world_snapshot_is_identical_for_every_player() {
        let mut core = Core::new("test", 0);
        let (a, _) = core.join("Alpha").unwrap();
        let (b, _) = core.join("Beta").unwrap();
        assert_eq!(
            core.snapshot_for(a).unwrap().world,
            core.snapshot_for(b).unwrap().world
        );
    }
    // ---- Vehicle and movement regression tests (protocol 5) ----

    fn vehicle_input(
        seq: u32,
        vehicle_id: u64,
        x: f32,
        y: f32,
        z: f32,
        speed: f32,
    ) -> VehicleInput {
        VehicleInput {
            seq,
            vehicle_id,
            position: Vec3::new(x, y, z),
            rotation: Quat::IDENTITY,
            velocity: Vec3::new(0.0, speed, 0.0),
            health: 1000.0,
            doors: 0,
            honk: false,
            engine: true,
            flags: 0,
        }
    }

    fn claim(core: &mut Core, id: u64, token: u32, x: f32, y: f32, seat: u8, at: u64) -> u64 {
        let outcome = core.client_event_at(
            id,
            ClientEvent::ClaimVehicle {
                claim: token,
                model: 0x65A4_6D35_B8A9_CFAD,
                position: Vec3::new(x, y, 0.0),
                rotation: Quat::IDENTITY,
                seat,
                npc: 0,
            },
            at,
        );
        outcome
            .reply
            .iter()
            .find_map(|event| match event {
                WorldEvent::VehicleClaimed {
                    vehicle_id, claim, ..
                } if *claim == token => Some(*vehicle_id),
                _ => None,
            })
            .unwrap_or_else(|| panic!("claim refused: {:?}", outcome.reply))
    }

    /// The bug: a player driving an ambient car at highway speed was frozen by
    /// the on-foot envelope and the client then teleported them out of the car.
    #[test]
    fn driving_a_claimed_vehicle_fast_is_accepted_every_packet() {
        let mut core = Core::new("test", 0);
        let (id, _) = core.join("Driver").unwrap();
        assert!(core.apply_player_input_at(id, test_input(1, 0.0, 0.0, 0.0), 1_000));
        let vehicle = claim(&mut core, id, 7, 1.0, 0.0, 0, 1_050);
        let mut seq = 1;
        // 30 Hz, accelerating to 95 m/s (342 km/h) over ~20 seconds.
        let mut y = 0.0f32;
        let mut t = 1_050u64;
        for step in 0..600 {
            let speed = (step as f32 * 0.16).min(95.0);
            y += speed / 30.0;
            t += 33;
            seq += 1;
            assert!(
                core.apply_player_input_at(id, test_input(seq, 1.0, y, 0.0), t),
                "player packet {step} refused at {speed} m/s"
            );
            assert!(
                core.apply_vehicle_input_at(id, vehicle_input(seq, vehicle, 1.0, y, 0.0, speed), t),
                "vehicle packet {step} refused"
            );
        }
        assert_eq!(core.stats().rejected_movement, 0);
        assert_eq!(core.stats().rejected_vehicle, 0);
        let snap = core.snapshot_for(id).unwrap();
        assert!((snap.players[0].position.y - y).abs() < 0.01);
        assert_eq!(snap.players[0].vehicle_id, vehicle);
    }

    /// A streaming hitch at speed used to cause a permanent freeze because the
    /// window was capped at one second and refused packets never re-anchored.
    #[test]
    fn a_two_second_hitch_at_speed_does_not_freeze_the_driver() {
        let mut core = Core::new("test", 0);
        let (id, _) = core.join("Hitch").unwrap();
        assert!(core.apply_player_input_at(id, test_input(1, 0.0, 0.0, 0.0), 1_000));
        let vehicle = claim(&mut core, id, 1, 0.0, 1.0, 0, 1_010);
        assert!(core.apply_player_input_at(id, test_input(2, 0.0, 2.0, 0.0), 1_040));
        // 2.2 s with no packets at 70 m/s: 154 m between two packets.
        assert!(core.apply_player_input_at(id, test_input(3, 0.0, 156.0, 0.0), 3_240));
        assert!(core.apply_vehicle_input_at(
            id,
            vehicle_input(3, vehicle, 0.0, 156.0, 0.0, 70.0),
            3_240
        ));
        assert_eq!(core.stats().rejected_movement, 0);
    }

    #[test]
    fn bunched_packets_at_speed_are_not_refused() {
        let mut core = Core::new("test", 0);
        let (id, _) = core.join("Burst").unwrap();
        assert!(core.apply_player_input_at(id, test_input(1, 0.0, 0.0, 0.0), 1_000));
        let _vehicle = claim(&mut core, id, 1, 0.0, 0.0, 0, 1_000);
        // Five packets of 100 m/s motion all arrive in the same server poll.
        let mut seq = 1;
        for step in 1..=5 {
            seq += 1;
            assert!(core.apply_player_input_at(
                id,
                test_input(seq, 0.0, step as f32 * 3.3, 0.0),
                1_200
            ));
        }
        assert_eq!(core.stats().rejected_movement, 0);
    }

    /// A respawn or story teleport is refused at first, then re-anchors once
    /// the client keeps reporting a consistent new track.
    #[test]
    fn a_consistent_warp_reanchors_instead_of_freezing() {
        let mut core = Core::new("test", 0);
        let (id, _) = core.join("Respawn").unwrap();
        assert!(core.apply_player_input_at(id, test_input(1, 0.0, 0.0, 0.0), 1_000));
        let mut seq = 1;
        let mut t = 1_000;
        let mut accepted_at = None;
        for step in 0..40 {
            seq += 1;
            t += 50;
            let x = 2_000.0 + step as f32 * 0.07;
            if core.apply_player_input_at(id, test_input(seq, x, 0.0, 0.0), t) {
                accepted_at = Some(t);
                break;
            }
        }
        let accepted_at = accepted_at.expect("a consistent warp never re-anchored");
        assert!(accepted_at - 1_000 >= RESYNC_MIN_MS);
        assert!(
            accepted_at - 1_000 <= 1_500,
            "re-anchor took {} ms",
            accepted_at - 1_000
        );
        assert_eq!(core.stats().resynced_movement, 1);
        assert!(core.snapshot_for(id).unwrap().players[0].position.x >= 2_000.0);
        // Ordinary movement continues from the new anchor.
        seq += 1;
        assert!(core.apply_player_input_at(
            id,
            test_input(seq, 2_001.0, 0.0, 0.0),
            accepted_at + 50
        ));
    }

    #[test]
    fn a_single_teleport_spike_is_still_refused() {
        let mut core = Core::new("test", 0);
        let (id, _) = core.join("Spike").unwrap();
        assert!(core.apply_player_input_at(id, test_input(1, 0.0, 0.0, 0.0), 1_000));
        assert!(!core.apply_player_input_at(id, test_input(2, 900.0, 0.0, 0.0), 1_050));
        assert!(core.apply_player_input_at(id, test_input(3, 1.0, 0.0, 0.0), 1_100));
        // Alternating junk never builds a consistent track.
        let mut seq = 3;
        for step in 0..30 {
            seq += 1;
            let x = if step % 2 == 0 { 5_000.0 } else { -5_000.0 };
            assert!(!core.apply_player_input_at(
                id,
                test_input(seq, x, 0.0, 0.0),
                1_150 + step * 50
            ));
        }
        assert_eq!(core.stats().resynced_movement, 0);
    }

    #[test]
    fn falling_from_a_roof_is_not_a_teleport() {
        let mut core = Core::new("test", 0);
        let (id, _) = core.join("Faller").unwrap();
        assert!(core.apply_player_input_at(id, test_input(1, 0.0, 0.0, 80.0), 1_000));
        let mut z = 80.0f32;
        let mut v = 0.0f32;
        let mut seq = 1;
        for step in 0..60 {
            v = (v + 9.8 / 30.0).min(55.0);
            z = (z - v / 30.0).max(0.0);
            seq += 1;
            assert!(core.apply_player_input_at(
                id,
                test_input(seq, 0.0, 0.0, z),
                1_000 + 33 * (step + 1)
            ));
        }
        assert_eq!(core.stats().rejected_movement, 0);
    }

    /// A drives for a long time and gets out, B takes the wheel: the car goes on
    /// with B's first state, whatever number it has.
    #[test]
    fn a_car_follows_its_new_driver_at_once() {
        let mut core = Core::new("test", 0);
        let (a, _) = core.join("A").unwrap();
        let (b, _) = core.join("B").unwrap();
        for id in [a, b] {
            assert!(core.apply_player_input_at(id, test_input(1, 0.0, 0.0, 0.0), 1_000));
        }
        let car = claim(&mut core, a, 3, 0.5, 0.0, 0, 1_100);
        assert!(core.apply_vehicle_input_at(a, vehicle_input(18_000, car, 0.5, 0.2, 0.0, 1.0), 1_200));
        assert!(!core.apply_vehicle_input_at(a, vehicle_input(17_999, car, 0.5, 0.3, 0.0, 1.0), 1_230), "an old one");
        core.client_event_at(a, ClientEvent::ExitVehicle, 1_300);
        core.client_event_at(b, ClientEvent::EnterVehicle { vehicle_id: car, seat: 0 }, 1_400);
        assert!(core.apply_vehicle_input_at(b, vehicle_input(1, car, 0.5, 0.6, 0.0, 1.0), 1_500));
        assert!(!core.apply_vehicle_input_at(a, vehicle_input(18_001, car, 0.5, 0.7, 0.0, 1.0), 1_530), "he is out");
        let shown = core.snapshot_for(a).unwrap().vehicles.into_iter().find(|v| v.id == car).unwrap();
        assert_eq!((shown.driver, shown.position.y), (b, 0.6));
    }

    /// Clients number their states by a clock (0.4.0): any number may be the
    /// first, and the clock goes round.
    #[test]
    fn the_numbers_of_a_clock_go_round() {
        let mut core = Core::new("test", 0);
        let (id, _) = core.join("Clock").unwrap();
        assert!(core.apply_player_input_at(id, test_input(u32::MAX - 5, 0.0, 0.0, 0.0), 1_000));
        assert!(!core.apply_player_input_at(id, test_input(u32::MAX - 6, 0.0, 0.0, 0.0), 1_020));
        assert!(core.apply_player_input_at(id, test_input(11, 0.1, 0.0, 0.0), 1_033));
        assert!(!core.apply_player_input_at(id, test_input(u32::MAX, 0.1, 0.0, 0.0), 1_040));
        assert!(core.apply_player_input_at(id, test_input(28, 0.2, 0.0, 0.0), 1_066));
    }

    #[test]
    fn passengers_take_distinct_seats_and_a_taken_seat_is_refused_with_a_reason() {
        let mut core = Core::new("test", 0);
        let (driver, _) = core.join("Driver").unwrap();
        let (bob, _) = core.join("Bob").unwrap();
        let (carol, _) = core.join("Carol").unwrap();
        for (seq, (id, x)) in [(driver, 0.0), (bob, 2.0), (carol, 3.0)]
            .into_iter()
            .enumerate()
        {
            assert!(core.apply_player_input_at(id, test_input(seq as u32 + 1, x, 0.0, 0.0), 1_000));
        }
        let vehicle = claim(&mut core, driver, 3, 0.5, 0.0, 0, 1_100);
        let ok = core.client_event_at(
            bob,
            ClientEvent::EnterVehicle {
                vehicle_id: vehicle,
                seat: 1,
            },
            1_200,
        );
        assert!(ok.reply.is_empty());
        assert!(matches!(
            ok.broadcast.last(),
            Some(WorldEvent::VehicleEntered { seat: 1, .. })
        ));
        let refused = core.client_event_at(
            carol,
            ClientEvent::EnterVehicle {
                vehicle_id: vehicle,
                seat: 1,
            },
            1_250,
        );
        assert!(refused.broadcast.is_empty());
        match refused.reply.first() {
            Some(WorldEvent::VehicleEnterRejected {
                reason, seat: 1, ..
            }) => assert!(reason.contains("Bob"), "{reason}"),
            other => panic!("expected a rejection, got {other:?}"),
        }
        let ok = core.client_event_at(
            carol,
            ClientEvent::EnterVehicle {
                vehicle_id: vehicle,
                seat: 2,
            },
            1_300,
        );
        assert!(ok.reply.is_empty());
        let snap = core.snapshot_for(carol).unwrap();
        let v = snap.vehicles.iter().find(|v| v.id == vehicle).unwrap();
        assert_eq!(v.driver, driver);
        let mut seats: Vec<(u8, u64)> = v.occupants.iter().map(|o| (o.seat, o.player)).collect();
        seats.sort();
        assert_eq!(seats, vec![(0, driver), (1, bob), (2, carol)]);
        assert_eq!(snap.players.iter().find(|p| p.id == bob).unwrap().seat, 1);
        assert_eq!(v.model, 0x65A4_6D35_B8A9_CFAD);
        // A passenger cannot drive the vehicle.
        assert!(!core.apply_vehicle_input_at(
            bob,
            vehicle_input(9, vehicle, 0.0, 5.0, 0.0, 1.0),
            1_400
        ));
    }

    #[test]
    fn sixteen_seats_bus_and_seat_17_is_refused() {
        let mut core = Core::new("test", 0);
        let mut ids = Vec::new();
        for i in 0..17 {
            let (id, _) = core.join(&format!("rider{i}")).unwrap();
            assert!(core.apply_player_input_at(id, test_input(1, i as f32 * 0.3, 0.0, 0.0), 1_000));
            ids.push(id);
        }
        let bus = claim(&mut core, ids[0], 1, 1.0, 0.0, 0, 1_100);
        for seat in 1..MAX_VEHICLE_SEATS {
            let outcome = core.client_event_at(
                ids[seat],
                ClientEvent::EnterVehicle {
                    vehicle_id: bus,
                    seat: seat as u8,
                },
                1_200,
            );
            assert!(outcome.reply.is_empty(), "seat {seat}: {:?}", outcome.reply);
        }
        let outcome = core.client_event_at(
            ids[16],
            ClientEvent::EnterVehicle {
                vehicle_id: bus,
                seat: 16,
            },
            1_300,
        );
        assert!(matches!(
            outcome.reply.first(),
            Some(WorldEvent::VehicleEnterRejected { .. })
        ));
    }

    #[test]
    fn the_horn_stops_when_the_driver_exits_or_disconnects() {
        for disconnect in [false, true] {
            let mut core = Core::new("test", 0);
            let (driver, _) = core.join("Driver").unwrap();
            assert!(core.apply_player_input_at(driver, test_input(1, 0.0, 0.0, 0.0), 1_000));
            let car = claim(&mut core, driver, 1, 1.0, 0.0, 0, 1_000);
            let mut input = vehicle_input(1, car, 1.0, 0.0, 0.0, 0.0);
            input.honk = true;
            input.doors = 0b0101;
            assert!(core.apply_vehicle_input_at(driver, input, 1_100));
            let state = |core: &Core| {
                core.vehicle_snapshots()
                    .into_iter()
                    .find(|v| v.id == car)
                    .unwrap()
            };
            assert!(state(&core).honk);
            if disconnect {
                core.leave(driver);
            } else {
                core.exit_vehicle_at(driver, 1_200);
            }
            let parked = state(&core);
            assert!(
                !parked.honk,
                "horn still on after the driver left (disconnect={disconnect})"
            );
            assert_eq!(parked.doors, 0b0101, "doors keep their last state");
            assert_eq!(parked.driver, 0);
        }
    }

    #[test]
    fn a_passenger_can_board_a_moving_vehicle_using_its_predicted_position() {
        let mut core = Core::new("test", 0);
        let (driver, _) = core.join("Driver").unwrap();
        let (bob, _) = core.join("Bob").unwrap();
        assert!(core.apply_player_input_at(driver, test_input(1, 0.0, 0.0, 0.0), 1_000));
        let vehicle = claim(&mut core, driver, 1, 0.0, 0.0, 0, 1_000);
        assert!(core.apply_vehicle_input_at(
            driver,
            vehicle_input(1, vehicle, 0.0, 0.0, 0.0, 10.0),
            1_000
        ));
        // Bob is where the car will be 0.8 s later.
        assert!(core.apply_player_input_at(bob, test_input(1, 0.0, 8.0, 0.0), 1_800));
        let outcome = core.client_event_at(
            bob,
            ClientEvent::EnterVehicle {
                vehicle_id: vehicle,
                seat: 1,
            },
            1_800,
        );
        assert!(outcome.reply.is_empty(), "{:?}", outcome.reply);
    }

    #[test]
    fn a_repeated_claim_is_idempotent_and_claims_are_capped_per_player() {
        let mut core = Core::new("test", 0);
        let (id, _) = core.join("Collector").unwrap();
        assert!(core.apply_player_input_at(id, test_input(1, 0.0, 0.0, 0.0), 1_000));
        let first = claim(&mut core, id, 42, 1.0, 0.0, 0, 1_000);
        let again = claim(&mut core, id, 42, 1.0, 0.0, 0, 1_050);
        assert_eq!(first, again);
        assert_eq!(core.vehicle_count(), 1);
        for token in 100..110 {
            let _ = claim(&mut core, id, token, 1.0, 0.0, 0, 1_100 + token as u64);
        }
        assert!(core.vehicle_count_owned_by(id) <= MAX_CLAIMED_PER_PLAYER);
    }

    #[test]
    fn a_far_claim_is_refused() {
        let mut core = Core::new("test", 0);
        let (id, _) = core.join("Faraway").unwrap();
        assert!(core.apply_player_input_at(id, test_input(1, 0.0, 0.0, 0.0), 1_000));
        let outcome = core.client_event_at(
            id,
            ClientEvent::ClaimVehicle {
                claim: 1,
                model: 5,
                position: Vec3::new(500.0, 0.0, 0.0),
                rotation: Quat::IDENTITY,
                seat: 0,
                npc: 0,
            },
            1_100,
        );
        assert!(matches!(
            outcome.reply.first(),
            Some(WorldEvent::VehicleEnterRejected { .. })
        ));
        assert_eq!(core.vehicle_count(), 0);
    }

    /// A car from the menu, with its driver at the wheel, some way off from where the server has him (0.5.0).
    #[test]
    fn a_claim_seats_its_driver_as_far_away_as_a_claim_may_be() {
        let mut core = Core::new("test", 0);
        let (driver, _) = core.join("Driver").unwrap();
        let (walker, _) = core.join("Walker").unwrap();
        assert!(core.apply_player_input_at(driver, test_input(1, 0.0, 0.0, 0.0), 1_000));
        assert!(core.apply_player_input_at(walker, test_input(1, 0.0, 0.0, 0.0), 1_000));
        let car = claim(&mut core, driver, 1, 25.0, 0.0, 0, 1_100);
        assert_eq!(core.vehicles[&car].driver, driver);
        assert_eq!(core.players[&driver].vehicle_id, car);
        // His next state comes from the car, and that is no jump.
        assert!(core.apply_player_input_at(driver, test_input(2, 25.0, 0.0, 0.0), 1_140));
        assert_eq!(core.players[&driver].position.x, 25.0);
        // The same claim once more, as after a lost answer.
        assert_eq!(claim(&mut core, driver, 1, 25.0, 0.0, 0, 1_200), car);
        // Whoever walks up to a car still has to be near it.
        let refused = core.enter_vehicle_at(walker, car, 1, 1_300).unwrap_err();
        assert!(refused.contains("too far from vehicle"), "{refused}");
    }

    #[test]
    fn a_claimer_removes_its_own_vehicle_for_everyone() {
        let mut core = Core::new("test", 0);
        let (owner, _) = core.join("Owner").unwrap();
        let (friend, _) = core.join("Friend").unwrap();
        assert!(core.apply_player_input_at(owner, test_input(1, 0.0, 0.0, 0.0), 1_000));
        assert!(core.apply_player_input_at(friend, test_input(1, 1.0, 0.0, 0.0), 1_000));
        let first = claim(&mut core, owner, 1, 0.0, 0.0, 0, 1_000);
        let server_car = core.spawn_vehicle(77, Vec3::new(3.0, 0.0, 0.0)).unwrap().id;
        core.take_events();
        // Not somebody else's, not the server's, not one that is not there.
        assert!(core.discard_vehicle_at(friend, first, 1_100).is_err());
        assert!(core.discard_vehicle_at(owner, server_car, 1_100).is_err());
        assert!(core.discard_vehicle_at(owner, 9_999, 1_100).is_err());
        // Not from under a passenger.
        assert!(core.enter_vehicle_at(friend, first, 1, 1_200).is_ok());
        assert!(core.discard_vehicle_at(owner, first, 1_300).is_err());
        assert!(core.exit_vehicle_at(friend, 1_400).is_some());
        assert_eq!(core.vehicle_count(), 2);
        core.take_events();
        // With only the claimer in it: out of the seat, then gone for everyone.
        assert!(core.discard_vehicle_at(owner, first, 1_500).is_ok());
        assert_eq!(core.vehicle_count(), 1);
        let events = core.take_events();
        assert!(matches!(
            events.as_slice(),
            [
                WorldEvent::VehicleExited { player_id, vehicle_id },
                WorldEvent::VehicleRemoved { vehicle_id: removed }
            ] if *player_id == owner && *vehicle_id == first && *removed == first
        ), "{events:?}");
        let snap = core.snapshot_for(friend).unwrap();
        assert!(snap.vehicles.iter().all(|v| v.id != first));
        assert!(snap.players.iter().all(|p| p.vehicle_id != first));
        // The next one is an ordinary claim.
        let second = claim(&mut core, owner, 2, 0.5, 0.0, 0, 1_600);
        assert_ne!(second, first);
        assert!(core.discard_vehicle_at(owner, first, 1_700).is_err());
    }

    #[test]
    fn damage_comes_from_the_driver_or_the_last_one_and_a_wreck_goes_after_a_minute() {
        let mut core = Core::new("test", 0);
        let (driver, _) = core.join("Driver").unwrap();
        let (friend, _) = core.join("Friend").unwrap();
        assert!(core.apply_player_input_at(driver, test_input(1, 0.0, 0.0, 0.0), 1_000));
        assert!(core.apply_player_input_at(friend, test_input(1, 1.0, 0.0, 0.0), 1_000));
        let car = claim(&mut core, driver, 1, 0.0, 0.0, 0, 1_000);
        assert!(core.enter_vehicle_at(friend, car, 1, 1_100).is_ok());
        let burst = VEHICLE_DAMAGE_KNOWN | 0b10_0001;
        // At the wheel: yes. The passenger: no, not even with the wheel free.
        assert!(core.set_vehicle_damage_at(driver, car, burst, 900.0, 1_200).is_ok());
        assert!(core.set_vehicle_damage_at(friend, car, 0, 1_000.0, 1_200).is_err());
        let seen = core.snapshot_for(friend).unwrap().vehicles.into_iter().find(|v| v.id == car).unwrap();
        assert_eq!((seen.flags, seen.health), (burst, 900.0));
        assert!(core.exit_vehicle_at(driver, 1_300).is_some());
        assert!(core.set_vehicle_damage_at(friend, car, 0, 1_000.0, 1_400).is_err());
        // Its last driver stands beside it and sees it burn out.
        let wreck = burst | VEHICLE_WRECKED;
        assert!(core.set_vehicle_damage_at(driver, car, wreck, f32::NAN, 1_500).is_err());
        assert!(core.set_vehicle_damage_at(driver, car, wreck, 0.0, 1_500).is_ok());
        assert!(core.set_vehicle_damage_at(driver, 9_999, wreck, 0.0, 1_500).is_err());
        let seen = core.snapshot_for(friend).unwrap().vehicles.into_iter().find(|v| v.id == car).unwrap();
        assert_eq!((seen.flags, seen.health), (wreck, 0.0));
        // Not from under the passenger; a minute after he is out it goes.
        core.sweep_vehicles(200_000);
        assert_eq!(core.vehicle_count(), 1);
        assert!(core.exit_vehicle_at(friend, 200_000).is_some());
        core.sweep_vehicles(259_000);
        assert_eq!(core.vehicle_count(), 1);
        core.sweep_vehicles(260_000);
        assert_eq!(core.vehicle_count(), 0);
        assert!(core.take_events().iter().any(|e| matches!(e, WorldEvent::VehicleRemoved { vehicle_id } if *vehicle_id == car)));
        // The next driver is the one who answers for a car.
        let second = claim(&mut core, driver, 2, 0.5, 0.0, 0, 300_000);
        assert!(core.exit_vehicle_at(driver, 300_100).is_some());
        assert!(core.enter_vehicle_at(friend, second, 0, 300_200).is_ok());
        assert!(core.set_vehicle_damage_at(driver, second, wreck, 0.0, 300_300).is_err());
        assert!(core.set_vehicle_damage_at(friend, second, burst, 800.0, 300_300).is_ok());
        assert!(!core.vehicles[&second].is_wrecked());
        // Burnt out is a wreck too, without the explosion.
        assert!(core.set_vehicle_damage_at(friend, second, burst, 0.0, 300_400).is_ok());
        assert!(core.vehicles[&second].is_wrecked());
    }

    #[test]
    fn an_empty_car_is_where_the_game_says_that_moves_it() {
        use crate::extensions::EmptyMove;
        let mut core = Core::new("test", 0);
        let (driver, _) = core.join("Driver").unwrap();
        let (friend, _) = core.join("Friend").unwrap();
        let (far, _) = core.join("Far").unwrap();
        assert!(core.apply_player_input_at(driver, test_input(1, 0.0, 0.0, 0.0), 1_000));
        assert!(core.apply_player_input_at(friend, test_input(1, 6.0, 0.0, 0.0), 1_000));
        assert!(core.apply_player_input_at(far, test_input(1, 100.0, 0.0, 0.0), 1_000));
        let car = claim(&mut core, driver, 1, 0.0, 0.0, 0, 1_000);
        let to = |seq: u32, x: f32, vx: f32| EmptyMove {
            vehicle: car,
            seq,
            position: Vec3::new(x, 0.0, 0.0),
            rotation: Quat::IDENTITY,
            velocity: Vec3::new(vx, 0.0, 0.0),
        };
        let place = |core: &Core| {
            let seen = core.snapshot_for(friend).unwrap().vehicles.into_iter().find(|v| v.id == car).unwrap();
            (seen.position.x, seen.velocity.x, seen.seq)
        };
        // As long as somebody drives it only he moves it.
        assert!(core.move_empty_vehicle_at(driver, &to(5, 1.0, 5.0), 1_100).is_err());
        assert!(core.exit_vehicle_at(driver, 1_200).is_some());
        // He jumped out: it rolls on. Nobody else moves it meanwhile.
        assert!(core.move_empty_vehicle_at(driver, &to(10, 2.0, 5.0), 1_300).is_ok());
        assert_eq!(place(&core), (2.0, 5.0, 10));
        assert!(core.move_empty_vehicle_at(friend, &to(11, 2.5, 5.0), 1_400).is_err());
        assert!(core.move_empty_vehicle_at(driver, &to(60, 3.0, 0.0), 1_500).is_ok());
        assert_eq!(place(&core), (3.0, 0.0, 60));
        // A friend pushes it a little later; his clock is a little slow, and still that is news.
        assert!(core.move_empty_vehicle_at(friend, &to(58, 3.2, 1.0), 2_300).is_ok());
        assert_eq!(place(&core), (3.2, 1.0, 61));
        // Not from far away, not to somewhere it cannot have got to, not faster than any car, and nothing that is no place.
        assert!(core.move_empty_vehicle_at(far, &to(500, 3.4, 1.0), 9_000).is_err());
        assert!(core.move_empty_vehicle_at(friend, &to(500, 900.0, 1.0), 9_000).is_err());
        assert!(core.move_empty_vehicle_at(friend, &to(500, 3.4, 9_000.0), 9_000).is_err());
        assert!(core.move_empty_vehicle_at(friend, &to(500, f32::NAN, 0.0), 9_000).is_err());
        assert!(core.move_empty_vehicle_at(friend, &EmptyMove { rotation: Quat { x: 0.0, y: 0.0, z: 0.0, w: 0.0 }, ..to(500, 3.4, 0.0) }, 9_000).is_err());
        assert!(core.move_empty_vehicle_at(friend, &EmptyMove { vehicle: 9_999, ..to(500, 3.4, 0.0) }, 9_000).is_err());
        assert_eq!(place(&core), (3.2, 1.0, 61));
        // Who gets in then drives it from his first state on, whatever he numbers them by.
        assert!(core.enter_vehicle_at(driver, car, 0, 9_100).is_ok());
        assert_eq!(place(&core).2, 0);
        assert!(core.move_empty_vehicle_at(friend, &to(500, 3.4, 0.0), 9_200).is_err());
    }

    #[test]
    fn empty_vehicles_of_a_departed_claimer_are_despawned_and_announced() {
        let mut core = Core::new("test", 0);
        core.set_vehicle_orphan_ms(2_000);
        let (id, _) = core.join("Leaver").unwrap();
        let (stayer, _) = core.join("Stayer").unwrap();
        assert!(core.apply_player_input_at(id, test_input(1, 0.0, 0.0, 0.0), 1_000));
        assert!(core.apply_player_input_at(stayer, test_input(1, 1.0, 0.0, 0.0), 1_000));
        let vehicle = claim(&mut core, id, 1, 0.0, 0.0, 0, 1_000);
        let mod_vehicle = core.spawn_vehicle(77, Vec3::new(3.0, 0.0, 0.0)).unwrap().id;
        assert!(core.exit_vehicle_at(id, 1_500).is_some());
        core.leave(id);
        core.sweep_vehicles(2_000);
        assert_eq!(core.vehicle_count(), 2, "grace period not respected");
        core.sweep_vehicles(4_000);
        assert_eq!(core.vehicle_count(), 1);
        assert!(core.take_events().iter().any(
            |e| matches!(e, WorldEvent::VehicleRemoved { vehicle_id } if *vehicle_id == vehicle)
        ));
        assert!(core.vehicle_snapshots().iter().any(|v| v.id == mod_vehicle));
    }

    #[test]
    fn a_zone_drops_a_car_only_when_its_owner_left_the_whole_cluster() {
        let mut zone = Core::new("zone", 0);
        zone.set_vehicle_orphan_ms(u64::MAX / 4);
        let (id, _) = zone.join("Driver").unwrap();
        assert!(zone.apply_player_input_at(id, test_input(1, 0.0, 0.0, 0.0), 1_000));
        claim(&mut zone, id, 1, 0.0, 0.0, 0, 1_000);
        assert!(zone.exit_vehicle_at(id, 1_500).is_some());
        // He walked into the next zone: his car stays parked here.
        zone.leave(id);
        zone.sweep_vehicles(1_500 + DEFAULT_VEHICLE_ORPHAN_MS);
        assert_eq!(zone.vehicle_count(), 1);
        // The gateway says he left the server.
        zone.set_owners_gone(HashSet::from([id]));
        zone.sweep_vehicles(1_500 + DEFAULT_VEHICLE_ORPHAN_MS - 1);
        assert_eq!(zone.vehicle_count(), 1, "grace period not respected");
        zone.sweep_vehicles(1_500 + DEFAULT_VEHICLE_ORPHAN_MS);
        assert_eq!(zone.vehicle_count(), 0);
    }

    #[test]
    fn a_passenger_never_loses_its_vehicle_or_driver_from_the_snapshot() {
        let mut core = Core::new("test", 0);
        let (driver, _) = core.join("Driver").unwrap();
        let (bob, _) = core.join("Bob").unwrap();
        assert!(core.apply_player_input_at(driver, test_input(1, 0.0, 0.0, 0.0), 1_000));
        assert!(core.apply_player_input_at(bob, test_input(1, 1.0, 0.0, 0.0), 1_000));
        let vehicle = claim(&mut core, driver, 1, 0.0, 0.0, 0, 1_000);
        assert!(core
            .client_event_at(
                bob,
                ClientEvent::EnterVehicle {
                    vehicle_id: vehicle,
                    seat: 1
                },
                1_000
            )
            .reply
            .is_empty());
        // Fill the area with 70 closer strangers than the driver would be.
        for i in 0..70 {
            let (id, _) = core.join(&format!("crowd{i}")).unwrap();
            assert!(core.apply_player_input_at(id, test_input(1, 1.0, 0.1 * i as f32, 0.0), 1_000));
        }
        let snap = core.snapshot_for(bob).unwrap();
        assert!(snap.players.iter().any(|p| p.id == driver));
        assert!(snap.vehicles.iter().any(|v| v.id == vehicle));
    }

    #[test]
    fn server_owns_the_in_vehicle_flag() {
        let mut core = Core::new("test", 0);
        let (id, _) = core.join("Flags").unwrap();
        assert!(core.apply_player_input_at(id, test_input(1, 0.0, 0.0, 0.0), 1_000));
        let mut forged = test_input(2, 0.5, 0.0, 0.0);
        forged.flags = FLAG_IN_VEHICLE | FLAG_SPRINTING;
        assert!(core.apply_player_input_at(id, forged, 1_050));
        let flags = core.snapshot_for(id).unwrap().players[0].flags;
        assert_eq!(flags & FLAG_IN_VEHICLE, 0);
        assert_ne!(flags & FLAG_SPRINTING, 0);
        let _vehicle = claim(&mut core, id, 1, 0.0, 0.0, 0, 1_100);
        let mut walking = test_input(3, 0.5, 0.0, 0.0);
        walking.flags = FLAG_ON_FOOT;
        assert!(core.apply_player_input_at(id, walking, 1_150));
        let flags = core.snapshot_for(id).unwrap().players[0].flags;
        assert_ne!(flags & FLAG_IN_VEHICLE, 0);
        assert_eq!(flags & FLAG_ON_FOOT, 0);
    }

    #[test]
    fn combat_and_stance_flags_relay_with_aim_pitch() {
        let mut core = Core::new("test", 0);
        let (actor, _) = core.join("Actor").unwrap();
        let (viewer, _) = core.join("Viewer").unwrap();
        assert!(core.apply_player_input_at(actor, test_input(1, 0.0, 0.0, 0.0), 1_000));
        assert!(core.apply_player_input_at(viewer, test_input(1, 1.0, 0.0, 0.0), 1_000));
        let wanted = FLAG_ON_FOOT
            | FLAG_AIMING
            | FLAG_SHOOTING
            | FLAG_RELOADING
            | FLAG_CROUCHING
            | FLAG_DODGING
            | FLAG_WALKING;
        let mut stance = test_input(2, 0.0, 0.0, 0.0);
        stance.pitch = 0.35;
        stance.flags = wanted;
        assert!(core.apply_player_input_at(actor, stance, 1_040));
        let snap = core.snapshot_for(viewer).unwrap();
        let seen = snap.players.iter().find(|p| p.id == actor).unwrap();
        assert_eq!(seen.flags & wanted, wanted);
        assert!((seen.pitch - 0.35).abs() < 1e-6);
        assert_eq!(seen.flags & FLAG_IN_VEHICLE, 0);
    }

    #[test]
    fn weapon_class_is_relayed_and_limited_to_255() {
        let mut core = Core::new("test", 0);
        let (actor, _) = core.join("Actor").unwrap();
        let (viewer, _) = core.join("Viewer").unwrap();
        assert!(core.apply_player_input_at(actor, test_input(1, 0.0, 0.0, 0.0), 1_000));
        assert!(core.apply_player_input_at(viewer, test_input(1, 1.0, 0.0, 0.0), 1_000));
        let mut rifle = test_input(2, 0.0, 0.0, 0.0);
        rifle.weapon = 3;
        rifle.flags = FLAG_ON_FOOT | FLAG_AIMING;
        assert!(core.apply_player_input_at(actor, rifle, 1_040));
        let snap = core.snapshot_for(viewer).unwrap();
        let seen = snap.players.iter().find(|p| p.id == actor).unwrap();
        assert_eq!(seen.weapon, 3);
        let mut max_id = test_input(3, 0.0, 0.0, 0.0);
        max_id.weapon = MAX_WEAPON_ID;
        assert!(core.apply_player_input_at(actor, max_id, 1_080));
        let snap = core.snapshot_for(viewer).unwrap();
        let seen = snap.players.iter().find(|p| p.id == actor).unwrap();
        assert_eq!(seen.weapon, 255);
        let mut too_big = test_input(4, 0.0, 0.0, 0.0);
        too_big.weapon = 256;
        assert!(!core.apply_player_input_at(actor, too_big, 1_120));
        assert_eq!(core.stats().rejected_weapon, 1);
        let snap = core.snapshot_for(viewer).unwrap();
        let seen = snap.players.iter().find(|p| p.id == actor).unwrap();
        assert_eq!(seen.weapon, 255);
    }

    #[test]
    fn model_keys_parse_from_hex_and_decimal() {
        assert_eq!(
            parse_model_key("65a46d35b8a9cfad"),
            Some(0x65A4_6D35_B8A9_CFAD)
        );
        assert_eq!(
            parse_model_key("0x65A46D35B8A9CFAD"),
            Some(0x65A4_6D35_B8A9_CFAD)
        );
        assert_eq!(parse_model_key("1234"), Some(1234));
        assert_eq!(parse_model_key("0"), None);
        assert_eq!(parse_model_key("zz"), None);
    }

    fn test_identity(account_id: u64) -> Identity {
        Identity {
            account_id,
            username: format!("user{account_id}"),
            display_name: format!("User {account_id}"),
        }
    }

    #[test]
    fn a_name_belongs_to_the_first_account_that_plays_with_it() {
        let dir = std::env::temp_dir().join(format!("pnet-name-owner-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("progression.json");
        std::fs::write(&file, r#"{"version":1,"players":{"old hand":{"name":"Old Hand","xp":50,"level":1,"balance":900,"last_seen_ms":5}}}"#).unwrap();
        let (alice, bob) = (test_identity(1), test_identity(2));
        {
            let mut core = Core::new("test", 7);
            core.load_progression(&file).unwrap();
            // Somebody without an account plays as before, and nothing is his.
            let (guest, profile) = core.join("Old Hand").unwrap();
            assert_eq!(profile.balance, 900);
            core.leave(guest);
            let (id, profile) = core.join_account("Old Hand", Some(&alice)).unwrap();
            assert_eq!((profile.balance, core.player_account(id)), (900, Some(1)));
            core.leave(id);
            assert_eq!(core.join("OLD HAND"), Err(JoinError::NameOfAccount));
            // Somebody who is signed in too gets in all the same, under a name that is free, and hears why.
            let (id, profile, other) = core.join_as("old hand", Some(&bob), false).unwrap();
            assert_eq!((profile.name.as_str(), profile.balance), ("old hand2", 7));
            assert_eq!(
                other.unwrap().to_string(),
                "Somebody else has the name old hand here, so you are old hand2. You can choose another name in the launcher, under Names and account."
            );
            core.leave(id);
            let saved = core.progression_changes().unwrap();
            saved.store.lock().save(saved.changes).unwrap();
        }
        // It stays so after a restart, and one account can own several names.
        let mut core = Core::new("test", 7);
        core.load_progression(&file).unwrap();
        assert_eq!(core.join("Old Hand"), Err(JoinError::NameOfAccount));
        let (id, _) = core.join_account("Old Hand", Some(&alice)).unwrap();
        assert!(core.join_account("Second", Some(&alice)).is_ok());
        assert_eq!(core.join_account("Old Hand", Some(&alice)), Err(JoinError::StillOn), "he is in already");
        core.leave(id);
        for text in [JoinError::NameOfAccount.to_string(), JoinError::Suspended.to_string()] {
            assert!(text.len() <= 58, "{text}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_ban_holds_the_account_and_can_be_lifted() {
        let mut core = Core::new("test", 0);
        let (mallory, bob) = (test_identity(5), test_identity(6));
        let (id, _) = core.join_account("Mallory", Some(&mallory)).unwrap();
        assert!(core.admin_ban(id));
        core.leave(id);
        assert_eq!(core.join_account("Mallory", Some(&mallory)), Err(JoinError::Banned));
        assert_eq!(core.join_account("Somebody Else", Some(&mallory)), Err(JoinError::Banned), "a new name does not help");
        assert_eq!(core.join("Mallory"), Err(JoinError::Banned));
        let (id, _) = core.join_account("Bob", Some(&bob)).unwrap();
        core.leave(id);
        // The file keeps it, and a file from before accounts can still be read.
        let text = serde_json::to_string(core.policy()).unwrap();
        assert_eq!(serde_json::from_str::<NamePolicy>(&text).unwrap(), *core.policy());
        assert_eq!(serde_json::from_str::<NamePolicy>(r#"{"banned":["x"]}"#).unwrap().banned.len(), 1);
        assert!(core.admin_lift(" MALLORY "));
        assert!(!core.admin_lift("Mallory"), "there is nothing left to lift");
        assert!(core.join_account("Somebody Else", Some(&mallory)).is_ok());
        // Allowing a name lifts its ban too. Until 0.4.0 the button said so and did nothing.
        let (id, _) = core.join("Carol").unwrap();
        core.admin_ban(id);
        core.leave(id);
        assert!(core.admin_allow("Carol") && core.join("Carol").is_ok());
        assert!(core.admin_lift("Carol") && core.policy().allowed.is_empty(), "the allow list gives a name back too");
    }

    #[test]
    fn whoever_is_suspended_has_to_go() {
        let mut core = Core::new("test", 0);
        core.enable_test_accounts();
        let (alice, bob) = (test_identity(1), test_identity(2));
        let (alice_id, _) = core.join_account("Alice", Some(&alice)).unwrap();
        core.join_account("Bob", Some(&bob)).unwrap();
        assert_eq!(core.set_suspended([1, 9].into()), 1);
        assert_eq!(core.set_suspended([1, 9].into()), 0, "he is told once");
        core.leave(alice_id);
        assert_eq!(core.join_account("Alice", Some(&alice)), Err(JoinError::Suspended));
        assert_eq!(core.set_suspended(HashSet::new()), 0);
        assert!(core.join_account("Alice", Some(&alice)).is_ok());
    }

    #[test]
    fn account_join_uses_the_memory_character_and_reserves_names() {
        let mut core = Core::new("test", 7);
        core.enable_test_accounts();
        let alice = test_identity(1);
        let bob = test_identity(2);
        let (alice_id, alice_profile) = core.join_account("Alice One", Some(&alice)).unwrap();
        assert_eq!(alice_profile.name, "Alice One");
        assert_eq!(alice_profile.balance, 7);
        core.leave(alice_id);

        // Bob cannot take the name or the row, whether she is on or not.
        for she_is_on in [true, false] {
            let mut core = core_with(&core);
            if she_is_on {
                core.join_account("Alice One", Some(&alice)).unwrap();
                assert_eq!(core.join_account("Alice One", Some(&alice)), Err(JoinError::StillOn), "she is in already");
            }
            let (_, profile, other) = core.join_as("Alice One", Some(&bob), false).unwrap();
            assert_eq!((profile.name.as_str(), profile.balance), ("Alice One2", 7));
            assert_eq!(other.map(|name| (name.wanted, name.before)), Some(("Alice One".to_string(), false)));
        }

        // Accounts are mandatory when the store is enabled.
        assert!(matches!(
            core.join_account("Nobody", None),
            Err(JoinError::AuthRequired)
        ));
    }

    #[test]
    fn characters_of_other_servers_are_taken_over_only_for_players_not_here() {
        let mut core = Core::new("test", 7);
        core.enable_test_accounts();
        let alice = test_identity(1);
        let row = |account_id: u64, name: &str, balance, last_seen_ms| CharacterRow {
            id: account_id,
            account_id: Some(account_id),
            name: name.to_string(),
            xp: 0,
            level: 1,
            balance,
            character_hash: 0,
            model: 0,
            position: Vec3::new(0.0, 0.0, 0.0),
            health: 100.0,
            armor: 0.0,
            last_seen_ms,
        };
        let later = now_ms() + 60_000;
        // Made on another server after this one started.
        assert_eq!(
            core.merge_characters(HashSet::new(), vec![row(1, "Alice One", 100, 50)]),
            1
        );
        let (id, profile) = core.join_account("Alice One", Some(&alice)).unwrap();
        assert_eq!((profile.name.as_str(), profile.balance), ("Alice One", 100));
        assert_eq!(core.accounts_here(), HashMap::from([(1, id)]));
        // She is here. Values older than the ones she came with do not count,
        // newer ones do: she was on the other server for a moment.
        assert_eq!(
            core.merge_characters(HashSet::new(), vec![row(1, "Alice One", 5, 49)]),
            0
        );
        assert_eq!(core.players[&id].profile.balance, 100);
        assert_eq!(
            core.merge_characters(HashSet::new(), vec![row(1, "Alice One", 80, 51)]),
            1
        );
        assert_eq!(core.players[&id].profile.balance, 80);
        core.leave(id);
        assert!(core.accounts_here().is_empty());
        // Older values than the ones of that leave do not count either.
        assert_eq!(
            core.merge_characters(HashSet::new(), vec![row(1, "Alice One", 5, 60)]),
            0
        );
        // She plays on the other server now, and spends there.
        core.merge_characters(HashSet::from([1]), Vec::new());
        let refused = core.join_account("Alice One", Some(&alice)).unwrap_err();
        assert_eq!(refused, JoinError::OnAnotherServer);
        assert!(refused.to_string().len() < 58, "fits on the kick card");
        assert_eq!(
            core.merge_characters(HashSet::new(), vec![row(1, "Alice One", 40, later)]),
            1
        );
        let (_, profile) = core.join_account("Alice One", Some(&alice)).unwrap();
        assert_eq!(profile.balance, 40);
        // On both servers at once: she goes here, and nothing of it is saved.
        let id = *core.accounts_here().get(&1).unwrap();
        core.economy_grant(id, 1_000);
        assert!(core.send_away_unsaved(id, "this account plays on another server"));
        core.leave(id);
        assert_eq!(core.characters[&1].balance, 40);
        // A name taken on the other server is taken here.
        core.merge_characters(HashSet::new(), vec![row(3, "Carol", 1, 5)]);
        assert_eq!(core.join_account("Carol", Some(&test_identity(2))).unwrap().1.name, "Carol2");
        assert_eq!(core.take_asked_owners(), vec![3]);
        // She is called something else over there now: her old name is free here too, and without her money.
        core.merge_characters(HashSet::new(), vec![row(3, "Caroline", 90, 6)]);
        assert_eq!(core.character_names.get("carol"), None);
        assert_eq!(core.join_account("Caroline", Some(&test_identity(3))).unwrap().1.balance, 90);
    }

    /// Whichever name somebody chooses in the launcher, others see it, and nothing of his is lost.
    #[test]
    fn a_character_gets_the_name_that_its_player_chooses() {
        let mut core = Core::new("test", 7);
        core.enable_test_accounts();
        let (alice, bob) = (test_identity(1), test_identity(2));
        let play = |core: &mut Core, name: &str, who: &Identity, earns: i64| {
            let (id, profile, other) = core.join_as(name, Some(who), false).unwrap();
            core.economy_grant(id, earns);
            core.leave(id);
            (profile.name, profile.balance, other.map(|other| other.to_string()))
        };
        assert_eq!(play(&mut core, "Alice", &alice, 100), ("Alice".into(), 7, None));
        assert_eq!(play(&mut core, "Night Owl", &alice, 50), ("Night Owl".into(), 107, None));
        assert_eq!(play(&mut core, "night owl", &alice, 0), ("night owl".into(), 157, None), "small letters are a choice too");
        // The name that she has given up is free, and nothing of hers comes with it.
        assert_eq!(play(&mut core, "Alice", &bob, 1), ("Alice".into(), 7, None));
        let still = "Somebody else has the name ALICE here. You are still night owl.";
        assert_eq!(play(&mut core, "ALICE", &alice, 0), ("night owl".into(), 157, Some(still.into())));
        assert_eq!(play(&mut core, "Alice", &bob, 0), ("Alice".into(), 8, None));
        // Not a name that is banned, and not one that an old character without an account holds.
        core.policy.banned.insert("mallory".into());
        core.character_names.insert("legacy".into(), None);
        for (name, why) in [("Mallory", "The name Mallory is reserved here"), ("Legacy", "Somebody else has the name Legacy here")] {
            assert_eq!(play(&mut core, name, &alice, 0), ("night owl".into(), 157, Some(format!("{why}. You are still night owl."))));
        }
        // And nobody gets past a ban by its name with a new one.
        core.policy.banned.insert("night owl".into());
        assert!(matches!(core.join_as("Somebody New", Some(&alice), false), Err(JoinError::Banned)));
        core.policy.banned.remove("night owl");
        core.policy.block("night owl");
        assert!(matches!(core.join_as("Somebody New", Some(&alice), false), Err(JoinError::Blocked)));
        core.policy.lift("night owl");
        assert_eq!(play(&mut core, "night owl", &alice, 0), ("night owl".into(), 157, None));
        // The names are the same after a restart: whose the money of a name was stands in the file.
        let rows: Vec<CharacterRow> = core.characters.values().cloned().collect();
        let mut again = Core::new("test", 7);
        again.progress = core.progress.clone();
        again.set_test_characters(rows);
        assert_eq!(play(&mut again, "night owl", &alice, 0), ("night owl".into(), 157, None));
        assert_eq!(play(&mut again, "Alice", &bob, 0), ("Alice".into(), 8, None));
        assert_eq!(play(&mut again, "Alice", &test_identity(3), 0).1, 7);
    }

    #[test]
    fn a_name_that_is_taken_gets_a_number() {
        let mut core = Core::new("test", 0);
        core.enable_test_accounts();
        let mut names = |name: &str, first: u64| -> Vec<String> {
            (first..first + 3).map(|id| core.join_account(name, Some(&test_identity(id))).unwrap().1.name).collect()
        };
        assert_eq!(names("Ghost", 1), ["Ghost", "Ghost2", "Ghost3"]);
        assert_eq!(names("Player1", 11), ["Player1", "Player1_2", "Player1_3"]);
        let long = "ABCDEFGHIJKLMNOPQRSTUVWX";
        assert_eq!(long.len(), MAX_NAME_LEN);
        assert_eq!(names(long, 21), [long, "ABCDEFGHIJKLMNOPQRSTUVW2", "ABCDEFGHIJKLMNOPQRSTUVW3"]);
        assert_eq!(names("Ünï Çödé Ünï Çödé Ünï Çö", 31)[1], "Ünï Çödé Ünï Çödé Ünï Ç2");
        assert_eq!(names("A B C D E F G H I J K  L", 41)[1], "A B C D E F G H I J K2", "no blank before the number");
    }

    /// `--admins` names players, and whoever has such a name is an admin. On a server with a database not everybody can take one that
    /// is still free.
    #[test]
    fn the_name_of_an_admin_waits_for_its_account() {
        let mut core = Core::new("test", 0);
        core.enable_test_accounts();
        core.set_admins("Boss, Chief");
        let boss = Identity { account_id: 9, username: "BOSS".into(), display_name: "Somebody".into() };
        assert_eq!(core.admin_names_of_nobody(), ["boss", "chief"]);
        let (id, thief, other) = core.join_as("Boss", Some(&test_identity(1)), false).unwrap();
        assert_eq!((thief.name.as_str(), thief.admin), ("Boss2", false));
        assert_eq!(
            other.unwrap().to_string(),
            "The name Boss is reserved here, so you are Boss2. You can choose another name in the launcher, under Names and account."
        );
        core.leave(id);
        // Nor can somebody who is here already.
        let (id, thief) = core.join_account("Chief", Some(&test_identity(1))).unwrap();
        assert_eq!((thief.name.as_str(), core.player_rights(id)), ("Boss2", 0));
        core.leave(id);
        let (id, profile) = core.join_account("Boss", Some(&boss)).unwrap();
        assert_eq!((profile.name.as_str(), profile.admin), ("Boss", true));
        core.leave(id);
        assert_eq!(core.admin_names_of_nobody(), ["chief"]);
        // With owners it is theirs, whatever somebody else is called: anybody can sign up with a username that is free.
        core.set_owners("Marisol, , nico");
        let chief = Identity { account_id: 10, username: "chief".into(), display_name: "Chief".into() };
        let (id, profile) = core.join_account("Chief", Some(&chief)).unwrap();
        assert_eq!((profile.name.as_str(), profile.admin), ("Chief2", false));
        core.leave(id);
        let marisol = Identity { account_id: 11, username: "marisol".into(), display_name: "M".into() };
        let (id, profile) = core.join_account("Chief", Some(&marisol)).unwrap();
        assert_eq!((profile.name.as_str(), profile.admin), ("Chief", true));
        core.leave(id);
        // Who had the name before it was in the list keeps it, and is the one that was meant.
        let (id, _) = core.join_account("Old Boss", Some(&test_identity(4))).unwrap();
        core.leave(id);
        core.set_admins("Old Boss");
        // Another name in the launcher does not take his rights away. They hang on the name that he has here.
        let (id, profile, other) = core.join_as("New Boss", Some(&test_identity(4)), false).unwrap();
        assert_eq!((profile.name.as_str(), profile.admin), ("Old Boss", true));
        assert_eq!(other.unwrap().to_string(), "As Old Boss you are an admin here, so you keep this name.");
        core.leave(id);
        // Once his account is an admin he can be called what he likes.
        let entry = AdminEntry { name: "Old Boss".into(), account_id: 4, rights: rights::IN_GAME, ..AdminEntry::default() };
        core.policy.admins.insert(AdminEntry::key(4, ""), entry);
        let (_, profile, other) = core.join_as("New Boss", Some(&test_identity(4)), false).unwrap();
        assert_eq!((profile.name.as_str(), profile.admin, other), ("New Boss", true, None));

        // Without a database there is nobody who could say whose it is: the server tells its owner when it starts.
        let mut core = Core::new("test", 0);
        core.set_admins("Boss, Chief");
        assert_eq!(core.admin_names_of_nobody(), ["boss", "chief"]);
        let (id, profile) = core.join_account("Boss", Some(&test_identity(1))).unwrap();
        assert!(profile.admin);
        core.leave(id);
        assert_eq!(core.admin_names_of_nobody(), ["chief"]);
    }

    /// What a gateway knows and its zones do not: somebody plays under this name in another zone.
    #[test]
    fn a_name_that_is_on_in_another_zone() {
        let (alice, bob) = (test_identity(1), test_identity(2));
        for database in [true, false] {
            let mut core = Core::new("test", 0);
            if database {
                core.enable_test_accounts();
            } else {
                assert_eq!(core.join_as("Ghost", None, true).unwrap_err(), JoinError::NameTaken, "a guest");
            }
            let (id, _) = core.join_account("Alice", Some(&alice)).unwrap();
            core.leave(id);
            assert_eq!(core.join_as("Ghost", Some(&bob), true).unwrap().1.name, "Ghost2");
            if !database {
                // It is she herself who is on there.
                assert_eq!(core.join_as("Alice", Some(&alice), true).unwrap_err(), JoinError::StillOn);
            }
        }
        // A guest plays under it here, and his money stays his.
        let mut core = Core::new("test", 5);
        let (guest, _) = core.join("Ghost").unwrap();
        assert_eq!(core.join_account("Ghost", Some(&bob)).unwrap().1.name, "Ghost2");
        core.leave(guest);
        assert!(core.join("Ghost").is_ok());
    }

    /// Accounts that were deleted, and two servers that gave one name away in the same moment.
    #[test]
    fn the_database_has_the_last_word_about_names() {
        let mut core = Core::new("test", 7);
        core.enable_test_accounts();
        let (alice, bob, carol) = (test_identity(1), test_identity(2), test_identity(3));
        for (name, who) in [("Alice", &alice), ("Bob", &bob)] {
            let (id, _) = core.join_account(name, Some(who)).unwrap();
            core.economy_grant(id, 100);
            core.leave(id);
        }
        assert_eq!(core.join_account("Alice", Some(&carol)).unwrap().1.name, "Alice2");
        assert_eq!(core.take_asked_owners(), vec![1]);
        assert!(core.take_asked_owners().is_empty());
        // She is still there: nothing changes. Then her account is gone.
        let row = core.characters[&1].clone();
        assert_eq!(core.owners_looked_up(&[1], vec![row]), 0);
        assert_eq!(core.join_account("Alice", Some(&test_identity(4))).unwrap().1.name, "Alice3");
        assert_eq!(core.owners_looked_up(&[1], Vec::new()), 1);
        let (_, profile) = core.join_account("Alice", Some(&test_identity(5))).unwrap();
        assert_eq!((profile.name.as_str(), profile.balance), ("Alice", 7), "without her money");
        // Whoever plays here is not gone, only not saved yet.
        assert_eq!(core.owners_looked_up(&[5], Vec::new()), 0);
        assert!(core.characters.contains_key(&5));

        // Bob's name went to somebody else on another server a moment before. He has none there yet, then one from earlier.
        core.names_lost(&[2], Vec::new());
        assert_eq!(core.characters[&2].name, "Bob2");
        assert_eq!(core.character_names.get("bob"), Some(&Some(NOBODY)));
        assert_eq!(core.join_account("Bob", Some(&test_identity(6))).unwrap().1.name, "Bob3");
        core.names_lost(&[2], vec![CharacterRow { name: "Bobby".into(), ..core.characters[&2].clone() }]);
        assert_eq!((core.characters[&2].name.as_str(), core.characters[&2].balance), ("Bobby", 107));
        let (id, profile) = core.join_account("Bobby", Some(&bob)).unwrap();
        assert_eq!(profile.name, "Bobby");
        core.leave(id);
        // What a server knew wrongly it puts right when he comes: the name over his head is another one's by now.
        core.character_names.insert("bobby".into(), Some(77));
        let (_, profile, other) = core.join_as("Bobby", Some(&bob), false).unwrap();
        assert_eq!((profile.name.as_str(), profile.balance, other.is_some()), ("Bobby2", 107, true));
    }

    /// The same characters and names in another server's memory.
    fn core_with(core: &Core) -> Core {
        let mut other = Core::new("test", core.starting_balance);
        other.set_test_characters(core.characters.values().cloned().collect());
        other
    }

    #[test]
    fn legacy_character_row_reserves_its_name() {
        let mut core = Core::new("test", 0);
        core.set_test_characters(vec![CharacterRow {
            id: 9,
            account_id: None,
            name: "Legacy".into(),
            xp: 10,
            level: 1,
            balance: 0,
            character_hash: 0,
            model: 0,
            position: Vec3::new(0.0, 0.0, 0.0),
            health: 100.0,
            armor: 0.0,
            last_seen_ms: 1,
        }]);
        let alice = test_identity(3);
        assert!(matches!(
            core.join_account("Legacy", Some(&alice)),
            Err(JoinError::LegacyNameReserved)
        ));
        let legacy_message = JoinError::LegacyNameReserved.to_string();
        assert_eq!(legacy_message, "old character holds this name; ask an admin to link it");
        assert!(legacy_message.len() <= 58);
        assert!(core.join_account("Free Name", Some(&alice)).is_ok());
    }

    #[test]
    fn zone_ids_and_full_transfer_keep_state_and_occupants() {
        let mut zone_one = Core::new("zone1", 0);
        zone_one.set_zone_id(ZoneId(1));
        assert_eq!(zone_one.zone_id(), ZoneId(1));
        let (alice_id, _) = zone_one.join_account("Alice", None).unwrap();
        assert_eq!(alice_id, (1u64 << 32) | 1);
        let (bob_id, _) = zone_one.join_account("Bob", None).unwrap();
        assert_eq!(bob_id, (1u64 << 32) | 2);
        let mut zone_two = Core::new("zone2", 0);
        zone_two.set_zone_id(ZoneId(2));
        let (carol_id, _) = zone_two.join_account("Carol", None).unwrap();
        assert_eq!(carol_id, (2u64 << 32) | 1);
        assert_ne!(alice_id, carol_id);
        // Carol has not reported a position yet: she stays in the zone that
        // admitted her, whatever its rectangle.
        assert!(zone_two.zone_anchors().is_empty());

        let input = |seq, x| PlayerInput {
            seq,
            position: Vec3::new(x, 0.0, 0.0),
            velocity: Vec3::new(0.0, 0.0, 0.0),
            yaw: 0.0,
            pitch: 0.0,
            health: 100.0,
            armor: 0.0,
            weapon: 0,
            flags: 1,
            vehicle_id: 0,
            seat: 0,
            character_hash: 0,
            model: 0,
        };
        assert!(zone_one.apply_player_input_at(alice_id, input(1, 10.0), 1_000));
        assert!(zone_one.apply_player_input_at(bob_id, input(1, 10.0), 1_000));
        let vehicle = zone_one
            .spawn_vehicle(42, Vec3::new(10.0, 0.0, 0.0))
            .unwrap();
        assert_eq!(vehicle.id, (1u64 << 32) | 1);
        zone_one
            .enter_vehicle_at(alice_id, vehicle.id, 0, 1_100)
            .unwrap();
        zone_one
            .enter_vehicle_at(bob_id, vehicle.id, 1, 1_100)
            .unwrap();

        let transfer = zone_one.export_zone_transfer(alice_id).unwrap();
        assert_eq!(transfer.players.len(), 2);
        assert_eq!(transfer.vehicles.len(), 1);
        assert_eq!(zone_one.zone_anchors().len(), 2);
        assert_eq!(
            zone_one.zone_anchor(alice_id),
            Some(Vec3::new(10.0, 0.0, 0.0))
        );
        assert_eq!(zone_one.remove_zone_transfer(&transfer), 2);
        assert!(zone_one.zone_anchors().is_empty());
        assert!(zone_one.vehicle_snapshots().is_empty());

        let imported = zone_two.import_zone_transfer(transfer.clone()).unwrap();
        assert_eq!(imported, vec![alice_id, bob_id]);
        assert_eq!(
            zone_two.zone_anchor(alice_id),
            Some(Vec3::new(10.0, 0.0, 0.0))
        );
        assert_eq!(zone_two.zone_anchors().len(), 2);
        assert_eq!(zone_two.vehicle_snapshots().len(), 1);
        // A lost reply makes the source retry the same transfer. The target
        // treats the all-present replay as committed and does not duplicate
        // players or vehicles.
        assert_eq!(
            zone_two.import_zone_transfer(transfer.clone()).unwrap(),
            vec![alice_id, bob_id]
        );
        assert_eq!(zone_two.zone_anchors().len(), 2);
        assert_eq!(zone_two.vehicle_snapshots().len(), 1);
        let mut replay = transfer.clone();
        replay.players[0].health = 55.0;
        zone_two.import_zone_transfer(replay).unwrap();
        assert_eq!(zone_two.players[&alice_id].health, 55.0);
        // A transfer with only some ids already present is a real conflict.
        let mut partial = transfer.clone();
        partial.players[0].profile.id = (1u64 << 32) | 99;
        assert!(zone_two.import_zone_transfer(partial).is_err());
        let raw = zone_two.raw_state();
        assert_eq!(raw.players.len(), 3);
        assert!(raw
            .players
            .iter()
            .any(|player| player.id == alice_id && *player.name == *"Alice"));
        assert_eq!(raw.vehicles.len(), 1);
    }

    #[test]
    fn account_character_follows_live_handoff_and_saves_on_target_leave() {
        let mut zone_one = Core::new("zone1", 0);
        zone_one.set_zone_id(ZoneId(1));
        zone_one.enable_test_accounts();
        let account = test_identity(21);
        let (player_id, profile) = zone_one.join_account("Alice", Some(&account)).unwrap();
        assert_eq!(profile.balance, 0);
        assert_eq!(zone_one.players[&player_id].account_id, Some(21));
        assert!(zone_one.economy_grant(player_id, 250));
        let transfer = zone_one.export_zone_transfer(player_id).unwrap();
        assert_eq!(zone_one.remove_zone_transfer(&transfer), 1);
        assert_eq!(zone_one.progress["alice"].balance, 250);

        // The target zone never saw this character row from a database load.
        let mut zone_two = Core::new("zone2", 0);
        zone_two.set_zone_id(ZoneId(2));
        zone_two.enable_test_accounts();
        assert_eq!(
            zone_two.import_zone_transfer(transfer).unwrap(),
            vec![player_id]
        );
        assert!(zone_two.is_handoff_imported(player_id));
        assert_eq!(zone_two.accounts_here(), HashMap::from([(21, player_id)]));
        assert_eq!(zone_two.character_names.get("alice"), Some(&Some(21)));
        assert_eq!(zone_two.players[&player_id].account_id, Some(21));
        assert_eq!(zone_two.characters[&21].balance, 250);

        assert!(zone_two.economy_grant(player_id, 75));
        zone_two.leave(player_id);
        assert!(!zone_two.is_handoff_imported(player_id));
        assert!(zone_two.accounts_here().is_empty());
        assert_eq!(zone_two.characters[&21].balance, 325);
        assert_eq!(zone_two.progress["alice"].balance, 325);
    }

    #[test]
    fn shared_zone_progression_saves_keep_other_zones_records() {
        let path = std::env::temp_dir().join(format!(
            "pnet-zone-progression-{}-{}.json",
            std::process::id(),
            now_ms()
        ));
        let _ = std::fs::remove_file(&path);

        let mut zone_one = Core::new("zone1", 0);
        zone_one.set_zone_id(ZoneId(1));
        zone_one.load_progression(&path).unwrap();
        let (alice, _) = zone_one.join("Alice").unwrap();
        assert!(zone_one.economy_grant(alice, 100));
        let (carol, _) = zone_one.join("Carol").unwrap();
        assert!(zone_one.economy_grant(carol, 50));
        zone_one.save_progression().unwrap();

        let mut zone_two = Core::new("zone2", 0);
        zone_two.set_zone_id(ZoneId(2));
        zone_two.load_progression(&path).unwrap();
        let (bob, _) = zone_two.join("Bob").unwrap();
        assert!(zone_two.economy_grant(bob, 200));
        zone_two.save_progression().unwrap();

        // Zone one still has the file as it was before Bob joined; saving it
        // again must merge Bob in rather than erase him.
        zone_one.save_progression().unwrap();

        let mut restarted = Core::new("restarted", 0);
        restarted.load_progression(&path).unwrap();
        assert_eq!(restarted.progress["alice"].balance, 100);
        assert_eq!(restarted.progress["bob"].balance, 200);
        assert_eq!(restarted.progress["carol"].balance, 50);
        let _ = std::fs::remove_file(&path);
    }
}
