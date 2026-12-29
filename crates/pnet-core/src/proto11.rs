//! Protocol 11 state wire ("cells"): every player in range, no fixed number,
//! at a bounded cost per receiver.
//!
//! Protocol 10 picks the nearest N entities for each player and encodes them
//! against what that player confirmed. The work grows with players times N, so
//! N had to stay small (64). Here the world is encoded once per frame and
//! receivers copy from it:
//!
//! * Each entity becomes one self-contained record of about 20 bytes. It is
//!   written once per frame, whoever will receive it.
//! * Records lie in memory by map cell, on seven grids (4 m to 256 m cells).
//!   What a receiver gets is a handful of ready byte ranges.
//! * Receivers in the same cell get the same bytes, so a crowd shares the work.
//! * Everyone in range is sent. Distance decides how often: the players around
//!   you are in every frame, from 64 m on every second one, from 128 m on every
//!   fourth. When that does not fit the budget the far rings get slower first.
//!   Each doubling of the distance costs about the same bytes, so ten times the
//!   crowd costs a few more, not ten times.
//! * Who did not move or do anything since the last frame is left out and
//!   repeated only now and then.
//! * Who sits in a car is where the car is. Its record comes with every frame,
//!   his own with one in four (0.5.0): in traffic that is a third less.
//! * What a receiver was told is not said again (0.5.0). The states of a game's
//!   pedestrians come ten times a second and frames sixty times: each state is
//!   sent once, in the first frame there is after it. See [`Span`].
//! * Nothing refers to an earlier frame. A lost datagram costs one update of
//!   the players in it; there are no keyframes, confirmations or baselines, and
//!   the server remembers nothing per receiver but a frame counter.
//! * What rarely changes (name, model, level) is asked for once by the client
//!   when it sees an entity it does not know, or one whose one-byte revision
//!   changed.
//!
//! A datagram stands on its own: `[kind][number u32][part][parts][time u48]
//! [interval][id base u32]`, then blocks until its end.

use std::collections::HashMap;
use std::hash::{BuildHasherDefault, Hasher};
use std::sync::atomic::{AtomicU32, Ordering::Relaxed};
use std::sync::{Arc, Mutex, OnceLock};

use crate::game_protocol::{
    NpcSnapshot, Vec3, VehicleSnapshot, WorldSnapshot, FLAG_AIMING, FLAG_SHOOTING, NPC_KIND_PED, NPC_KIND_VEHICLE,
};
use crate::npcs;
use crate::packet::MAX_PLAIN;
use crate::proto10::{
    aged, clip_name, get_vel, newer, pack_quat, put_var, put_vel, put_zig, quant_pitch, quant_pos,
    quant_vel, quant_yaw, true_rotation, ClientState, NpcQ, PlayerQ, PlayerState, RawState, Reader,
    VehicleQ, DENSITY_STEPS, MAX_OCCUPANTS,
};

/// Game Hello version that asks for this state wire.
pub const STATE11_VERSION: u16 = 11;
/// Server to client: one datagram of state.
pub const KIND_STATE11: u8 = 23;
/// Client to server: entities whose name and model the client does not have.
pub const KIND_WANT11: u8 = 24;
/// Client to server (0.4.0): players the client wants in every frame, however
/// far away they are: whom he aims at, and who shot at him. Servers before
/// 0.4.0 do not know it and pass over it.
pub const KIND_WATCH11: u8 = 25;

/// Side of the finest cell: 4 m, in position units of 2 cm.
const FINE: i32 = 200;
/// Grids: cells of 4 m << 0..=6.
const LEVELS: usize = 7;
const COARSEST: usize = LEVELS - 1;
/// Cells of 64 m, what density is counted in.
const OPEN_LEVEL: usize = 4;
/// Cells of 128 m: the closest ring where players are not crowded. Everybody in
/// the same one gets the same bytes, so this is also how much work a server
/// saves on an open map: at 60,000 players six of them share one.
const WIDE_LEVEL: usize = 5;
/// Record positions are relative to the 256 m cell they are in.
const REGION: i32 = FINE << COARSEST;
const ORIGIN: i32 = 32_768;
/// The slowest ring is sent once in this many frames.
const PHASES: u32 = 64;
const MAX_LOG: u32 = 6;
/// Who does not move is repeated once in this many frames (1 << 3), and who
/// rides along once in 1 << 2.
const STILL_LOG: u32 = 3;
const RIDE_LOG: u32 = 2;

const HEADER: usize = 18;
const BLOCK_HEADER: usize = 5;
/// Kept free in the first datagram for the receiver's own part.
const OWN_ROOM: usize = 130;
/// Occupants of the receiver's own car that travel with him in every frame.
const PINNED: usize = 8;
/// Players that one client may watch, and for how long one request holds.
pub const WATCHED: usize = 6;
const WATCH_MS: u64 = 1_500;

const PLAYERS: u8 = 0;
const VEHICLES: u8 = 1;
const NPCS: u8 = 2;
const TAG_NAMES: u8 = 0x80;
/// In a block's tag: these did not move, and will not until a record in another
/// kind of block says so.
const TAG_STILL: u8 = 8;

const OWN_WORLD: u8 = 1;
const OWN_VEHICLE: u8 = 2;
/// The players he watches follow. Only for a client that asked for it: one
/// that does not know of it could not read on.
const OWN_WATCHED: u8 = 4;
/// Nothing follows for this one: the server takes the client's states packed
/// (`moves`, 0.5.0). Older clients pass over it.
const OWN_PACKS: u8 = 8;

/// Entities one request may name, and requests remembered per session.
pub const MAX_WANT: usize = 120;
const MAX_WANTED: usize = 512;

/// What a receiver may see and how much of it per frame.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CellView {
    pub player_radius: f32,
    pub vehicle_radius: f32,
    /// Bytes of other players, cars and NPCs per frame.
    pub bytes: usize,
    /// How many times more rarely than usual everybody comes who is not near,
    /// as a power of two (`throttle::Stage::thin`).
    pub thin: u32,
    /// Frames from one of the receiver's to his next, as a power of two. Filled
    /// in by [`CellSession::encode`], which knows which ones he got.
    pub missed: u32,
}

impl Default for CellView {
    fn default() -> Self {
        Self {
            player_radius: 350.0,
            vehicle_radius: 450.0,
            bytes: 2_600,
            thin: 0,
            missed: 0,
        }
    }
}

// ---------------------------------------------------------------------------
// Small helpers
// ---------------------------------------------------------------------------

/// A multiply hash for ids that come from the server itself.
#[derive(Default, Clone, Copy)]
pub struct IdHasher(u64);

impl Hasher for IdHasher {
    fn finish(&self) -> u64 {
        self.0
    }
    fn write(&mut self, bytes: &[u8]) {
        for byte in bytes {
            self.write_u64(*byte as u64);
        }
    }
    fn write_u8(&mut self, v: u8) {
        self.write_u64(v as u64);
    }
    fn write_u32(&mut self, v: u32) {
        self.write_u64(v as u64);
    }
    fn write_u64(&mut self, v: u64) {
        let mixed = (self.0.rotate_left(5) ^ v).wrapping_mul(0x9e37_79b9_7f4a_7c15);
        self.0 = mixed ^ (mixed >> 32);
    }
}

type IdMap<K, V> = HashMap<K, V, BuildHasherDefault<IdHasher>>;

fn mix(v: u64) -> u64 {
    let v = (v ^ (v >> 33)).wrapping_mul(0xff51_afd7_ed55_8ccd);
    v ^ (v >> 33)
}

/// Player and vehicle ids are `zone << 32 | number`, and the numbers of one
/// server start somewhere in the millions. What goes over the wire is the
/// number counted from the frame's base with the zone in the low bits: two or
/// three bytes instead of six.
fn put_id(out: &mut Vec<u8>, base: u32, id: u64) {
    let (zone, number) = (id >> 32, id as u32);
    match number.checked_sub(base) {
        Some(number) if zone < 30 => put_var(out, (number as u64) << 5 | zone),
        _ if id == 0 => out.push(30),
        _ => {
            out.push(31);
            put_var(out, id);
        }
    }
}

fn get_id(r: &mut Reader, base: u32) -> Option<u64> {
    let v = r.var()?;
    match v & 31 {
        30 => (v == 30).then_some(0),
        31 if v == 31 => r.var(),
        31 => None,
        zone => {
            let number = u32::try_from(v >> 5).ok()?.checked_add(base)?;
            Some(zone << 32 | number as u64)
        }
    }
}

/// Velocity on the wire: 5 cm/s, so a walk is one byte an axis.
fn slow(v: [i16; 3]) -> [i16; 3] {
    v.map(|v| ((v as i32 + 2 * (v as i32).signum()) / 5) as i16)
}

fn fast(v: [i16; 3]) -> [i16; 3] {
    v.map(|v| v.saturating_mul(5))
}

fn spread(v: u32) -> u32 {
    let mut v = v & 0xffff;
    v = (v | v << 8) & 0x00ff_00ff;
    v = (v | v << 4) & 0x0f0f_0f0f;
    v = (v | v << 2) & 0x3333_3333;
    (v | v << 1) & 0x5555_5555
}

fn code(x: u32, y: u32) -> u32 {
    spread(x) | spread(y) << 1
}

/// The finest cell of a position, 0..65,535 on both axes (131 km each way).
fn fine_cell(v: i32) -> i32 {
    (v.div_euclid(FINE) + ORIGIN).clamp(0, 65_535)
}

/// The frame slot of an entity, spread evenly whatever the ids are.
fn phase_of(id: u64) -> u8 {
    (mix(id) >> 58) as u8
}

/// The slots (0..64) that frame `pass` carries when everything is sent once in
/// `1 << log` frames. Halving the rate keeps every second appointment.
fn slots(log: u32, pass: u32) -> (u8, u8) {
    if log == 0 {
        return (0, PHASES as u8);
    }
    let turn = pass & ((1 << log) - 1);
    let first = (turn.reverse_bits() >> (32 - log)) << (MAX_LOG - log);
    (first as u8, (first + (PHASES >> log)) as u8)
}

fn put_time(out: &mut Vec<u8>, ms: u64) {
    out.extend_from_slice(&ms.to_le_bytes()[..6]);
}

fn get_time(r: &mut Reader) -> Option<u64> {
    let mut bytes = [0u8; 8];
    bytes[..6].copy_from_slice(r.take(6)?);
    Some(u64::from_le_bytes(bytes))
}

/// Health and armour in halves; what is alive never rounds to dead.
fn put_half(out: &mut Vec<u8>, v: f32) {
    let v = if v.is_finite() { v.max(0.0) } else { 0.0 };
    put_var(out, (v * 2.0).ceil().min(1.0e9) as u64);
}

fn get_half(r: &mut Reader) -> Option<f32> {
    Some(r.var32()? as f32 / 2.0)
}

// ---------------------------------------------------------------------------
// Records
// ---------------------------------------------------------------------------

const P_MOVING: u8 = 1;
const P_PITCH: u8 = 2;
const P_VEHICLE: u8 = 4;
const P_HEALTH: u8 = 8;
const P_ARMOR: u8 = 16;
const P_WEAPON: u8 = 32;
const P_FLAGS: u8 = 64;
const P_LONG_AGE: u8 = 128;

fn name_rev(p: &PlayerState) -> u8 {
    let mut h = mix(p.model ^ (p.character_hash as u64) << 17 ^ (p.level as u64) << 49);
    for part in p.name.as_bytes().chunks(8) {
        let mut word = [0u8; 8];
        word[..part.len()].copy_from_slice(part);
        h = mix(h ^ u64::from_le_bytes(word)).wrapping_add(part.len() as u64);
    }
    (h >> 40) as u8
}

fn car_rev(model: u64, owner: u64) -> u8 {
    (mix(model ^ owner.rotate_left(23)) >> 40) as u8
}

fn npc_rev(model: u64, owner: u64, kind: u8) -> u8 {
    (mix(model ^ owner.rotate_left(23) ^ (kind as u64) << 60) >> 40) as u8
}

/// Position inside its 256 m region, and height.
fn put_pos(out: &mut Vec<u8>, pos: [i32; 3]) {
    for axis in 0..2 {
        let inside = pos[axis].rem_euclid(REGION) as u16;
        out.extend_from_slice(&inside.to_le_bytes());
    }
    put_zig(out, pos[2] as i64);
}

fn get_pos(r: &mut Reader, region: (u32, u32)) -> Option<[i32; 3]> {
    let mut pos = [0i32; 3];
    for (axis, cell) in [region.0, region.1].into_iter().enumerate() {
        let inside = u16::from_le_bytes(r.take(2)?.try_into().ok()?) as i32;
        if inside >= REGION {
            return None;
        }
        pos[axis] = (cell as i32 - (ORIGIN >> COARSEST)) * REGION + inside;
    }
    pos[2] = i32::try_from(r.zig()?).ok()?;
    Some(pos)
}

fn region_of(pos: [i32; 3]) -> (u32, u32) {
    (
        (fine_cell(pos[0]) >> COARSEST) as u32,
        (fine_cell(pos[1]) >> COARSEST) as u32,
    )
}

fn put_region(out: &mut Vec<u8>, region: (u32, u32)) {
    let packed = region.0 | region.1 << 10;
    out.extend_from_slice(&packed.to_le_bytes()[..3]);
}

fn get_region(r: &mut Reader) -> Option<(u32, u32)> {
    let b = r.take(3)?;
    let packed = b[0] as u32 | (b[1] as u32) << 8 | (b[2] as u32) << 16;
    (packed < 1 << 20).then_some((packed & 1023, packed >> 10))
}

fn put_age(out: &mut Vec<u8>, long: bool, age: u16) {
    if long {
        out.extend_from_slice(&age.to_le_bytes());
    } else {
        out.push(age as u8);
    }
}

fn get_age(r: &mut Reader, long: bool) -> Option<u16> {
    if long {
        Some(u16::from_le_bytes(r.take(2)?.try_into().ok()?))
    } else {
        r.u8().map(u16::from)
    }
}

fn put_player(out: &mut Vec<u8>, base: u32, p: &PlayerState, pos: [i32; 3]) {
    let vel = slow(quant_vel(p.velocity));
    let pitch = quant_pitch(p.pitch);
    let bit = |on: bool, bit: u8| if on { bit } else { 0 };
    let mask = bit(vel != [0; 3], P_MOVING)
        | bit(pitch != 0, P_PITCH)
        | bit(p.vehicle_id != 0, P_VEHICLE)
        | bit(p.health != 100.0, P_HEALTH)
        | bit(p.armor != 0.0, P_ARMOR)
        | bit(p.weapon != 0, P_WEAPON)
        | bit(p.flags != 1, P_FLAGS)
        | bit(p.age_ms > 255, P_LONG_AGE);
    put_id(out, base, p.id);
    out.push(name_rev(p));
    out.push(mask);
    out.push(p.seq as u8);
    put_age(out, mask & P_LONG_AGE != 0, p.age_ms);
    put_pos(out, pos);
    out.extend_from_slice(&quant_yaw(p.yaw).to_le_bytes());
    if mask & P_MOVING != 0 {
        put_vel(out, &vel, &[0; 3]);
    }
    if mask & P_PITCH != 0 {
        put_zig(out, pitch as i64);
    }
    if mask & P_VEHICLE != 0 {
        put_id(out, base, p.vehicle_id);
        out.push(p.seat);
    }
    if mask & P_HEALTH != 0 {
        put_half(out, p.health);
    }
    if mask & P_ARMOR != 0 {
        put_half(out, p.armor);
    }
    if mask & P_WEAPON != 0 {
        put_var(out, p.weapon as u64);
    }
    if mask & P_FLAGS != 0 {
        put_var(out, p.flags as u64);
    }
}

/// A decoded record: the entity without its name and model, and the revision
/// of those.
fn get_player(r: &mut Reader, base: u32, region: (u32, u32)) -> Option<(PlayerQ, u8)> {
    let id = get_id(r, base)?;
    let rev = r.u8()?;
    let mask = r.u8()?;
    let seq = r.u8()? as u32;
    let age = get_age(r, mask & P_LONG_AGE != 0)?;
    let pos = get_pos(r, region)?;
    let yaw = u16::from_le_bytes(r.take(2)?.try_into().ok()?);
    let vel = if mask & P_MOVING != 0 {
        fast(get_vel(r, &[0; 3])?)
    } else {
        [0; 3]
    };
    let pitch = if mask & P_PITCH != 0 {
        i32::try_from(r.zig()?).ok()?
    } else {
        0
    };
    let (vehicle_id, seat) = if mask & P_VEHICLE != 0 {
        (get_id(r, base)?, r.u8()?)
    } else {
        (0, 0)
    };
    let health = if mask & P_HEALTH != 0 { get_half(r)? } else { 100.0 };
    let armor = if mask & P_ARMOR != 0 { get_half(r)? } else { 0.0 };
    let weapon = if mask & P_WEAPON != 0 { r.var32()? } else { 0 };
    let flags = if mask & P_FLAGS != 0 { r.var32()? } else { 1 };
    Some((
        PlayerQ {
            id,
            pos,
            vel,
            yaw,
            pitch,
            health: health.to_bits(),
            armor: armor.to_bits(),
            weapon,
            flags,
            vehicle_id,
            seat,
            seq,
            age,
            character_hash: 0,
            model: 0,
            level: 0,
            xp: 0,
            name: Arc::from(""),
        },
        rev,
    ))
}

const V_MOVING: u8 = 1;
const V_HEALTH: u8 = 2;
const V_DOORS: u8 = 4;
const V_FLAGS: u8 = 8;
const V_PEOPLE: u8 = 16;
const V_HONK: u8 = 32;
const V_ENGINE: u8 = 64;
const V_LONG_AGE: u8 = 128;

fn put_vehicle(out: &mut Vec<u8>, base: u32, v: &VehicleSnapshot, pos: [i32; 3]) {
    let vel = slow(quant_vel(v.velocity));
    let bit = |on: bool, bit: u8| if on { bit } else { 0 };
    let mask = bit(vel != [0; 3], V_MOVING)
        | bit(v.health != 1000.0, V_HEALTH)
        | bit(v.doors != 0, V_DOORS)
        | bit(v.flags != 0, V_FLAGS)
        | bit(v.driver != 0 || !v.occupants.is_empty(), V_PEOPLE)
        | bit(v.honk, V_HONK)
        | bit(v.engine, V_ENGINE)
        | bit(v.age_ms > 255, V_LONG_AGE);
    put_id(out, base, v.id);
    out.push(car_rev(v.model, v.owner));
    out.push(mask);
    out.push(v.seq as u8);
    put_age(out, mask & V_LONG_AGE != 0, v.age_ms);
    put_pos(out, pos);
    out.extend_from_slice(&pack_quat(true_rotation(v.rotation)).to_le_bytes());
    if mask & V_MOVING != 0 {
        put_vel(out, &vel, &[0; 3]);
    }
    if mask & V_HEALTH != 0 {
        out.extend_from_slice(&v.health.to_le_bytes());
    }
    if mask & V_DOORS != 0 {
        out.push(v.doors);
    }
    if mask & V_FLAGS != 0 {
        put_var(out, v.flags as u64);
    }
    if mask & V_PEOPLE != 0 {
        put_id(out, base, v.driver);
        let people = &v.occupants[..v.occupants.len().min(MAX_OCCUPANTS)];
        out.push(people.len() as u8);
        for o in people {
            out.push(o.seat);
            put_id(out, base, o.player);
        }
    }
}

fn get_vehicle(r: &mut Reader, base: u32, region: (u32, u32)) -> Option<(VehicleQ, u8)> {
    let id = get_id(r, base)?;
    let rev = r.u8()?;
    let mask = r.u8()?;
    let seq = r.u8()? as u32;
    let age = get_age(r, mask & V_LONG_AGE != 0)?;
    let pos = get_pos(r, region)?;
    let rot = r.u32()?;
    let vel = if mask & V_MOVING != 0 {
        fast(get_vel(r, &[0; 3])?)
    } else {
        [0; 3]
    };
    let health = if mask & V_HEALTH != 0 {
        r.u32()?
    } else {
        1000f32.to_bits()
    };
    let doors = if mask & V_DOORS != 0 { r.u8()? } else { 0 };
    let flags = if mask & V_FLAGS != 0 { r.var32()? } else { 0 };
    let mut driver = 0;
    let mut occupants = Vec::new();
    if mask & V_PEOPLE != 0 {
        driver = get_id(r, base)?;
        let count = r.u8()? as usize;
        if count > MAX_OCCUPANTS {
            return None;
        }
        for _ in 0..count {
            occupants.push((r.u8()?, get_id(r, base)?));
        }
    }
    Some((
        VehicleQ {
            id,
            pos,
            rot,
            vel,
            seq,
            age,
            flags,
            doors,
            bits: (mask & V_HONK != 0) as u8 | ((mask & V_ENGINE != 0) as u8) << 1,
            health,
            driver,
            occupants,
            owner: 0,
            model: 0,
        },
        rev,
    ))
}

const N_MOVING: u8 = 1;
const N_PITCH: u8 = 2;
const N_VEHICLE: u8 = 4;
const N_FLAGS: u8 = 8;
const N_LONG_AGE: u8 = 128;

fn put_npc(out: &mut Vec<u8>, n: &NpcSnapshot, pos: [i32; 3]) {
    let vel = slow(quant_vel(n.velocity));
    let pitch = quant_pitch(n.pitch);
    let bit = |on: bool, bit: u8| if on { bit } else { 0 };
    let mask = bit(vel != [0; 3], N_MOVING)
        | bit(pitch != 0, N_PITCH)
        | bit(n.vehicle != 0 || n.seat != 0, N_VEHICLE)
        | bit(n.flags != 0, N_FLAGS)
        | bit(n.age_ms > 255, N_LONG_AGE);
    put_var(out, n.id as u64);
    out.push(npc_rev(n.model, n.owner, n.kind));
    out.push(mask);
    put_age(out, mask & N_LONG_AGE != 0, n.age_ms);
    put_pos(out, pos);
    out.extend_from_slice(&quant_yaw(n.yaw).to_le_bytes());
    if mask & N_MOVING != 0 {
        put_vel(out, &vel, &[0; 3]);
    }
    if mask & N_PITCH != 0 {
        put_zig(out, pitch as i64);
    }
    if mask & N_VEHICLE != 0 {
        put_var(out, n.vehicle as u64);
        out.push(n.seat);
    }
    if mask & N_FLAGS != 0 {
        put_var(out, n.flags as u64);
    }
}

fn get_npc(r: &mut Reader, region: (u32, u32)) -> Option<(NpcQ, u8)> {
    let id = r.var32()? as u64;
    let rev = r.u8()?;
    let mask = r.u8()?;
    let age = get_age(r, mask & N_LONG_AGE != 0)?;
    let pos = get_pos(r, region)?;
    let yaw = u16::from_le_bytes(r.take(2)?.try_into().ok()?);
    let vel = if mask & N_MOVING != 0 {
        fast(get_vel(r, &[0; 3])?)
    } else {
        [0; 3]
    };
    let pitch = if mask & N_PITCH != 0 {
        i32::try_from(r.zig()?).ok()?
    } else {
        0
    };
    let (vehicle, seat) = if mask & N_VEHICLE != 0 {
        (r.var32()?, r.u8()?)
    } else {
        (0, 0)
    };
    let flags = if mask & N_FLAGS != 0 { r.var32()? } else { 0 };
    Some((
        NpcQ {
            id,
            pos,
            vel,
            yaw,
            pitch,
            age,
            flags,
            owner: 0,
            vehicle,
            seat,
            kind: 0,
            model: 0,
        },
        rev,
    ))
}

// ---------------------------------------------------------------------------
// The shared frame
// ---------------------------------------------------------------------------

/// The records of one cell, in parts. First who moved lately, by how many frames
/// ago his state came up: part 0 is this one, part `n` those from `1 << (n - 1)`
/// to `1 << n`. A ring that is sent once in `1 << n` frames leaves out everybody
/// behind part `n`, since it had its turn while his state was here already.
/// Then who only rides along, and last who did not move.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Span {
    from: u32,
    ends: [u32; STILL],
    to: u32,
    /// Bytes a frame of those who move, when everybody is sent no more often
    /// than he has something new.
    own: u32,
}

/// The parts of a cell behind those who move.
const RIDING: usize = 7;
const STILL: usize = 8;
/// From here on a state is so old that the next one is late: it is sent again as
/// seldom as those who stand, so that nobody takes the entity for gone.
const OVERDUE: usize = 4;

impl Span {
    fn is_empty(&self) -> bool {
        self.to == self.from
    }

    fn part(&self, n: usize) -> (u32, u32) {
        (
            if n == 0 { self.from } else { self.ends[n - 1] },
            if n == STILL { self.to } else { self.ends[n] },
        )
    }
}

/// The part for a state that came up so many frames ago.
fn part_of(frames: u32) -> usize {
    ((u32::BITS - frames.leading_zeros()) as usize).min(RIDING - 1)
}

/// Bytes of a ring or a cell in one frame.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Cost {
    /// When everybody is in every frame.
    all: usize,
    /// And when he is only as often as he has something new.
    own: usize,
}

impl Cost {
    /// For a ring that is sent once in `1 << log` frames.
    fn at(&self, log: u32) -> usize {
        (self.all >> log).min(self.own)
    }

    /// With a cell's share of the headers.
    fn with_header(self) -> Self {
        Self {
            all: self.all + 2,
            own: self.own + 2,
        }
    }

    fn add(&mut self, other: Cost) {
        self.all += other.all;
        self.own += other.own;
    }
}

/// An entity's state: the frame that had it first, and how many frames lie
/// between two of them, as a power of two.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Since {
    serial: u32,
    pace: u8,
}

/// Cell -> range of records. Cells come in Morton order, so the 64 cells of an
/// 8 x 8 block are neighbours in the list too: the table finds a block, one
/// word says which of its cells hold somebody, and counting bits gives the
/// place. Most of the map is empty, and an empty cell costs one bit test.
#[derive(Default)]
struct Table {
    /// Block, its cells, and where the first of them is in `spans`.
    blocks: Vec<(u32, u32, u64)>,
    spans: Vec<Span>,
    shift: u32,
}

/// The block looked at last: a ring asks for its cells block by block.
struct Cursor<'a> {
    table: &'a Table,
    block: u32,
    first: u32,
    cells: u64,
}

impl Table {
    fn build(cells: &[(u32, Span)]) -> Self {
        let mut found: Vec<(u32, u32, u64)> = Vec::with_capacity(cells.len() / 2 + 1);
        for (at, (key, _)) in cells.iter().enumerate() {
            match found.last_mut() {
                Some(last) if last.0 == key >> 6 => last.2 |= 1 << (key & 63),
                _ => found.push((key >> 6, at as u32, 1 << (key & 63))),
            }
        }
        let size = (found.len() * 2).next_power_of_two().max(8);
        let mut table = Self {
            blocks: vec![(0, 0, 0); size],
            spans: cells.iter().map(|(_, span)| *span).collect(),
            shift: 32 - size.trailing_zeros(),
        };
        for block in found {
            let mut at = table.slot(block.0);
            while table.blocks[at].2 != 0 {
                at = (at + 1) & (size - 1);
            }
            table.blocks[at] = block;
        }
        table
    }

    fn slot(&self, block: u32) -> usize {
        (block.wrapping_mul(0x9e37_79b1) >> self.shift) as usize
    }

    fn cursor(&self) -> Cursor<'_> {
        Cursor {
            table: self,
            block: u32::MAX,
            first: 0,
            cells: 0,
        }
    }
}

impl Table {
    /// Which of the cells with somebody in them this one is.
    fn index(&self, key: u32) -> Option<usize> {
        let mut cursor = self.cursor();
        if cursor.get(key).is_empty() {
            return None;
        }
        let below = cursor.cells & ((1u64 << (key & 63)) - 1);
        Some(cursor.first as usize + below.count_ones() as usize)
    }
}

impl Cursor<'_> {
    /// Empty when nobody is there.
    #[inline]
    fn get(&mut self, key: u32) -> Span {
        let block = key >> 6;
        if block != self.block {
            self.block = block;
            let mut at = self.table.slot(block);
            loop {
                let entry = self.table.blocks[at];
                if entry.2 == 0 || entry.0 == block {
                    (self.first, self.cells) = (entry.1, entry.2);
                    break;
                }
                at = (at + 1) & (self.table.blocks.len() - 1);
            }
        }
        let bit = 1u64 << (key & 63);
        if self.cells & bit == 0 {
            return Span::default();
        }
        self.table.spans[self.first as usize + (self.cells & (bit - 1)).count_ones() as usize]
    }
}

/// One grid: the records again, cell after cell and by frame slot inside each.
struct Level {
    bytes: Vec<u8>,
    off: Vec<u32>,
    phase: Vec<u8>,
    table: Table,
}

impl Level {
    /// The part of `from..to` that is due in these slots.
    fn due(&self, (from, to): (u32, u32), slots: (u8, u8)) -> (u32, u32) {
        if slots == (0, PHASES as u8) || from == to {
            return (from, to);
        }
        let list = &self.phase[from as usize..to as usize];
        let first = list.partition_point(|p| *p < slots.0) as u32;
        let last = list.partition_point(|p| *p < slots.1) as u32;
        (from + first, from + last)
    }

    fn len(&self, from: u32, to: u32) -> usize {
        (self.off[to as usize] - self.off[from as usize]) as usize
    }

    /// Bytes a frame of the full rate has from this cell.
    fn cost(&self, span: Span) -> Cost {
        let len = |(from, to)| self.len(from, to);
        let seldom = (len(span.part(RIDING)) >> RIDE_LOG) + (len(span.part(STILL)) >> STILL_LOG);
        Cost {
            all: self.len(span.from, span.ends[RIDING - 1]) + seldom,
            own: span.own as usize + seldom,
        }
    }
}

/// Where a player stands who has joined and not reported a position yet: in the
/// middle of the map, as far as the numbers go, and nowhere in the world.
/// Nobody is sent him: a wave of joins would show up there as a crowd.
pub fn is_landing(position: Vec3) -> bool {
    position.x.abs() < 0.01 && position.y.abs() < 0.01 && (position.z - 1.0).abs() < 0.01
}

/// Everything of one kind.
#[derive(Default)]
struct Layer {
    /// The records in the order of the source list.
    bytes: Vec<u8>,
    off: Vec<u32>,
    /// Part of the cell (see [`Span`]) `<< 6`, and frame slot.
    phase: Vec<u16>,
    /// See [`Since::pace`].
    pace: Vec<u8>,
    /// `finest cell << 32 | index`, sorted: every cell of every grid is a run.
    order: Vec<u64>,
    levels: [OnceLock<Level>; LEVELS],
}

impl Layer {
    fn build<E: Sync>(
        list: &[E],
        threads: usize,
        id: impl Fn(&E) -> u64 + Sync,
        at: impl Fn(&E) -> Vec3 + Sync,
        // Whether anybody is sent this one.
        there: impl Fn(&E) -> bool + Sync,
        // The part of a cell that the entity at this index belongs to, and how
        // often its states come.
        tells: impl Fn(usize) -> (usize, u8) + Sync,
        write: impl Fn(&mut Vec<u8>, &E, [i32; 3]) + Sync,
    ) -> Self {
        struct Piece {
            bytes: Vec<u8>,
            ends: Vec<u32>,
            phase: Vec<u16>,
            pace: Vec<u8>,
            order: Vec<u64>,
        }
        let encode = |first: usize, part: &[E]| {
            let mut piece = Piece {
                bytes: Vec::with_capacity(part.len() * 26),
                ends: Vec::with_capacity(part.len()),
                phase: Vec::with_capacity(part.len()),
                pace: Vec::with_capacity(part.len()),
                order: Vec::with_capacity(part.len()),
            };
            for (i, e) in part.iter().enumerate() {
                let pos = quant_pos(at(e));
                write(&mut piece.bytes, e, pos);
                piece.ends.push(piece.bytes.len() as u32);
                let (section, pace) = tells(first + i);
                piece.phase.push((section as u16) << 6 | phase_of(id(e)) as u16);
                piece.pace.push(pace);
                if !there(e) {
                    continue;
                }
                let cell = code(fine_cell(pos[0]) as u32, fine_cell(pos[1]) as u32);
                piece.order.push((cell as u64) << 32 | (first + i) as u64);
            }
            piece.order.sort_unstable();
            piece
        };
        let size = list.len().div_ceil(threads.max(1)).max(2_048);
        let mut pieces: Vec<Piece> = if list.len() <= size {
            vec![encode(0, list)]
        } else {
            std::thread::scope(|scope| {
                let running: Vec<_> = list
                    .chunks(size)
                    .enumerate()
                    .map(|(n, part)| {
                        let encode = &encode;
                        scope.spawn(move || encode(n * size, part))
                    })
                    .collect();
                running
                    .into_iter()
                    .map(|run| run.join().expect("encode a part of the world"))
                    .collect()
            })
        };
        let mut layer = Self::default();
        layer.off.reserve(list.len() + 1);
        layer.off.push(0);
        if pieces.len() == 1 {
            let piece = pieces.pop().expect("one piece");
            layer.bytes = piece.bytes;
            layer.off.extend(piece.ends);
            layer.phase = piece.phase;
            layer.pace = piece.pace;
            layer.order = piece.order;
            return layer;
        }
        for piece in &pieces {
            let base = layer.bytes.len() as u32;
            layer.bytes.extend_from_slice(&piece.bytes);
            layer.off.extend(piece.ends.iter().map(|end| base + end));
            layer.phase.extend_from_slice(&piece.phase);
            layer.pace.extend_from_slice(&piece.pace);
        }
        // Sorted runs: merge them two by two.
        let mut runs: Vec<Vec<u64>> = pieces.into_iter().map(|piece| piece.order).collect();
        while runs.len() > 1 {
            let mut next = Vec::with_capacity(runs.len().div_ceil(2));
            let mut left = runs.into_iter();
            while let Some(a) = left.next() {
                next.push(match left.next() {
                    Some(b) => merge(&a, &b),
                    None => a,
                });
            }
            runs = next;
        }
        layer.order = runs.pop().unwrap_or_default();
        layer
    }

    fn level(&self, level: usize) -> &Level {
        self.levels[level].get_or_init(|| {
            let n = self.order.len();
            let shift = 32 + 2 * level as u32;
            let mut out = Level {
                bytes: Vec::with_capacity(self.bytes.len()),
                off: Vec::with_capacity(n + 1),
                phase: Vec::with_capacity(n),
                table: Table::default(),
            };
            out.off.push(0);
            let mut cells: Vec<(u32, Span)> = Vec::new();
            let mut inside: Vec<(u16, u32)> = Vec::new();
            let mut from = 0;
            while from < n {
                let key = (self.order[from] >> shift) as u32;
                let mut to = from + 1;
                while to < n && (self.order[to] >> shift) as u32 == key {
                    to += 1;
                }
                inside.clear();
                inside.extend(self.order[from..to].iter().map(|entry| {
                    let index = *entry as u32;
                    (self.phase[index as usize], index)
                }));
                if inside.len() > 1 {
                    inside.sort_unstable();
                }
                let mut span = Span {
                    from: from as u32,
                    ends: [from as u32; STILL],
                    to: to as u32,
                    own: 0,
                };
                // In 1/32 bytes: a small record that comes seldom is not nothing.
                let mut own = 0u64;
                for (n, &(phase, index)) in inside.iter().enumerate() {
                    let (a, b) = (self.off[index as usize], self.off[index as usize + 1]);
                    out.bytes.extend_from_slice(&self.bytes[a as usize..b as usize]);
                    out.off.push(out.bytes.len() as u32);
                    out.phase.push((phase & 63) as u8);
                    let section = (phase >> 6) as usize;
                    if section < RIDING {
                        own += u64::from(b - a) << 5 >> self.pace[index as usize];
                    }
                    for end in &mut span.ends[section.min(STILL)..] {
                        *end = (from + n + 1) as u32;
                    }
                }
                span.own = (own >> 5) as u32;
                cells.push((key, span));
                from = to;
            }
            out.table = Table::build(&cells);
            out
        })
    }
}

fn merge(a: &[u64], b: &[u64]) -> Vec<u64> {
    let mut out = Vec::with_capacity(a.len() + b.len());
    let (mut i, mut j) = (0, 0);
    while i < a.len() && j < b.len() {
        if a[i] <= b[j] {
            out.push(a[i]);
            i += 1;
        } else {
            out.push(b[j]);
            j += 1;
        }
    }
    out.extend_from_slice(&a[i..]);
    out.extend_from_slice(&b[j..]);
    out
}

/// How long somebody who stopped still counts as moving: until every ring has
/// had its turn once, those from 128 m on with one frame in four. Before
/// 0.4.0 who was far away heard of it with the still ones, once in eight.
/// `interval_ms`: between two frames of a receiver, `thin`: as in [`CellView`],
/// `beat_ms`: between two of the server's.
pub fn moved_window_ms(interval_ms: u64, thin: u32, beat_ms: u64) -> u64 {
    (interval_ms * 4 << thin) + beat_ms + 10
}

/// Something about each entity of a list sorted by id, made from what it was in
/// the list before, if it was in there.
fn carry<E, S: Copy>(
    list: &[E],
    before: Option<(&[E], &[S])>,
    id: impl Fn(&E) -> u64,
    next: impl Fn(Option<(&E, S)>, &E) -> S,
) -> Vec<S> {
    let (old, had) = before.unwrap_or((&[], &[]));
    let mut at = 0;
    list.iter()
        .map(|e| {
            while at < old.len() && id(&old[at]) < id(e) {
                at += 1;
            }
            next(old.get(at).filter(|was| id(was) == id(e)).map(|was| (was, had[at])), e)
        })
        .collect()
}

/// When each entity last changed: now, unless the list before had the same.
fn changes<E>(
    list: &[E],
    before: Option<(&[E], &[u64])>,
    now: u64,
    id: impl Fn(&E) -> u64,
    same: impl Fn(&E, &E) -> bool,
) -> Vec<u64> {
    carry(list, before, id, |was, e| match was {
        Some((was, at)) if same(was, e) => at.min(now),
        _ => now,
    })
}

/// Since which frame each entity's state is here, and how far apart its states
/// come: at the pace of the last two, unless that was a pause.
fn states<E>(
    list: &[E],
    before: Option<(&[E], &[Since])>,
    serial: u32,
    id: impl Fn(&E) -> u64,
    same: impl Fn(&E, &E) -> bool,
) -> Vec<Since> {
    carry(list, before, id, |was, e| match was {
        Some((was, since)) if same(was, e) => since,
        Some((_, since)) => {
            let frames = serial.wrapping_sub(since.serial);
            // The nearest power of two: 7 frames are nearly 8. After a pause it is
            // what it was before.
            let pace = if frames <= 24 { (frames * 7 / 5).max(1).ilog2() as u8 } else { since.pace };
            Since { serial, pace }
        }
        None => Since { serial, pace: 0 },
    })
}

/// The same state as before, and nothing that the server itself changed.
fn same_player_state(a: &PlayerState, b: &PlayerState) -> bool {
    a.seq == b.seq
        && a.position == b.position
        && a.velocity == b.velocity
        && (a.health, a.armor) == (b.health, b.armor)
        && (a.flags, a.weapon, a.vehicle_id, a.seat) == (b.flags, b.weapon, b.vehicle_id, b.seat)
        && (a.model, a.character_hash, a.level, a.xp) == (b.model, b.character_hash, b.level, b.xp)
        && Arc::ptr_eq(&a.name, &b.name)
}

fn same_vehicle_state(a: &VehicleSnapshot, b: &VehicleSnapshot) -> bool {
    a.seq == b.seq
        && a.position == b.position
        && a.velocity == b.velocity
        && a.rotation == b.rotation
        && a.health == b.health
        && (a.doors, a.honk, a.engine, a.flags) == (b.doors, b.honk, b.engine, b.flags)
        && (a.driver, a.owner, a.model) == (b.driver, b.owner, b.model)
        && a.occupants == b.occupants
}

fn same_npc_state(a: &NpcSnapshot, b: &NpcSnapshot) -> bool {
    a.position == b.position
        && a.velocity == b.velocity
        && (a.yaw, a.pitch) == (b.yaw, b.pitch)
        && (a.flags, a.vehicle, a.seat, a.owner, a.model, a.kind) == (b.flags, b.vehicle, b.seat, b.owner, b.model, b.kind)
}

/// Who moves is never the same, however little it was since the last frame:
/// frames are closer together than their states.
fn stands(velocity: Vec3) -> bool {
    velocity.x.abs() <= 0.1 && velocity.y.abs() <= 0.1 && velocity.z.abs() <= 0.1
}

/// Everything others see of a player, but not his sample number and its age: a
/// player who stands still sends those too.
fn same_player(a: &PlayerState, b: &PlayerState) -> bool {
    let turned = (a.yaw - b.yaw).abs() > 0.02 || (a.pitch - b.pitch).abs() > 0.02;
    !turned
        && stands(b.velocity)
        && close_by(a.position, b.position, 0.02)
        && close_by(a.velocity, b.velocity, 0.05)
        && a.flags == b.flags
        && a.weapon == b.weapon
        && a.vehicle_id == b.vehicle_id
        && a.seat == b.seat
        && a.health == b.health
        && a.armor == b.armor
        && a.model == b.model
        && a.character_hash == b.character_hash
        && a.level == b.level
        && Arc::ptr_eq(&a.name, &b.name)
}

fn same_vehicle(a: &VehicleSnapshot, b: &VehicleSnapshot) -> bool {
    let (p, q) = (a.rotation, b.rotation);
    let turned = (p.x - q.x).abs() + (p.y - q.y).abs() + (p.z - q.z).abs() + (p.w - q.w).abs() > 0.004;
    !turned
        && stands(b.velocity)
        && close_by(a.position, b.position, 0.02)
        && close_by(a.velocity, b.velocity, 0.05)
        && a.health == b.health
        && (a.doors, a.honk, a.engine, a.flags) == (b.doors, b.honk, b.engine, b.flags)
        && (a.driver, a.owner, a.model) == (b.driver, b.owner, b.model)
        && a.occupants == b.occupants
}

fn same_npc(a: &NpcSnapshot, b: &NpcSnapshot) -> bool {
    (a.yaw - b.yaw).abs() <= 0.02
        && stands(b.velocity)
        && close_by(a.position, b.position, 0.02)
        && close_by(a.velocity, b.velocity, 0.05)
        && (a.flags, a.vehicle, a.seat, a.owner, a.model) == (b.flags, b.vehicle, b.seat, b.owner, b.model)
}

/// Nothing new about somebody in a car but where it is. Who aims or shoots out
/// of it has more to tell.
fn same_ride(a: &PlayerState, b: &PlayerState) -> bool {
    const BUSY: u32 = FLAG_AIMING | FLAG_SHOOTING;
    b.vehicle_id != 0
        && b.flags & BUSY == 0
        && (a.vehicle_id, a.seat, a.flags, a.weapon) == (b.vehicle_id, b.seat, b.flags, b.weapon)
        && a.health == b.health
        && a.armor == b.armor
        && a.model == b.model
        && a.character_hash == b.character_hash
        && a.level == b.level
        && Arc::ptr_eq(&a.name, &b.name)
}

fn same_npc_ride(a: &NpcSnapshot, b: &NpcSnapshot) -> bool {
    const BUSY: u32 = FLAG_AIMING | FLAG_SHOOTING;
    b.vehicle != 0
        && b.flags & BUSY == 0
        && (a.flags, a.vehicle, a.seat, a.owner, a.model) == (b.flags, b.vehicle, b.seat, b.owner, b.model)
}

fn close_by(a: Vec3, b: Vec3, within: f32) -> bool {
    (a.x - b.x).abs() <= within && (a.y - b.y).abs() <= within && (a.z - b.z).abs() <= within
}

/// What every receiver in one cell gets in one frame.
#[derive(Default)]
struct Body {
    /// Blocks for one datagram each. The first leaves `OWN_ROOM` free.
    parts: Vec<Vec<u8>>,
    /// NPCs on foot and NPC cars within the budget radius.
    peds: u32,
    cars: u32,
    /// Everyone in range, sent now or in a later frame.
    in_range: u32,
}

struct Blocks {
    parts: Vec<Vec<u8>>,
    /// Of the block being filled: its layer and rate, and region.
    open: Option<(u8, (u32, u32))>,
    count_at: usize,
    used: usize,
}

impl Blocks {
    fn new() -> Self {
        Self {
            parts: vec![Vec::with_capacity(MAX_PLAIN)],
            open: None,
            count_at: 0,
            used: 0,
        }
    }

    fn room(&self) -> usize {
        let limit = MAX_PLAIN - HEADER - if self.parts.len() == 1 { OWN_ROOM } else { 0 };
        limit.saturating_sub(self.parts.last().map_or(0, Vec::len))
    }

    fn copy(&mut self, tag: u8, region: (u32, u32), level: &Level, (mut from, to): (u32, u32)) {
        while from < to {
            let open = self.open == Some((tag, region))
                && self.parts.last().is_some_and(|part| part[self.count_at] < u8::MAX);
            let need = if open { 0 } else { BLOCK_HEADER };
            let start = level.off[from as usize];
            let room = self.room().saturating_sub(need);
            // As many whole records as fit.
            let most = to.min(from + 255);
            let mut end = most;
            if (level.off[end as usize] - start) as usize > room {
                let list = &level.off[from as usize + 1..=most as usize];
                end = from + list.partition_point(|off| (off - start) as usize <= room) as u32;
            }
            if end == from {
                self.parts.push(Vec::with_capacity(MAX_PLAIN));
                self.open = None;
                continue;
            }
            let part = self.parts.last_mut().expect("there is always a part");
            if !open {
                part.push(tag);
                put_region(part, region);
                self.count_at = part.len();
                part.push(0);
                self.open = Some((tag, region));
            }
            end = end.min(from + (u8::MAX - part[self.count_at]) as u32);
            part[self.count_at] += (end - from) as u8;
            let stop = level.off[end as usize];
            part.extend_from_slice(&level.bytes[start as usize..stop as usize]);
            self.used += need + (stop - start) as usize;
            from = end;
        }
    }
}

/// What the nearest nine cells may hold before a finer grid is used: about 35
/// players, all of them in every frame.
fn near_bytes(kind: u8, view: &CellView) -> usize {
    match kind {
        PLAYERS => view.bytes * 30 / 100,
        VEHICLES => view.bytes * 14 / 100,
        _ => view.bytes * 14 / 100,
    }
}

/// The widest grid may take twice as much: what it costs in bytes it saves
/// many times over in work.
fn near_limit(level: usize, near: usize) -> usize {
    near << (level == WIDE_LEVEL) as u32
}

/// The part of the view between two distances: cells of one grid, all sent at
/// one rate.
struct Ring<'a> {
    level: usize,
    cells: Cells<'a>,
    bytes: Cost,
    log: u32,
    /// Its rate when there is room, and how far away it begins, in finest cells.
    least: u32,
    away: f32,
}

/// What the nearest ring counts as, in sides of its cells: it is slowed down
/// only when the next one comes eight times as rarely as it could.
const NEAREST: f32 = 0.125;

/// How often each ring is sent, so that a frame fits `budget`.
///
/// Somebody twice as far away is seen half as well, so he may be twice as old:
/// the ring that is freshest for its distance is slowed down first. (Until
/// 0.3.0 it was the one that cost most. In a crowd those were the farthest,
/// and when they could not get any slower everybody else had to.)
fn choose_rates(rings: &mut Vec<Ring>, budget: usize) {
    let cost = |ring: &Ring, log: u32| ring.bytes.at(log) + BLOCK_HEADER;
    // The farthest are too many even at the slowest rate: the view gets
    // shorter, and those who are in it stay fresh.
    while rings.len() > 1 {
        let last = &rings[rings.len() - 1];
        let all: usize = rings.iter().map(|ring| cost(ring, MAX_LOG)).sum();
        if all <= budget && cost(last, MAX_LOG) <= budget * 2 / 5 {
            break;
        }
        rings.pop();
    }
    let mut total: usize = rings.iter().map(|ring| cost(ring, ring.log)).sum();
    while total > budget {
        let freshest = rings
            .iter()
            .enumerate()
            .filter(|(_, ring)| ring.log < MAX_LOG)
            .min_by(|(_, a), (_, b)| {
                let old = |ring: &Ring| (1u32 << ring.log) as f32 / ring.away;
                old(a).total_cmp(&old(b)).then(b.bytes.all.cmp(&a.bytes.all))
            })
            .map(|(at, _)| at);
        let Some(at) = freshest else {
            break;
        };
        // Nobody farther away comes more often.
        let log = rings[at].log + 1;
        for ring in rings[at..].iter_mut().filter(|ring| ring.log < log) {
            total = total + cost(ring, log) - cost(ring, ring.log);
            ring.log = log;
        }
    }
    // What is left goes to the nearest ones that it is enough for.
    let mut at = 0;
    while at < rings.len() {
        let least = rings[at].least.max(if at > 0 { rings[at - 1].log } else { 0 });
        let ring = &mut rings[at];
        let more = if ring.log > least { cost(ring, ring.log - 1) - cost(ring, ring.log) } else { usize::MAX };
        if total <= budget && more <= budget - total {
            total += more;
            ring.log -= 1;
        } else {
            at += 1;
        }
    }
}

/// Cells that hold somebody: where, who, and their bytes at the full rate.
#[derive(Default)]
struct RingCells {
    cells: Vec<(u32, u32, Span, Cost)>,
    bytes: Cost,
    /// On the last grid: how many cells out it goes.
    far: i32,
}

enum Cells<'a> {
    Shared(&'a RingCells),
    Own(RingCells),
}

impl Cells<'_> {
    fn get(&self) -> &RingCells {
        match self {
            Cells::Shared(cells) => cells,
            Cells::Own(cells) => cells,
        }
    }
}

/// What the receivers in one cell of a grid have in common, for each kind,
/// worked out by the first of them. Without it every one of 15,000 small cells
/// in a crowd looked through the same large ones around it.
#[derive(Default)]
struct Anchor {
    /// Bytes a frame of those in the nine cells around, plus one; zero: not
    /// known yet.
    nine: [AtomicU32; 3],
    ring: [OnceLock<Box<RingCells>>; 3],
}

/// The world of one moment, encoded once and shared by every receiver.
pub struct CellFrame {
    raw: Arc<RawState>,
    /// What ids are counted from.
    base: u32,
    /// When each player, vehicle and NPC last changed, in server time.
    changed: [Vec<u64>; 3],
    /// Since when each player and NPC only rides along. Now, for everybody else.
    rides: [Vec<u64>; 2],
    /// Counts the frames that were built one after another, and the one that had
    /// each player's, vehicle's and NPC's state first.
    serial: u32,
    news: [Vec<Since>; 3],
    layers: [Layer; 3],
    /// NPCs on foot and cars, per 64 m cell and per owner.
    npc_cells: IdMap<u32, (u16, u16)>,
    npc_owners: IdMap<u64, (u16, u16)>,
    npc_index: OnceLock<IdMap<u32, u32>>,
    cache: Vec<Mutex<IdMap<u64, Arc<Body>>>>,
    /// Per grid, for every cell with players in it.
    anchors: [OnceLock<Vec<Anchor>>; LEVELS],
    built_us: u64,
}

const CACHE_SHARDS: usize = 64;

impl CellFrame {
    /// `raw.players` and `raw.vehicles` sorted by id. `before` is the frame
    /// made last: who is the same as in there for longer than `window_ms`
    /// counts as still. [`moved_window_ms`] says how long that should be.
    pub fn build(raw: Arc<RawState>, threads: usize, before: Option<&CellFrame>, window_ms: u64) -> Self {
        let started = std::time::Instant::now();
        let base = raw
            .players
            .iter()
            .map(|p| p.id as u32)
            .chain(raw.vehicles.iter().map(|v| v.id as u32))
            .filter(|number| *number != 0)
            .min()
            .unwrap_or(0);
        let now = raw.server_time_ms;
        let old = before.map(|frame| (&*frame.raw, &frame.changed, &frame.rides));
        let serial = before.map_or(0, |frame| frame.serial.wrapping_add(1));
        let had = before.map(|frame| (&*frame.raw, &frame.news));
        let news = [
            states(&raw.players, had.map(|(raw, at)| (&raw.players[..], &at[0][..])), serial, |p| p.id, same_player_state),
            states(&raw.vehicles, had.map(|(raw, at)| (&raw.vehicles[..], &at[1][..])), serial, |v| v.id, same_vehicle_state),
            states(&raw.npcs, had.map(|(raw, at)| (&raw.npcs[..], &at[2][..])), serial, |n| n.id as u64, same_npc_state),
        ];
        let changed = [
            changes(&raw.players, old.map(|(raw, at, _)| (&raw.players[..], &at[0][..])), now, |p| p.id, same_player),
            changes(&raw.vehicles, old.map(|(raw, at, _)| (&raw.vehicles[..], &at[1][..])), now, |v| v.id, same_vehicle),
            changes(&raw.npcs, old.map(|(raw, at, _)| (&raw.npcs[..], &at[2][..])), now, |n| n.id as u64, same_npc),
        ];
        let rides = [
            changes(&raw.players, old.map(|(raw, _, at)| (&raw.players[..], &at[0][..])), now, |p| p.id, same_ride),
            changes(&raw.npcs, old.map(|(raw, _, at)| (&raw.npcs[..], &at[1][..])), now, |n| n.id as u64, same_npc_ride),
        ];
        let lately = |kind: usize| {
            let (at, ride) = (&changed[kind], [Some(&rides[0]), None, Some(&rides[1])][kind]);
            let news = &news[kind];
            move |index: usize| {
                let old = |at: &Vec<u64>| now.saturating_sub(at[index]) > window_ms;
                let Since { serial: first, pace } = news[index];
                let part = if old(at) {
                    STILL
                } else if ride.is_some_and(old) {
                    RIDING
                } else {
                    part_of(serial.wrapping_sub(first))
                };
                (part, pace)
            }
        };
        let players = Layer::build(
            &raw.players,
            threads,
            |p| p.id,
            |p| p.position,
            |p| !is_landing(p.position),
            lately(0),
            |out, p, pos| put_player(out, base, p, pos),
        );
        let vehicles = Layer::build(
            &raw.vehicles,
            threads,
            |v| v.id,
            |v| v.position,
            |_| true,
            lately(1),
            |out, v, pos| put_vehicle(out, base, v, pos),
        );
        let npcs = Layer::build(
            &raw.npcs,
            threads,
            |n| n.id as u64,
            |n| n.position,
            |_| true,
            lately(2),
            |out, n, pos| put_npc(out, n, pos),
        );
        let mut npc_cells: IdMap<u32, (u16, u16)> = IdMap::default();
        let mut npc_owners: IdMap<u64, (u16, u16)> = IdMap::default();
        for npc in &raw.npcs {
            let on_foot = (npc.kind == NPC_KIND_PED && npc.vehicle == 0) as u16;
            let car = (npc.kind == NPC_KIND_VEHICLE) as u16;
            let pos = quant_pos(npc.position);
            let cell = code(
                (fine_cell(pos[0]) >> OPEN_LEVEL) as u32,
                (fine_cell(pos[1]) >> OPEN_LEVEL) as u32,
            );
            for count in [
                npc_cells.entry(cell).or_default(),
                npc_owners.entry(npc.owner).or_default(),
            ] {
                count.0 = count.0.saturating_add(on_foot);
                count.1 = count.1.saturating_add(car);
            }
        }
        let frame = Self {
            layers: [players, vehicles, npcs],
            npc_cells,
            npc_owners,
            npc_index: OnceLock::new(),
            cache: (0..CACHE_SHARDS).map(|_| Mutex::default()).collect(),
            anchors: Default::default(),
            built_us: 0,
            base,
            changed,
            rides,
            serial,
            news,
            raw,
        };
        // The grids every open place uses. The finer ones are built by the
        // first receiver in a crowd.
        if threads > 1 && frame.raw.players.len() > 4_096 {
            std::thread::scope(|scope| {
                for level in OPEN_LEVEL..LEVELS {
                    let layer = &frame.layers[0];
                    scope.spawn(move || {
                        layer.level(level);
                    });
                }
            });
        }
        Self {
            built_us: started.elapsed().as_micros() as u64,
            ..frame
        }
    }

    /// The same for a state in any order, as a single server keeps it.
    pub fn from_raw(mut raw: RawState, threads: usize, before: Option<&CellFrame>, window_ms: u64) -> Self {
        raw.players.sort_unstable_by_key(|p| p.id);
        raw.players.dedup_by_key(|p| p.id);
        raw.vehicles.sort_unstable_by_key(|v| v.id);
        raw.vehicles.dedup_by_key(|v| v.id);
        raw.npcs.sort_unstable_by_key(|n| n.id);
        Self::build(Arc::new(raw), threads, before, window_ms)
    }

    pub fn raw(&self) -> &RawState {
        &self.raw
    }

    /// The 128 m cell a player stands in, as a number to take turns by.
    pub fn turn(&self, player_id: u64, guess: &mut u32) -> Option<u32> {
        let at = self.player(player_id, *guess)?;
        *guess = at;
        let pos = quant_pos(self.raw.players[at as usize].position);
        let cell = code(
            (fine_cell(pos[0]) >> WIDE_LEVEL) as u32,
            (fine_cell(pos[1]) >> WIDE_LEVEL) as u32,
        );
        Some((mix(cell as u64) >> 32) as u32)
    }

    pub fn built_us(&self) -> u64 {
        self.built_us
    }

    fn player(&self, id: u64, guess: u32) -> Option<u32> {
        let players = &self.raw.players;
        if players.get(guess as usize).is_some_and(|p| p.id == id) {
            return Some(guess);
        }
        players
            .binary_search_by_key(&id, |p| p.id)
            .ok()
            .map(|at| at as u32)
    }

    /// The players' cell around a receiver on one grid, with what others in
    /// it already worked out. `None` when he is not on the grid himself.
    fn anchor(&self, level: usize, at: (i32, i32)) -> Option<&Anchor> {
        let grid = self.layers[PLAYERS as usize].level(level);
        let anchors =
            self.anchors[level].get_or_init(|| (0..grid.table.spans.len()).map(|_| Anchor::default()).collect());
        let index = grid.table.index(code((at.0 >> level) as u32, (at.1 >> level) as u32))?;
        anchors.get(index)
    }

    /// Bytes at the full rate in the nine cells around a place.
    fn nine(&self, kind: usize, level: usize, at: (i32, i32), anchor: Option<&Anchor>) -> usize {
        if let Some(known) = anchor.map(|anchor| anchor.nine[kind].load(Relaxed)).filter(|known| *known != 0) {
            return known as usize - 1;
        }
        let grid = self.layers[kind].level(level);
        let mut table = grid.table.cursor();
        let mut bytes = 0;
        for (cx, cy) in around(at.0 >> level, at.1 >> level, level) {
            let span = table.get(code(cx, cy));
            bytes += if span.is_empty() { 0 } else { grid.cost(span).at(0) };
        }
        if let Some(anchor) = anchor {
            anchor.nine[kind].store(bytes as u32 + 1, Relaxed);
        }
        bytes
    }

    /// Where the grids become finer, for each kind: the coarsest grid whose
    /// nine cells around the receiver fit the budget for what is near.
    fn near_levels(&self, at: (i32, i32), view: &CellView) -> [usize; 3] {
        let mut near = [usize::MAX; 3];
        for level in (0..=WIDE_LEVEL).rev() {
            let anchor = self.anchor(level, at);
            let mut open = false;
            for kind in [PLAYERS, VEHICLES, NPCS] {
                let one = &mut near[kind as usize];
                if *one != usize::MAX {
                    continue;
                }
                let budget = near_limit(level, near_bytes(kind, view));
                let empty = self.layers[kind as usize].order.is_empty();
                if empty || level == 0 || self.nine(kind as usize, level, at, anchor) <= budget {
                    *one = level;
                } else {
                    open = true;
                }
            }
            if !open {
                break;
            }
        }
        near
    }

    /// The cells of one grid between the nine of that grid and the nine of the
    /// next one. On the last grid: those within `far` cells.
    fn ring_cells(&self, kind: usize, level: usize, at: (i32, i32), far: i32) -> RingCells {
        let grid = self.layers[kind].level(level);
        let mut table = grid.table.cursor();
        let mut ring = RingCells {
            cells: Vec::with_capacity(27),
            bytes: Cost::default(),
            far,
        };
        let most = 0xffff >> level;
        let mut add = |cx: i32, cy: i32| {
            if cx < 0 || cy < 0 || cx > most || cy > most {
                return;
            }
            let span = table.get(code(cx as u32, cy as u32));
            if !span.is_empty() {
                let bytes = grid.cost(span).with_header();
                ring.bytes.add(bytes);
                ring.cells.push((cx as u32, cy as u32, span, bytes));
            }
        };
        let (x, y) = (at.0 >> level, at.1 >> level);
        if level == COARSEST {
            for dy in -far..=far {
                for dx in -far..=far {
                    if dx.abs().max(dy.abs()) > 1 {
                        add(x + dx, y + dy);
                    }
                }
            }
            return ring;
        }
        let outer = (x >> 1, y >> 1);
        // Two by two, so cells of one region come together.
        for block in 0..9 {
            for sub in 0..4 {
                let cx = (outer.0 - 1 + block % 3) * 2 + (sub & 1);
                let cy = (outer.1 - 1 + block / 3) * 2 + (sub >> 1);
                if (cx - x).abs() > 1 || (cy - y).abs() > 1 {
                    add(cx, cy);
                }
            }
        }
        ring
    }

    /// Everyone of one kind in range, ring by ring outward, with the frames
    /// each ring is sent in chosen so that it fits `budget`.
    fn rings<'a>(
        &'a self,
        kind: u8,
        at: (i32, i32),
        near: usize,
        anchors: &[Option<&'a Anchor>; LEVELS],
        radius: f32,
        view: &CellView,
        budget: usize,
    ) -> Vec<Ring<'a>> {
        let layer = &self.layers[kind as usize];
        if layer.order.is_empty() {
            return Vec::new();
        }
        // Distance from the middle of the receiver's own cell to the nearest
        // point of another cell, in finest cells.
        let reach = radius / (FINE as f32 * crate::proto10::POS_STEP) + (1 << near) as f32;
        let middle = |v: i32| ((v >> near) << near) as f32 + (1 << near) as f32 / 2.0;
        let (mx, my) = (middle(at.0), middle(at.1));
        let close = |cx: u32, cy: u32, level: usize| {
            let gap = |c: u32, m: f32| {
                let from = (c << level) as f32;
                (from - m).max(m - from - (1 << level) as f32).max(0.0)
            };
            let (dx, dy) = (gap(cx, mx), gap(cy, my));
            dx * dx + dy * dy <= reach * reach
        };
        let mut rings: Vec<Ring> = Vec::with_capacity(LEVELS + 1);
        // `distance`: finest cells between the receiver's cell and this ring.
        let mut add = |level: usize, distance: i32, mut cells: Cells<'a>| {
            // Four and a quarter cells are the most a ring reaches out.
            if level == COARSEST || (1 << level) as f32 * 4.25 > reach {
                let all = cells.get();
                if all.cells.iter().any(|(cx, cy, ..)| !close(*cx, *cy, level)) {
                    let mut some = RingCells {
                        cells: Vec::with_capacity(all.cells.len()),
                        ..RingCells::default()
                    };
                    for cell in all.cells.iter().filter(|(cx, cy, ..)| close(*cx, *cy, level)) {
                        some.bytes.add(cell.3);
                        some.cells.push(*cell);
                    }
                    cells = Cells::Own(some);
                }
            }
            let bytes = cells.get().bytes;
            if bytes.all > 0 {
                let least = match distance {
                    ..16 => 0,
                    16..32 => 1 + view.thin,
                    _ => 2 + view.thin,
                };
                rings.push(Ring {
                    level,
                    cells,
                    bytes,
                    log: least,
                    least,
                    away: distance as f32,
                });
            }
        };
        // The nine cells around him.
        let grid = layer.level(near);
        let mut table = grid.table.cursor();
        let mut nine = RingCells {
            cells: Vec::with_capacity(9),
            ..RingCells::default()
        };
        for (cx, cy) in around(at.0 >> near, at.1 >> near, near) {
            let span = table.get(code(cx, cy));
            if !span.is_empty() {
                let bytes = grid.cost(span).with_header();
                nine.bytes.add(bytes);
                nine.cells.push((cx, cy, span, bytes));
            }
        }
        add(near, 0, Cells::Own(nine));
        // And the rings: the same for everybody in one cell of their grid, so
        // the first one there works it out.
        let size = REGION as f32 * crate::proto10::POS_STEP;
        let far = (radius / size).ceil() as i32;
        for level in near..LEVELS {
            if level == COARSEST && far <= 1 {
                break;
            }
            let ring = |far| self.ring_cells(kind as usize, level, at, far);
            let far = if level == COARSEST { far } else { 0 };
            let cells = match anchors[level].map(|anchor| anchor.ring[kind as usize].get_or_init(|| Box::new(ring(far)))) {
                Some(known) if known.far == far => Cells::Shared(known),
                _ => Cells::Own(ring(far)),
            };
            add(level, 1 << level, cells);
        }
        // In a packed crowd the nearest players alone can be too many: they
        // must leave room for the others.
        if let Some(first) = rings.first_mut().filter(|ring| ring.level == near) {
            let limit = near_limit(near, near_bytes(kind, view)) * 3 / 2;
            while first.log < MAX_LOG && first.bytes.at(first.log) > limit && budget > 0 {
                if first.bytes.at(first.log) <= budget / 3 {
                    break;
                }
                first.log += 1;
            }
            first.least = first.log;
            first.away = (1 << near) as f32 * NEAREST;
        }
        choose_rates(&mut rings, budget);
        // Whoever has something new less often than his ring has a turn costs the
        // same without waiting for it.
        for ring in &mut rings {
            let costs = ring.bytes.at(ring.log);
            while ring.log > 0 && ring.bytes.at(ring.log - 1) <= costs + costs / 16 {
                ring.log -= 1;
            }
        }
        rings
    }

    fn body(&self, at: (i32, i32), near: [usize; 3], pass: u32, view: &CellView) -> Body {
        let mut blocks = Blocks::new();
        let mut in_range = 0u32;
        let mut copy = |blocks: &mut Blocks, kind: u8, rings: &[Ring]| {
            for ring in rings {
                let grid = self.layers[kind as usize].level(ring.level);
                let still = ring.log.max(STILL_LOG + view.thin);
                let ride = ring.log.max(RIDE_LOG + view.thin);
                let (now, along, seldom) = (slots(ring.log, pass), slots(ride, pass), slots(still, pass));
                // His last turn in this ring was that many frames ago: whose
                // state is older than that was in it.
                let news = (ring.log + view.missed) as usize;
                // An NPC's states are far apart. How long he is kept without
                // another one goes by the rate a block says it has.
                let rate = if kind == NPCS { still } else { ring.log };
                let up = COARSEST - ring.level;
                for &(cx, cy, span, _) in &ring.cells.get().cells {
                    if kind == PLAYERS {
                        in_range += span.to - span.from;
                    }
                    let region = (cx >> up, cy >> up);
                    if ring.log == 0 && news < RIDING {
                        // Everybody with something new, in one piece.
                        blocks.copy(kind << 4 | rate as u8, region, grid, (span.from, span.ends[news]));
                    } else {
                        for part in 0..=news.min(RIDING - 1) {
                            blocks.copy(kind << 4 | rate as u8, region, grid, grid.due(span.part(part), now));
                        }
                    }
                    for part in OVERDUE.max(news + 1)..RIDING {
                        blocks.copy(kind << 4 | still as u8, region, grid, grid.due(span.part(part), seldom));
                    }
                    blocks.copy(kind << 4 | ride as u8, region, grid, grid.due(span.part(RIDING), along));
                    blocks.copy(kind << 4 | TAG_STILL | still as u8, region, grid, grid.due(span.part(STILL), seldom));
                }
            }
        };
        let mut anchors = [None; LEVELS];
        for (level, anchor) in anchors.iter_mut().enumerate().skip(near.into_iter().min().unwrap_or(0)) {
            *anchor = self.anchor(level, at);
        }
        let rings = |kind: u8, radius: f32, budget: usize| {
            self.rings(kind, at, near[kind as usize], &anchors, radius, view, budget)
        };
        let npcs = rings(NPCS, npcs::NPC_INTEREST, view.bytes / 5);
        let cars = rings(VEHICLES, view.vehicle_radius, view.bytes * 3 / 10);
        let used = |rings: &[Ring]| -> usize { rings.iter().map(|r| r.bytes.at(r.log)).sum() };
        let left = view.bytes.saturating_sub(used(&npcs) + used(&cars));
        let players = rings(PLAYERS, view.player_radius, left);
        copy(&mut blocks, PLAYERS, &players);
        copy(&mut blocks, VEHICLES, &cars);
        copy(&mut blocks, NPCS, &npcs);

        let (mut peds, mut cars) = (0u32, 0u32);
        if !self.npc_cells.is_empty() {
            let (x, y) = (at.0 >> OPEN_LEVEL, at.1 >> OPEN_LEVEL);
            // Cells whose middle is within the NPC budget radius of ours.
            let reach = (npcs::NPC_RADIUS / 64.0).ceil() as i32;
            for dy in -reach..=reach {
                for dx in -reach..=reach {
                    if ((dx * dx + dy * dy) as f32).sqrt() * 64.0 > npcs::NPC_RADIUS || x + dx < 0 || y + dy < 0 {
                        continue;
                    }
                    if let Some(count) = self.npc_cells.get(&code((x + dx) as u32, (y + dy) as u32)) {
                        peds += count.0 as u32;
                        cars += count.1 as u32;
                    }
                }
            }
        }
        Body {
            parts: blocks.parts,
            peds,
            cars,
            in_range,
        }
    }

    /// The body for a receiver, made once for everyone in the same cell.
    fn shared_body(&self, at: (i32, i32), phase: u32, view: &CellView) -> Arc<Body> {
        let levels = self.near_levels(at, view);
        // A kind nobody has says nothing about how fine the cells must be.
        let near = levels
            .into_iter()
            .zip(&self.layers)
            .filter(|(_, layer)| !layer.order.is_empty())
            .map(|(level, _)| level)
            .min()
            .unwrap_or(OPEN_LEVEL);
        let cell = code((at.0 >> near) as u32, (at.1 >> near) as u32) as u64;
        let key = cell << 32
            | (view.thin as u64 & 3) << 30
            | (view.missed as u64 & 7) << 27
            | (near as u64) << 24
            | ((view.bytes / 8) as u64 & 0xffff) << 6
            | (phase % PHASES) as u64;
        let shard = &self.cache[(mix(key) >> 40) as usize % CACHE_SHARDS];
        if let Some(body) = shard.lock().unwrap_or_else(|e| e.into_inner()).get(&key) {
            return body.clone();
        }
        let body = Arc::new(self.body(at, levels, phase, view));
        shard
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(key, body.clone());
        body
    }

    fn put_names(&self, layer: u8, id: u64, out: &mut Vec<u8>) -> bool {
        let raw = &self.raw;
        match layer {
            PLAYERS => {
                let Ok(at) = raw.players.binary_search_by_key(&id, |p| p.id) else {
                    return false;
                };
                let p = &raw.players[at];
                put_id(out, self.base, id);
                out.push(name_rev(p));
                let name = clip_name(&p.name);
                out.push(name.len() as u8);
                out.extend_from_slice(name.as_bytes());
                out.extend_from_slice(&p.character_hash.to_le_bytes());
                out.extend_from_slice(&p.model.to_le_bytes());
                put_var(out, p.level as u64);
                put_var(out, p.xp as u64);
            }
            VEHICLES => {
                let Ok(at) = raw.vehicles.binary_search_by_key(&id, |v| v.id) else {
                    return false;
                };
                let v = &raw.vehicles[at];
                put_id(out, self.base, id);
                out.push(car_rev(v.model, v.owner));
                out.extend_from_slice(&v.model.to_le_bytes());
                put_id(out, self.base, v.owner);
            }
            _ => {
                // NPCs come from several zones; their list has no order to use.
                let index = self.npc_index.get_or_init(|| {
                    raw.npcs.iter().enumerate().map(|(at, n)| (n.id, at as u32)).collect()
                });
                let Some(n) = index.get(&(id as u32)).map(|at| &raw.npcs[*at as usize]) else {
                    return false;
                };
                put_var(out, id);
                out.push(npc_rev(n.model, n.owner, n.kind));
                out.extend_from_slice(&n.model.to_le_bytes());
                put_id(out, self.base, n.owner);
                out.push(n.kind);
            }
        }
        true
    }
}

/// A cell and its eight neighbours, itself first.
fn around(x: i32, y: i32, level: usize) -> impl Iterator<Item = (u32, u32)> {
    const NEXT: [(i32, i32); 9] = [
        (0, 0),
        (-1, 0),
        (1, 0),
        (0, -1),
        (0, 1),
        (-1, -1),
        (1, -1),
        (-1, 1),
        (1, 1),
    ];
    let most = 0xffff >> level;
    NEXT.into_iter().filter_map(move |(dx, dy)| {
        let (cx, cy) = (x + dx, y + dy);
        (cx >= 0 && cy >= 0 && cx <= most && cy <= most).then_some((cx as u32, cy as u32))
    })
}

// ---------------------------------------------------------------------------
// One receiver on the server
// ---------------------------------------------------------------------------

/// What one frame of a session cost.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CellSent {
    pub datagrams: u32,
    pub bytes: u64,
    pub own_bytes: u64,
    pub name_bytes: u64,
    /// Players in range of this receiver.
    pub in_range: u32,
}

#[derive(Clone, Copy, Debug, Default)]
struct Phase {
    running: bool,
    next: u32,
    /// How far the others are ahead, and for how many frames that has held.
    behind: u32,
    held: u32,
    /// The slots left out lately to be with them again, by their last three
    /// bits; the frames since the last one, and since this list began.
    left_out: u8,
    since: u32,
    listed: u32,
}

impl Phase {
    /// The phase of a frame that is sent now. `common` is what it would be for
    /// somebody who never missed one.
    ///
    /// Whoever missed a frame goes on where he was, so that nobody in the slow
    /// rings loses his turn for it, and joins the others when that costs one
    /// turn at most, or when he has missed nothing for a whole round. Not when
    /// it would be the same slots every time: somebody would never be sent.
    fn next(&mut self, common: u32) -> u32 {
        if !self.running {
            *self = Self {
                running: true,
                next: common,
                since: 16,
                ..Self::default()
            };
        }
        let behind = common.wrapping_sub(self.next) % PHASES;
        if behind == self.behind {
            self.held += 1;
        } else {
            self.held = 0;
        }
        self.behind = behind;
        let join = match behind {
            0 => false,
            // One too many: a slot comes twice.
            _ if behind == PHASES - 1 => true,
            1 if self.since >= 16 && self.left_out >> (self.next & 7) & 1 == 0 => {
                if self.left_out == 0 {
                    self.listed = 0;
                }
                self.left_out |= 1 << (self.next & 7);
                self.since = 0;
                true
            }
            _ => self.held >= PHASES,
        };
        self.since = self.since.saturating_add(1);
        self.listed += 1;
        if self.listed >= 4 * PHASES {
            self.listed = 0;
            self.left_out = 0;
        }
        if join {
            self.next = common;
            self.behind = 0;
        }
        let phase = self.next;
        self.next = phase.wrapping_add(1);
        phase
    }
}

/// How far apart the frames are that a receiver gets, counted in those that were
/// built. What came up since his last turn is news to him, so the widest gap of
/// the last while counts: a state too often costs a few bytes, one too few is a
/// jump on his screen.
#[derive(Clone, Copy, Debug)]
struct Gaps {
    last: Option<u32>,
    /// The widest of the frames that are counted now, and of those before them.
    widest: [u32; 2],
    counted: u32,
}

impl Default for Gaps {
    fn default() -> Self {
        Self {
            last: None,
            // Whoever comes was told nothing yet.
            widest: [1, PHASES],
            counted: 0,
        }
    }
}

impl Gaps {
    /// The rings of an open place have their turn within so many frames.
    const COUNT: u32 = 16;

    /// For the frame that is sent now, as a power of two.
    fn next(&mut self, serial: u32) -> u32 {
        if let Some(last) = self.last {
            self.widest[0] = self.widest[0].max(serial.wrapping_sub(last).clamp(1, PHASES));
        }
        self.last = Some(serial);
        let widest = self.widest[0].max(self.widest[1]);
        self.counted += 1;
        if self.counted == Self::COUNT {
            self.widest = [1, self.widest[0]];
            self.counted = 0;
        }
        widest.next_power_of_two().ilog2()
    }
}

/// All the server keeps per receiver.
#[derive(Debug, Default)]
pub struct CellSession {
    /// Which slots of the slower rings are due. Runs with the frames he got,
    /// and with everybody else's as long as he misses none: then those in one
    /// cell share their bytes.
    phase: Phase,
    /// The common count for the frame `is_turn` said yes to.
    common: Option<u32>,
    gaps: Gaps,
    me: u32,
    wanted: Vec<(u8, u64)>,
    /// Whom he watches, each with his last place in a frame, and until when
    /// (the server's time; 0: the request has just come).
    watched: Vec<(u64, u32)>,
    watched_until_ms: u64,
}

/// The body of a `KIND_WATCH11` message. None: he watches nobody any more.
pub fn encode_watch(players: &[u64]) -> Vec<u8> {
    let count = players.len().min(WATCHED);
    let mut out = vec![count as u8];
    for id in &players[..count] {
        put_var(&mut out, *id);
    }
    out
}

impl CellSession {
    /// With `every` > 1 a session gets one frame in `every`; everyone in the
    /// same 128 m cell gets the same one, so they still share the bytes. True
    /// when his was one of the last `turns`, the one with this `number` included.
    pub fn is_turn(&mut self, frame: &CellFrame, number: u32, turns: u32, player_id: u64, every: u32) -> bool {
        self.common = None;
        if every <= 1 {
            return true;
        }
        let Some(turn) = frame.turn(player_id, &mut self.me) else {
            return false;
        };
        let at = number.wrapping_add(turn % every);
        self.common = Some(at / every);
        at % every < turns
    }

    /// The client's request for names and models. False when it is malformed.
    pub fn on_want(&mut self, body: &[u8]) -> bool {
        let mut r = Reader { data: body };
        let Some(count) = r.u8() else {
            return false;
        };
        for _ in 0..(count as usize).min(MAX_WANT) {
            let (Some(layer), Some(id)) = (r.u8(), r.var()) else {
                return false;
            };
            if layer <= NPCS && self.wanted.len() < MAX_WANTED && !self.wanted.contains(&(layer, id)) {
                self.wanted.push((layer, id));
            }
        }
        true
    }

    /// Whom the client watches. False when it is malformed.
    pub fn on_watch(&mut self, body: &[u8]) -> bool {
        let mut r = Reader { data: body };
        let Some(count) = r.u8().filter(|count| *count as usize <= WATCHED) else {
            return false;
        };
        let mut watched = Vec::with_capacity(count as usize);
        for _ in 0..count {
            let Some(id) = r.var() else {
                return false;
            };
            if !watched.iter().any(|(known, _)| *known == id) {
                let place = self.watched.iter().find(|(known, _)| *known == id).map_or(0, |(_, at)| *at);
                watched.push((id, place));
            }
        }
        self.watched = watched;
        self.watched_until_ms = 0;
        true
    }

    /// Those he watches and their cars, as far as they are in his range and
    /// fit into `room` bytes. False: nobody.
    fn put_watched(&mut self, frame: &CellFrame, me: usize, view: &CellView, room: usize, plain: &mut Vec<u8>) -> bool {
        let raw = &frame.raw;
        if self.watched_until_ms == 0 {
            self.watched_until_ms = raw.server_time_ms + WATCH_MS;
        }
        if raw.server_time_ms > self.watched_until_ms {
            self.watched.clear();
            return false;
        }
        let (count_at, limit) = (plain.len(), plain.len() + room);
        plain.push(0);
        let mine = raw.players[me].position;
        for (id, place) in &mut self.watched {
            let Some(at) = frame.player(*id, *place) else {
                continue;
            };
            *place = at;
            let other = &raw.players[at as usize];
            let (dx, dy) = (other.position.x - mine.x, other.position.y - mine.y);
            // Nothing about anybody whom he could not see: this is no radar.
            if at as usize == me || dx * dx + dy * dy > view.player_radius * view.player_radius {
                continue;
            }
            let before = plain.len();
            let pos = quant_pos(other.position);
            put_region(plain, region_of(pos));
            put_player(plain, frame.base, other, pos);
            let car = (other.vehicle_id != 0)
                .then(|| raw.vehicles.binary_search_by_key(&other.vehicle_id, |v| v.id).ok())
                .flatten();
            plain.push(car.is_some() as u8);
            if let Some(car) = car {
                let car = &raw.vehicles[car];
                let pos = quant_pos(car.position);
                put_region(plain, region_of(pos));
                put_vehicle(plain, frame.base, car, pos);
            }
            if plain.len() > limit {
                plain.truncate(before);
                break;
            }
            plain[count_at] += 1;
        }
        if plain[count_at] == 0 {
            plain.pop();
            return false;
        }
        true
    }

    /// Hands this receiver's datagrams for one frame to `send`. `None` when he
    /// is not in the frame. `start` is the caller's frame number: receivers
    /// that never missed a frame share their bytes.
    #[allow(clippy::too_many_arguments)]
    pub fn encode(
        &mut self,
        frame: &CellFrame,
        number: u32,
        player_id: u64,
        view: &CellView,
        interval_ms: u64,
        plain: &mut Vec<u8>,
        mut send: impl FnMut(&[u8]),
    ) -> Option<CellSent> {
        let me = frame.player(player_id, self.me)?;
        self.me = me;
        let first = !self.phase.running;
        let phase = self.phase.next(self.common.take().unwrap_or(number));
        let raw = &frame.raw;
        let player = &raw.players[me as usize];
        let pos = quant_pos(player.position);
        let at = (fine_cell(pos[0]), fine_cell(pos[1]));
        let view = &CellView {
            missed: self.gaps.next(frame.serial),
            ..*view
        };
        let body = frame.shared_body(at, phase, view);

        // Names and models he asked for: up to two datagrams a frame.
        let mut names: Vec<Vec<u8>> = Vec::new();
        if !self.wanted.is_empty() {
            let mut block: Option<(u8, usize)> = None;
            let mut done = 0;
            let mut record = Vec::with_capacity(64);
            for &(layer, id) in &self.wanted {
                record.clear();
                if !frame.put_names(layer, id, &mut record) {
                    done += 1;
                    continue;
                }
                let full = names
                    .last()
                    .map_or(true, |part: &Vec<u8>| part.len() + record.len() + 2 > MAX_PLAIN - HEADER);
                if full {
                    if names.len() == 2 {
                        break;
                    }
                    names.push(Vec::with_capacity(MAX_PLAIN));
                    block = None;
                }
                let part = names.last_mut().expect("just made");
                let at = match block {
                    Some((open, at)) if open == layer && part[at] < u8::MAX => at,
                    _ => {
                        part.push(TAG_NAMES | layer);
                        part.push(0);
                        block = Some((layer, part.len() - 1));
                        part.len() - 1
                    }
                };
                part[at] += 1;
                part.extend_from_slice(&record);
                done += 1;
            }
            self.wanted.drain(..done);
        }

        let parts = body.parts.len().max(1) + names.len();
        let header = |plain: &mut Vec<u8>, part: usize| {
            plain.clear();
            plain.push(KIND_STATE11);
            plain.extend_from_slice(&number.to_le_bytes());
            plain.push(part.min(255) as u8);
            plain.push(parts.min(255) as u8);
            put_time(plain, raw.server_time_ms);
            plain.push(interval_ms.clamp(1, 255) as u8);
            plain.extend_from_slice(&frame.base.to_le_bytes());
        };
        let mut sent = CellSent {
            in_range: body.in_range,
            ..CellSent::default()
        };
        // The receiver himself, his car and who sits in it: in every frame.
        header(plain, 0);
        let from = plain.len();
        // The clock and weather every tenth frame, and in the first ones.
        let world = first || phase.wrapping_add(me) % 10 == 0;
        let car = (player.vehicle_id != 0)
            .then(|| raw.vehicles.binary_search_by_key(&player.vehicle_id, |v| v.id).ok())
            .flatten();
        let flags_at = plain.len();
        plain.push(OWN_PACKS | if world { OWN_WORLD } else { 0 } | if car.is_some() { OWN_VEHICLE } else { 0 });
        put_var(plain, raw.tick);
        if world {
            put_var(plain, raw.world.clock_seconds as u64);
            put_var(plain, raw.world.day as u64);
            plain.push(raw.world.weather);
            put_var(plain, raw.world.revision);
        }
        let own = frame.npc_owners.get(&player_id).copied().unwrap_or_default();
        let free = |near: u32, mine: u16, budget: usize| {
            let used = near.saturating_sub(mine as u32) as f32 / budget as f32;
            ((1.0 - used).clamp(0.0, 1.0) * DENSITY_STEPS).round() as u8
        };
        plain.push(free(body.peds, own.0, npcs::NPC_PED_BUDGET));
        plain.push(free(body.cars, own.1, npcs::NPC_VEHICLE_BUDGET));
        put_region(plain, region_of(pos));
        put_player(plain, frame.base, player, pos);
        put_var(plain, player.seq as u64);
        plain.extend_from_slice(&player.health.to_le_bytes());
        plain.extend_from_slice(&player.armor.to_le_bytes());
        put_var(plain, player.level as u64);
        put_var(plain, player.xp as u64);
        if let Some(car) = car {
            let car = &raw.vehicles[car];
            let pos = quant_pos(car.position);
            put_region(plain, region_of(pos));
            put_vehicle(plain, frame.base, car, pos);
            let count_at = plain.len();
            plain.push(0);
            for seat in &car.occupants {
                if seat.player == player_id || plain[count_at] as usize == PINNED {
                    continue;
                }
                if let Some(at) = frame.player(seat.player, u32::MAX) {
                    let other = &raw.players[at as usize];
                    let pos = quant_pos(other.position);
                    put_region(plain, region_of(pos));
                    put_player(plain, frame.base, other, pos);
                    plain[count_at] += 1;
                }
            }
        }
        if !self.watched.is_empty() {
            // What the first shared part leaves free: a datagram more for them
            // would cost as much as everybody else together.
            let room = MAX_PLAIN.saturating_sub(plain.len() + body.parts.first().map_or(0, Vec::len));
            if self.put_watched(frame, me as usize, view, room, plain) {
                plain[flags_at] |= OWN_WATCHED;
            }
        }
        sent.own_bytes = (plain.len() - from) as u64;
        let mut out = |plain: &[u8]| {
            sent.datagrams += 1;
            sent.bytes += plain.len() as u64;
            send(plain);
        };
        let mut next = 0;
        if let Some(part) = body.parts.first() {
            if plain.len() + part.len() <= MAX_PLAIN {
                plain.extend_from_slice(part);
                next = 1;
            }
        }
        // A full bus can leave no room for the first shared part: one more.
        let extra = body.parts.len().saturating_sub(next);
        plain[6] = (1 + extra + names.len()).min(255) as u8;
        let parts = plain[6];
        out(plain);
        let mut index = 1;
        for part in body.parts.iter().skip(next).chain(&names) {
            header(plain, index);
            plain[6] = parts;
            plain.extend_from_slice(part);
            out(plain);
            index += 1;
        }
        sent.name_bytes = names.iter().map(|part| part.len() as u64).sum();
        Some(sent)
    }
}

// ---------------------------------------------------------------------------
// The client
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, Default)]
pub struct CellStats {
    pub datagrams: u64,
    pub frames: u64,
    pub records: u64,
    /// Datagrams that came after a newer frame. Their records still count for
    /// entities the newer one did not have.
    pub late: u64,
    pub malformed: u64,
    pub names: u64,
    pub wants: u64,
    /// Records of players this client watches.
    pub watched: u64,
}

/// What a received datagram asks the client to do.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CellReceived {
    /// Every datagram of this frame is here: time to look at the world.
    pub complete: bool,
    /// Send this to the server.
    pub want: Option<Vec<u8>>,
}

struct Seen<E> {
    e: E,
    /// Server time of the frame that carried it.
    time_ms: u64,
    number: u32,
    /// How long after that it is still there without another record.
    keep_ms: u32,
    rev: u8,
    /// Revision of the name and model in `e`, once they are known.
    known: Option<u8>,
    /// Nothing about it changes, so this record is as good as one of now.
    still: bool,
}

/// The client's side: the world as far as it was told.
pub struct CellDecoder {
    me: u64,
    number: u32,
    time_ms: u64,
    tick: u64,
    world: WorldSnapshot,
    ped_density: u8,
    vehicle_density: u8,
    players: IdMap<u64, Seen<PlayerQ>>,
    vehicles: IdMap<u64, Seen<VehicleQ>>,
    npcs: IdMap<u64, Seen<NpcQ>>,
    /// Entities without a name or model, with the time they were asked for.
    unknown: IdMap<(u8, u64), Option<u64>>,
    last_want_ms: Option<u64>,
    /// Datagrams of the newest frame that are here.
    parts: u32,
    /// Server time between two frames that came: longer than `interval_ms` on
    /// a line that loses some.
    spacing_ms: f32,
    /// How often the server means to send, as its newest frame says.
    interval_ms: u32,
    last_sweep_ms: u64,
    takes_moves: bool,
    pub stats: CellStats,
}

impl Default for CellDecoder {
    fn default() -> Self {
        Self {
            me: 0,
            number: 0,
            time_ms: 0,
            tick: 0,
            world: WorldSnapshot {
                clock_seconds: 0,
                day: 0,
                weather: 0,
                revision: 0,
            },
            ped_density: DENSITY_STEPS as u8,
            vehicle_density: DENSITY_STEPS as u8,
            players: IdMap::default(),
            vehicles: IdMap::default(),
            npcs: IdMap::default(),
            unknown: IdMap::default(),
            last_want_ms: None,
            parts: 0,
            spacing_ms: 0.0,
            interval_ms: 0,
            last_sweep_ms: 0,
            takes_moves: false,
            stats: CellStats::default(),
        }
    }
}

/// The number that ends in `low`, next to the last one.
fn full_seq(last: Option<u32>, low: u8) -> u32 {
    match last {
        Some(last) => last.wrapping_add((low.wrapping_sub(last as u8) as i8) as i32 as u32),
        None => 0x100 | low as u32,
    }
}

trait Cell: Sized {
    const LAYER: u8;
    fn id(&self) -> u64;
    /// Take over what the record does not carry.
    fn inherit(&mut self, old: &Self);
    fn seq_low(&mut self, _last: Option<&Self>) {}
    fn stands(&self) -> bool;
}

impl Cell for PlayerQ {
    fn stands(&self) -> bool {
        self.vel == [0; 3]
    }
    const LAYER: u8 = PLAYERS;
    fn id(&self) -> u64 {
        self.id
    }
    fn inherit(&mut self, old: &Self) {
        self.name = old.name.clone();
        self.character_hash = old.character_hash;
        self.model = old.model;
        self.level = old.level;
        self.xp = old.xp;
    }
    fn seq_low(&mut self, last: Option<&Self>) {
        self.seq = full_seq(last.map(|p| p.seq), self.seq as u8);
    }
}

impl Cell for VehicleQ {
    fn stands(&self) -> bool {
        self.vel == [0; 3]
    }
    const LAYER: u8 = VEHICLES;
    fn id(&self) -> u64 {
        self.id
    }
    fn inherit(&mut self, old: &Self) {
        self.model = old.model;
        self.owner = old.owner;
    }
    fn seq_low(&mut self, last: Option<&Self>) {
        self.seq = full_seq(last.map(|v| v.seq), self.seq as u8);
    }
}

impl Cell for NpcQ {
    fn stands(&self) -> bool {
        self.vel == [0; 3]
    }
    const LAYER: u8 = NPCS;
    fn id(&self) -> u64 {
        self.id
    }
    fn inherit(&mut self, old: &Self) {
        self.model = old.model;
        self.owner = old.owner;
        self.kind = old.kind;
    }
}

struct Moment {
    number: u32,
    time_ms: u64,
    keep_ms: u32,
    still: bool,
}

fn take<E: Cell>(
    map: &mut IdMap<u64, Seen<E>>,
    unknown: &mut IdMap<(u8, u64), Option<u64>>,
    (mut e, rev): (E, u8),
    at: &Moment,
) {
    let id = e.id();
    match map.get_mut(&id) {
        Some(seen) => {
            // The same frame twice (the own part and a cell) is one record.
            if !newer(at.number, seen.number) {
                return;
            }
            e.inherit(&seen.e);
            e.seq_low(Some(&seen.e));
            if seen.known != Some(rev) {
                unknown.entry((E::LAYER, id)).or_insert(None);
            }
            seen.e = e;
            seen.rev = rev;
            seen.number = at.number;
            seen.time_ms = at.time_ms;
            seen.keep_ms = at.keep_ms;
            seen.still = at.still || seen.e.stands();
        }
        None => {
            e.seq_low(None);
            let still = at.still || e.stands();
            unknown.entry((E::LAYER, id)).or_insert(None);
            map.insert(
                id,
                Seen {
                    e,
                    time_ms: at.time_ms,
                    number: at.number,
                    keep_ms: at.keep_ms,
                    rev,
                    known: None,
                    still,
                },
            );
        }
    }
}

impl CellDecoder {
    /// How long a client waits between two states of its own, at least. A
    /// server that has to send its frames further apart cannot pass more of
    /// them on: what comes in between only costs it time. While there is some,
    /// a client is a little ahead of the frames, so what it says is not old
    /// when the next one leaves. Zero: as often as the client likes, for a server
    /// with a frame for each of 60 states a second (0.5.0).
    pub fn input_spacing_ms(&self) -> u32 {
        match self.interval_ms {
            0..=24 => 0,
            25..=60 => self.interval_ms.min(33),
            61..=110 => self.interval_ms * 3 / 4,
            more => more,
        }
    }

    /// Whether this server takes a client's states packed ([`crate::moves`]).
    pub fn takes_moves(&self) -> bool {
        self.takes_moves
    }

    pub fn number(&self) -> u32 {
        self.number
    }

    pub fn server_time_ms(&self) -> u64 {
        self.time_ms
    }

    /// Players in view, with the receiver.
    pub fn players_seen(&self) -> usize {
        self.players.len()
    }

    /// The receiver's own record, as the server has it.
    pub fn me(&self) -> Option<&PlayerQ> {
        self.players.get(&self.me).map(|seen| &seen.e)
    }

    pub fn vehicles(&self) -> impl Iterator<Item = &VehicleQ> {
        self.vehicles.values().map(|seen| &seen.e)
    }

    /// Entities whose name and model are still on their way.
    pub fn nameless(&self) -> usize {
        self.unknown.len()
    }

    /// Handle one datagram, kind byte included. `lite` reads the receiver's own
    /// part only (load-test bots).
    pub fn receive(&mut self, body: &[u8], now_ms: u64, lite: bool) -> CellReceived {
        self.stats.datagrams += 1;
        match self.read(body, now_ms, lite) {
            Some(got) => got,
            None => {
                self.stats.malformed += 1;
                CellReceived::default()
            }
        }
    }

    fn read(&mut self, body: &[u8], now_ms: u64, lite: bool) -> Option<CellReceived> {
        let mut r = Reader { data: body };
        if r.u8()? != KIND_STATE11 {
            return None;
        }
        let number = r.u32()?;
        let part = r.u8()?;
        let parts = r.u8()?;
        let time_ms = get_time(&mut r)?;
        let interval = r.u8()? as u32;
        let base = r.u32()?;
        let fresh = self.stats.frames == 0 || newer(number, self.number);
        if fresh {
            if self.stats.frames > 0 {
                let gap = time_ms.saturating_sub(self.time_ms).min(interval as u64 * 64) as f32;
                self.spacing_ms += (gap - self.spacing_ms) * 0.1;
            } else {
                self.spacing_ms = interval as f32;
            }
            self.interval_ms = interval;
            self.stats.frames += 1;
            self.number = number;
            self.time_ms = self.time_ms.max(time_ms);
            self.parts = 0;
        } else if number != self.number {
            self.stats.late += 1;
        }
        // One lost datagram, or a slower line, must not make anybody vanish.
        let spacing = self.spacing_ms.max(interval as f32);
        let keep = move |log: u8| 500 + (spacing * (1u32 << log) as f32 * 3.2) as u32;
        let own = Moment {
            number,
            time_ms,
            keep_ms: keep(0),
            still: false,
        };
        if part == 0 {
            let flags = r.u8()?;
            let tick = r.var()?;
            if flags & OWN_WORLD != 0 {
                let world = WorldSnapshot {
                    clock_seconds: r.var32()?,
                    day: r.var32()?,
                    weather: r.u8()?,
                    revision: r.var()?,
                };
                if number == self.number {
                    self.world = world;
                }
            }
            let (ped_density, vehicle_density) = (r.u8()?, r.u8()?);
            let region = get_region(&mut r)?;
            let (mut me, rev) = get_player(&mut r, base, region)?;
            let seq = r.var32()?;
            me.health = r.u32()?;
            me.armor = r.u32()?;
            let level = u16::try_from(r.var()?).ok()?;
            let xp = r.var32()?;
            if number == self.number {
                self.takes_moves = flags & OWN_PACKS != 0;
                self.tick = tick;
                self.ped_density = ped_density;
                self.vehicle_density = vehicle_density;
                self.me = me.id;
            }
            let id = me.id;
            take(&mut self.players, &mut self.unknown, (me, rev), &own);
            if let Some(seen) = self.players.get_mut(&id).filter(|seen| seen.number == number) {
                seen.e.seq = seq;
                seen.e.level = level;
                seen.e.xp = xp;
            }
            if flags & OWN_VEHICLE != 0 {
                let region = get_region(&mut r)?;
                let car = get_vehicle(&mut r, base, region)?;
                take(&mut self.vehicles, &mut self.unknown, car, &own);
                for _ in 0..r.u8()? {
                    let region = get_region(&mut r)?;
                    let other = get_player(&mut r, base, region)?;
                    take(&mut self.players, &mut self.unknown, other, &own);
                }
            }
            if flags & OWN_WATCHED != 0 {
                for _ in 0..r.u8()? {
                    let region = get_region(&mut r)?;
                    let other = get_player(&mut r, base, region)?;
                    take(&mut self.players, &mut self.unknown, other, &own);
                    if r.u8()? != 0 {
                        let region = get_region(&mut r)?;
                        let car = get_vehicle(&mut r, base, region)?;
                        take(&mut self.vehicles, &mut self.unknown, car, &own);
                    }
                    self.stats.watched += 1;
                }
            }
            self.stats.records += 1;
        }
        while !lite && !r.data.is_empty() {
            let tag = r.u8()?;
            if tag & TAG_NAMES != 0 {
                let count = r.u8()?;
                for _ in 0..count {
                    self.read_name(tag & 0x7f, base, &mut r)?;
                }
                continue;
            }
            let (kind, log) = (tag >> 4, tag & 7);
            if log as u32 > MAX_LOG {
                return None;
            }
            let region = get_region(&mut r)?;
            let count = r.u8()?;
            let at = Moment {
                number,
                time_ms,
                keep_ms: keep(log),
                still: tag & TAG_STILL != 0,
            };
            for _ in 0..count {
                match kind {
                    PLAYERS => {
                        let got = get_player(&mut r, base, region)?;
                        take(&mut self.players, &mut self.unknown, got, &at);
                    }
                    VEHICLES => {
                        let got = get_vehicle(&mut r, base, region)?;
                        take(&mut self.vehicles, &mut self.unknown, got, &at);
                    }
                    NPCS => {
                        let got = get_npc(&mut r, region)?;
                        take(&mut self.npcs, &mut self.unknown, got, &at);
                    }
                    _ => return None,
                }
            }
            self.stats.records += count as u64;
        }
        let mut got = CellReceived::default();
        if number == self.number {
            self.parts += 1;
            got.complete = self.parts >= parts as u32;
        }
        if self.time_ms.saturating_sub(self.last_sweep_ms) >= 200 {
            self.last_sweep_ms = self.time_ms;
            self.sweep();
        }
        if lite {
            self.unknown.clear();
        } else {
            got.want = self.want(now_ms);
        }
        Some(got)
    }

    fn read_name(&mut self, layer: u8, base: u32, r: &mut Reader) -> Option<()> {
        let id = if layer == NPCS { r.var()? } else { get_id(r, base)? };
        let rev = r.u8()?;
        match layer {
            PLAYERS => {
                let len = r.u8()? as usize;
                let name = std::str::from_utf8(r.take(len)?).ok()?;
                let character_hash = r.u32()?;
                let model = r.u64()?;
                let level = u16::try_from(r.var()?).ok()?;
                let xp = r.var32()?;
                if let Some(seen) = self.players.get_mut(&id) {
                    if &*seen.e.name != name {
                        seen.e.name = Arc::from(name);
                    }
                    seen.e.character_hash = character_hash;
                    seen.e.model = model;
                    if id != self.me {
                        seen.e.level = level;
                        seen.e.xp = xp;
                    }
                    seen.known = Some(rev);
                }
            }
            VEHICLES => {
                let model = r.u64()?;
                let owner = get_id(r, base)?;
                if let Some(seen) = self.vehicles.get_mut(&id) {
                    seen.e.model = model;
                    seen.e.owner = owner;
                    seen.known = Some(rev);
                }
            }
            NPCS => {
                let model = r.u64()?;
                let owner = get_id(r, base)?;
                let kind = r.u8()?;
                if let Some(seen) = self.npcs.get_mut(&id) {
                    seen.e.model = model;
                    seen.e.owner = owner;
                    seen.e.kind = kind;
                    seen.known = Some(rev);
                }
            }
            _ => return None,
        }
        self.unknown.remove(&(layer, id));
        self.stats.names += 1;
        Some(())
    }

    /// Drop who was not heard of for too long.
    fn sweep(&mut self) {
        let now = self.time_ms;
        let gone = |time_ms: u64, keep_ms: u32| now > time_ms + keep_ms as u64;
        self.players.retain(|_, seen| !gone(seen.time_ms, seen.keep_ms));
        self.vehicles.retain(|_, seen| !gone(seen.time_ms, seen.keep_ms));
        self.npcs.retain(|_, seen| !gone(seen.time_ms, seen.keep_ms));
        let (players, vehicles, npcs) = (&self.players, &self.vehicles, &self.npcs);
        self.unknown.retain(|(layer, id), _| match *layer {
            PLAYERS => players.contains_key(id),
            VEHICLES => vehicles.contains_key(id),
            _ => npcs.contains_key(id),
        });
    }

    /// Ask for the names that are missing: at most ten times a second, and
    /// again for one that did not come.
    fn want(&mut self, now_ms: u64) -> Option<Vec<u8>> {
        if self.unknown.is_empty() || self.last_want_ms.is_some_and(|at| now_ms.saturating_sub(at) < 60) {
            return None;
        }
        let mut out = vec![KIND_WANT11, 0];
        for (&(layer, id), asked) in self.unknown.iter_mut() {
            if asked.is_some_and(|at| now_ms.saturating_sub(at) < 400) {
                continue;
            }
            if out[1] as usize == MAX_WANT || out.len() + 14 > MAX_PLAIN {
                break;
            }
            *asked = Some(now_ms);
            out.push(layer);
            put_var(&mut out, id);
            out[1] += 1;
        }
        if out[1] == 0 {
            return None;
        }
        self.last_want_ms = Some(now_ms);
        self.stats.wants += 1;
        Some(out)
    }

    /// The world as the game adapter reads it: everyone whose name and model
    /// are known, with the age each record has by now.
    pub fn state(&self) -> ClientState {
        // Who stands still was just as he is a moment ago too: the game gets a
        // fresh sample of him. With an old one it would start his next step
        // from then, and he would slip forward.
        let since = |time_ms: u64, still: bool| if still { 0 } else { self.time_ms.saturating_sub(time_ms) };
        // The game takes a sample only with a new number, and reads the time
        // between two of them from it (`pace::stamp`).
        let next = |seq: u32, time_ms: u64, still: bool| {
            let later = self.time_ms.saturating_sub(time_ms) as f64 / crate::pace::STAMP_UNIT_MS;
            if still { seq.wrapping_add(later as u32) } else { seq }
        };
        let mut players: Vec<PlayerQ> = self
            .players
            .values()
            .filter(|seen| seen.known.is_some())
            .map(|seen| PlayerQ {
                seq: if seen.e.id == self.me { seen.e.seq } else { next(seen.e.seq, seen.time_ms, seen.still) },
                age: aged(seen.e.age, since(seen.time_ms, seen.still)),
                ..seen.e.clone()
            })
            .collect();
        players.sort_unstable_by_key(|p| p.id);
        let mut vehicles: Vec<VehicleQ> = self
            .vehicles
            .values()
            .filter(|seen| seen.known.is_some())
            .map(|seen| VehicleQ {
                seq: next(seen.e.seq, seen.time_ms, seen.still),
                age: aged(seen.e.age, since(seen.time_ms, seen.still)),
                ..seen.e.clone()
            })
            .collect();
        vehicles.sort_unstable_by_key(|v| v.id);
        let mut npcs: Vec<NpcQ> = self
            .npcs
            .values()
            .filter(|seen| seen.known.is_some() && seen.e.owner != self.me)
            .map(|seen| NpcQ {
                age: aged(seen.e.age, since(seen.time_ms, seen.still)),
                ..seen.e.clone()
            })
            .collect();
        npcs.sort_unstable_by_key(|n| n.id);
        ClientState {
            number: self.number,
            tick: self.tick,
            server_time_ms: self.time_ms,
            world: self.world,
            anchor: [0; 3],
            players,
            vehicles,
            npcs,
            npc_time_ms: self.time_ms,
            ped_density: self.ped_density,
            vehicle_density: self.vehicle_density,
        }
    }
}

#[cfg(test)]
#[path = "proto11_tests.rs"]
mod tests;
