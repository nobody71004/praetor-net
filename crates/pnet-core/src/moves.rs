//! What a client says about itself, its car and the pedestrians and traffic that
//! its game runs, in one datagram (0.5.0).
//!
//! Until then each was a message of its own, as the game writes them: 78 bytes
//! for the player, 67 for the car, 45 for each of up to 64 pedestrians and cars
//! ten times a second, and 52 bytes around every one of these datagrams. The
//! pedestrians alone were 200 kbit/s that a player had to upload. Here the same
//! takes about 30, 30 and 15 bytes:
//!
//! * The player's and the car's place are exact. Speeds count centimetres a
//!   second, the car's rotation is the one of the snapshots ([`pack_quat`]).
//! * Who the player is (model, character) comes with a few datagrams after it
//!   changed, and once a second.
//! * A pedestrian's place counts centimetres from a point that all of one
//!   datagram share.
//!
//! The server makes the usual messages of it as soon as it is through the
//! encryption, so nothing behind that knows of it. Nothing refers to an earlier
//! datagram but the player's looks, and until they came the server passes them
//! as unknown, like for somebody who just joined. A server says with every
//! snapshot that it understands this (`proto11`, the receiver's own part); to
//! any other a client talks as before.

use crate::game_protocol::{ClientMessage, NpcState, NpcStateBatch, PlayerInput, Quat, Vec3, VehicleInput};
use crate::packet::MAX_PLAIN;
use crate::proto10::{
    adapter_rotation, pack_quat, put_var, put_zig, quant_pitch, quant_yaw, true_rotation, unpack_quat, unquant_pitch, unquant_yaw, Reader,
};

/// Client to server: a [`MovesWriter`]'s datagram.
pub const KIND_MOVES12: u8 = 26;

const HAS_PLAYER: u8 = 1;
const HAS_VEHICLE: u8 = 2;
const HAS_NPCS: u8 = 4;

const P_LOOKS: u8 = 1;
const P_PITCH: u8 = 2;
const P_VEHICLE: u8 = 4;
const P_WEAPON: u8 = 8;
const P_MOVING: u8 = 16;
const P_ARMOR: u8 = 32;

const V_OWN: u8 = 1;
const V_MOVING: u8 = 2;
const V_HONK: u8 = 4;
const V_ENGINE: u8 = 8;
const V_DOORS: u8 = 16;
const V_FLAGS: u8 = 32;

const N_MOVING: u8 = 1;
const N_PITCH: u8 = 2;
const N_VEHICLE: u8 = 4;
const N_FAR: u8 = 8;

/// Datagrams with the player's looks after they changed, and between two of
/// them when they did not.
const LOOKS_FIRST: u32 = 6;
const LOOKS_EVERY: u32 = 64;
/// Pedestrians and cars in one datagram, at most.
pub const MOST_NPCS: usize = 200;

fn put_f32s(out: &mut Vec<u8>, values: &[f32]) {
    for v in values {
        out.extend_from_slice(&v.to_le_bytes());
    }
}

fn get_f32(r: &mut Reader) -> Option<f32> {
    r.u32().map(f32::from_bits)
}

fn get_u16(r: &mut Reader) -> Option<u16> {
    Some(u16::from_le_bytes(r.take(2)?.try_into().ok()?))
}

fn get_vec3(r: &mut Reader) -> Option<Vec3> {
    Some(Vec3::new(get_f32(r)?, get_f32(r)?, get_f32(r)?))
}

/// In `step`s, and never more than an `i16` holds.
fn steps(v: Vec3, step: f32) -> [i16; 3] {
    [v.x, v.y, v.z].map(|v| (v / step).round() as i16)
}

fn put_steps(out: &mut Vec<u8>, v: [i16; 3]) {
    for v in v {
        put_zig(out, v as i64);
    }
}

fn get_steps(r: &mut Reader, step: f32) -> Option<Vec3> {
    let mut v = [0.0f32; 3];
    for v in &mut v {
        *v = i16::try_from(r.zig()?).ok()? as f32 * step;
    }
    Some(Vec3::new(v[0], v[1], v[2]))
}

/// Health and armour are halves nearly always: two bytes then, five otherwise.
fn put_points(out: &mut Vec<u8>, v: f32) {
    let halves = v * 2.0;
    if halves.fract() == 0.0 && (0.0..1.0e6).contains(&halves) {
        put_var(out, (halves as u64) << 1);
    } else {
        out.push(1);
        put_f32s(out, &[v]);
    }
}

fn get_points(r: &mut Reader) -> Option<f32> {
    match r.var()? {
        1 => get_f32(r),
        v if v & 1 == 0 => Some((v >> 1) as f32 / 2.0),
        _ => None,
    }
}

/// The client's side.
#[derive(Debug, Default)]
pub struct MovesWriter {
    looks: Option<(u32, u64)>,
    said: u32,
}

impl MovesWriter {
    /// For a new session: its server knows nothing yet.
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    /// The bodies of the datagrams (kind byte included) for what there is to say
    /// now. Nearly always one. `npc_seq` counts the parts of the NPC list: the
    /// server passes over one that is not newer than the last.
    pub fn write(&mut self, player: Option<&PlayerInput>, vehicle: Option<&VehicleInput>, npcs: &[NpcState], npc_seq: &mut u32) -> Vec<Vec<u8>> {
        let mut out = vec![KIND_MOVES12, 0];
        out.reserve(128);
        if let Some(p) = player {
            out[1] |= HAS_PLAYER;
            self.put_player(&mut out, p);
        }
        if let Some(v) = vehicle {
            out[1] |= HAS_VEHICLE;
            put_vehicle(&mut out, v, player);
        }
        let mut done = Vec::new();
        let mut left = npcs;
        while !left.is_empty() {
            let count = put_npcs(&mut out, left, npc_seq);
            left = &left[count..];
            if !left.is_empty() {
                done.push(std::mem::replace(&mut out, vec![KIND_MOVES12, 0]));
            }
        }
        if out[1] != 0 {
            done.push(out);
        }
        done
    }

    fn put_player(&mut self, out: &mut Vec<u8>, p: &PlayerInput) {
        let looks = (p.character_hash, p.model);
        if self.looks != Some(looks) {
            self.looks = Some(looks);
            self.said = 0;
        }
        let tell = self.said < LOOKS_FIRST || self.said % LOOKS_EVERY == 0;
        self.said = self.said.wrapping_add(1);
        let vel = steps(p.velocity, 0.01);
        let pitch = quant_pitch(p.pitch);
        let bit = |on: bool, bit: u8| if on { bit } else { 0 };
        out.push(
            bit(tell, P_LOOKS)
                | bit(pitch != 0, P_PITCH)
                | bit(p.vehicle_id != 0 || p.seat != 0, P_VEHICLE)
                | bit(p.weapon != 0, P_WEAPON)
                | bit(vel != [0; 3], P_MOVING)
                | bit(p.armor != 0.0, P_ARMOR),
        );
        out.extend_from_slice(&p.seq.to_le_bytes());
        put_f32s(out, &[p.position.x, p.position.y, p.position.z]);
        out.extend_from_slice(&quant_yaw(p.yaw).to_le_bytes());
        put_points(out, p.health);
        put_var(out, p.flags as u64);
        if vel != [0; 3] {
            put_steps(out, vel);
        }
        if pitch != 0 {
            put_zig(out, pitch as i64);
        }
        if p.armor != 0.0 {
            put_points(out, p.armor);
        }
        if p.weapon != 0 {
            put_var(out, p.weapon as u64);
        }
        if p.vehicle_id != 0 || p.seat != 0 {
            put_var(out, p.vehicle_id);
            out.push(p.seat);
        }
        if tell {
            out.extend_from_slice(&p.character_hash.to_le_bytes());
            out.extend_from_slice(&p.model.to_le_bytes());
        }
    }
}

fn put_vehicle(out: &mut Vec<u8>, v: &VehicleInput, player: Option<&PlayerInput>) {
    let own = player.is_some_and(|p| p.vehicle_id == v.vehicle_id);
    let vel = steps(v.velocity, 0.01);
    let bit = |on: bool, bit: u8| if on { bit } else { 0 };
    out.push(
        bit(own, V_OWN)
            | bit(vel != [0; 3], V_MOVING)
            | bit(v.honk, V_HONK)
            | bit(v.engine, V_ENGINE)
            | bit(v.doors != 0, V_DOORS)
            | bit(v.flags != 0, V_FLAGS),
    );
    if !own {
        put_var(out, v.vehicle_id);
    }
    out.extend_from_slice(&v.seq.to_le_bytes());
    put_f32s(out, &[v.position.x, v.position.y, v.position.z]);
    out.extend_from_slice(&pack_quat(true_rotation(v.rotation)).to_le_bytes());
    put_points(out, v.health);
    if vel != [0; 3] {
        put_steps(out, vel);
    }
    if v.doors != 0 {
        out.push(v.doors);
    }
    if v.flags != 0 {
        put_var(out, v.flags as u64);
    }
}

/// As many of them as fit into what is left of `out`; at least one in an empty
/// datagram.
fn put_npcs(out: &mut Vec<u8>, npcs: &[NpcState], seq: &mut u32) -> usize {
    let begin = out.len();
    let room = MAX_PLAIN - 1;
    // Whole metres, near the first one.
    let anchor = [npcs[0].position.x, npcs[0].position.y, npcs[0].position.z].map(|v| if v.is_finite() { v.round() as i32 } else { 0 });
    let base = npcs.iter().map(|n| n.id).min().unwrap_or(0);
    *seq = seq.wrapping_add(1);
    put_var(out, *seq as u64);
    put_var(out, base as u64);
    for axis in anchor {
        put_zig(out, axis as i64);
    }
    let count_at = out.len();
    out.push(0);
    let mut count = 0;
    for n in npcs.iter().take(MOST_NPCS) {
        let start = out.len();
        let off = [n.position.x - anchor[0] as f32, n.position.y - anchor[1] as f32, n.position.z - anchor[2] as f32];
        let far = !off.iter().all(|v| v.abs() < 327.0);
        let vel = steps(n.velocity, 0.05);
        let pitch = quant_pitch(n.pitch);
        let bit = |on: bool, bit: u8| if on { bit } else { 0 };
        put_var(out, (n.id - base) as u64);
        out.push(bit(vel != [0; 3], N_MOVING) | bit(pitch != 0, N_PITCH) | bit(n.vehicle != 0 || n.seat != 0, N_VEHICLE) | bit(far, N_FAR));
        if far {
            put_f32s(out, &[n.position.x, n.position.y, n.position.z]);
        } else {
            for v in off {
                out.extend_from_slice(&((v * 100.0).round() as i16).to_le_bytes());
            }
        }
        out.extend_from_slice(&quant_yaw(n.yaw).to_le_bytes());
        put_var(out, n.flags as u64);
        if vel != [0; 3] {
            put_steps(out, vel);
        }
        if pitch != 0 {
            put_zig(out, pitch as i64);
        }
        if n.vehicle != 0 || n.seat != 0 {
            // From the same base: a car and who sits in it were claimed together.
            put_zig(out, n.vehicle as i64 - base as i64);
            out.push(n.seat);
        }
        if out.len() > room {
            out.truncate(start);
            break;
        }
        count += 1;
    }
    if count == 0 {
        // Behind the player and his car there was no room for a single one.
        out.truncate(begin);
        *seq = seq.wrapping_sub(1);
        return 0;
    }
    out[count_at] = count as u8;
    out[1] |= HAS_NPCS;
    count
}

/// The server's side: what it keeps of a session.
#[derive(Debug, Default)]
pub struct MovesReader {
    looks: (u32, u64),
}

impl MovesReader {
    /// The messages in a datagram, its kind byte left out. `None` when it is
    /// malformed.
    pub fn read(&mut self, body: &[u8]) -> Option<Vec<ClientMessage>> {
        let mut r = Reader { data: body };
        let has = r.u8()?;
        let mut out = Vec::with_capacity(3);
        let mut car = 0;
        if has & HAS_PLAYER != 0 {
            let player = self.get_player(&mut r)?;
            car = player.vehicle_id;
            out.push(ClientMessage::Player(player));
        }
        if has & HAS_VEHICLE != 0 {
            out.push(ClientMessage::Vehicle(get_vehicle(&mut r, car)?));
        }
        if has & HAS_NPCS != 0 {
            out.push(ClientMessage::NpcStates(get_npcs(&mut r)?));
        }
        (r.data.is_empty() && !out.is_empty() && has <= (HAS_PLAYER | HAS_VEHICLE | HAS_NPCS)).then_some(out)
    }

    fn get_player(&mut self, r: &mut Reader) -> Option<PlayerInput> {
        let mask = r.u8()?;
        let has = |bit: u8| mask & bit != 0;
        let seq = r.u32()?;
        let position = get_vec3(r)?;
        let yaw = unquant_yaw(get_u16(r)?);
        let health = get_points(r)?;
        let flags = r.var32()?;
        let velocity = if has(P_MOVING) { get_steps(r, 0.01)? } else { Vec3::default() };
        let pitch = if has(P_PITCH) { unquant_pitch(i32::try_from(r.zig()?).ok()?) } else { 0.0 };
        let armor = if has(P_ARMOR) { get_points(r)? } else { 0.0 };
        let weapon = if has(P_WEAPON) { r.var32()? } else { 0 };
        let (vehicle_id, seat) = if has(P_VEHICLE) { (r.var()?, r.u8()?) } else { (0, 0) };
        if has(P_LOOKS) {
            self.looks = (r.u32()?, r.u64()?);
        }
        Some(PlayerInput {
            seq,
            position,
            velocity,
            yaw,
            pitch,
            health,
            armor,
            weapon,
            flags,
            vehicle_id,
            seat,
            character_hash: self.looks.0,
            model: self.looks.1,
        })
    }
}

fn get_vehicle(r: &mut Reader, own: u64) -> Option<VehicleInput> {
    let mask = r.u8()?;
    let has = |bit: u8| mask & bit != 0;
    let vehicle_id = if has(V_OWN) { own } else { r.var()? };
    let seq = r.u32()?;
    let position = get_vec3(r)?;
    let rotation: Quat = adapter_rotation(unpack_quat(r.u32()?));
    let health = get_points(r)?;
    let velocity = if has(V_MOVING) { get_steps(r, 0.01)? } else { Vec3::default() };
    let doors = if has(V_DOORS) { r.u8()? } else { 0 };
    let flags = if has(V_FLAGS) { r.var32()? } else { 0 };
    Some(VehicleInput {
        seq,
        vehicle_id,
        position,
        rotation,
        velocity,
        health,
        doors,
        honk: has(V_HONK),
        engine: has(V_ENGINE),
        flags,
    })
}

fn get_npcs(r: &mut Reader) -> Option<NpcStateBatch> {
    let seq = r.var32()?;
    let base = r.var32()?;
    let mut anchor = [0.0f32; 3];
    for axis in &mut anchor {
        *axis = i32::try_from(r.zig()?).ok()? as f32;
    }
    let count = r.u8()? as usize;
    if count > MOST_NPCS {
        return None;
    }
    let mut states = Vec::with_capacity(count);
    for _ in 0..count {
        let id = base.checked_add(r.var32()?)?;
        let mask = r.u8()?;
        let has = |bit: u8| mask & bit != 0;
        let position = if has(N_FAR) {
            get_vec3(r)?
        } else {
            let mut at = anchor;
            for v in &mut at {
                *v += get_u16(r)? as i16 as f32 / 100.0;
            }
            Vec3::new(at[0], at[1], at[2])
        };
        let yaw = unquant_yaw(get_u16(r)?);
        let flags = r.var32()?;
        let velocity = if has(N_MOVING) { get_steps(r, 0.05)? } else { Vec3::default() };
        let pitch = if has(N_PITCH) { unquant_pitch(i32::try_from(r.zig()?).ok()?) } else { 0.0 };
        let (vehicle, seat) = if has(N_VEHICLE) {
            (u32::try_from(r.zig()?.checked_add(base as i64)?).ok()?, r.u8()?)
        } else {
            (0, 0)
        };
        states.push(NpcState {
            id,
            position,
            velocity,
            yaw,
            pitch,
            flags,
            vehicle,
            seat,
        });
    }
    Some(NpcStateBatch { seq, states })
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 = self.0.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
            self.0 >> 20
        }
        fn range(&mut self, a: f32, b: f32) -> f32 {
            a + (self.next() % 1_000_003) as f32 / 1_000_003.0 * (b - a)
        }
    }

    fn player(rng: &mut Rng, seq: u32) -> PlayerInput {
        PlayerInput {
            seq,
            position: Vec3::new(rng.range(-9000.0, 9000.0), rng.range(-9000.0, 9000.0), rng.range(-50.0, 900.0)),
            velocity: Vec3::new(rng.range(-60.0, 60.0), rng.range(-60.0, 60.0), rng.range(-9.0, 9.0)),
            yaw: rng.range(-3.1, 3.1),
            pitch: rng.range(-1.2, 1.2),
            health: 187.5,
            armor: 0.0,
            weapon: 17,
            flags: 257,
            vehicle_id: 0,
            seat: 0,
            character_hash: 0x072B_3FF4,
            model: 0x6B13_B6B4_3F95_9856,
        }
    }

    fn car(rng: &mut Rng, seq: u32, vehicle_id: u64) -> VehicleInput {
        let p = player(rng, seq);
        VehicleInput {
            seq,
            vehicle_id,
            position: p.position,
            rotation: adapter_rotation(unpack_quat(pack_quat(Quat {
                x: 0.01,
                y: -0.02,
                z: (p.yaw / 2.0).sin(),
                w: (p.yaw / 2.0).cos(),
            }))),
            velocity: p.velocity,
            health: 912.25,
            doors: 0,
            honk: false,
            engine: true,
            flags: 0,
        }
    }

    fn npc(rng: &mut Rng, id: u32, near: Vec3) -> NpcState {
        NpcState {
            id,
            position: Vec3::new(near.x + rng.range(-180.0, 180.0), near.y + rng.range(-180.0, 180.0), near.z + rng.range(-9.0, 9.0)),
            velocity: Vec3::new(rng.range(-1.5, 1.5), rng.range(-1.5, 1.5), 0.0),
            // As the adapters write it: radians taken for degrees.
            yaw: rng.range(0.0, 0.1096),
            pitch: 0.0,
            flags: 257,
            vehicle: 0,
            seat: 0,
        }
    }

    fn close(a: Vec3, b: Vec3, by: f32) -> bool {
        (a.x - b.x).abs() <= by && (a.y - b.y).abs() <= by && (a.z - b.z).abs() <= by
    }

    #[test]
    fn a_driver_and_his_car_come_out_as_they_went_in() {
        let mut rng = Rng(3);
        let (mut writer, mut reader, mut seq) = (MovesWriter::default(), MovesReader::default(), 0);
        let mut sizes = Vec::new();
        for n in 0..500u32 {
            let mut p = player(&mut rng, 900_000 + n * 8);
            if n % 3 > 0 {
                (p.vehicle_id, p.seat, p.weapon) = ((1 << 32) + 5_000_123, 1, 0);
            }
            if n % 7 == 0 {
                p.health = 33.33;
                p.armor = 50.0;
            }
            if n == 200 {
                p.model ^= 9;
            }
            if n > 200 {
                p.model ^= 9;
            }
            let v = car(&mut rng, p.seq, (1 << 32) + 5_000_123 + (n % 5 == 4) as u64);
            let with_car = n % 3 > 0;
            let parts = writer.write(Some(&p), with_car.then_some(&v), &[], &mut seq);
            assert_eq!((parts.len(), parts[0][0]), (1, KIND_MOVES12));
            let got = reader.read(&parts[0][1..]).expect("a datagram of ours");
            assert_eq!(got.len(), 1 + with_car as usize);
            let ClientMessage::Player(q) = &got[0] else { panic!() };
            assert_eq!(
                (q.seq, q.position, q.health, q.armor, q.weapon, q.flags, q.vehicle_id, q.seat, q.character_hash, q.model),
                (p.seq, p.position, p.health, p.armor, p.weapon, p.flags, p.vehicle_id, p.seat, p.character_hash, p.model)
            );
            assert!(close(q.velocity, p.velocity, 0.0051) && (q.yaw - p.yaw).abs() < 0.0001 && (q.pitch - p.pitch).abs() < 0.0005);
            if with_car {
                let ClientMessage::Vehicle(w) = &got[1] else { panic!() };
                assert_eq!((w.seq, w.vehicle_id, w.position, w.health, w.doors, w.honk, w.engine, w.flags), (v.seq, v.vehicle_id, v.position, v.health, v.doors, v.honk, v.engine, v.flags));
                assert!(close(w.velocity, v.velocity, 0.0051));
                // What the others get of it is the same as before.
                assert_eq!(pack_quat(true_rotation(w.rotation)), pack_quat(true_rotation(v.rotation)));
            }
            sizes.push(parts[0].len());
        }
        let mean = sizes.iter().sum::<usize>() as f32 / sizes.len() as f32;
        assert!(mean < 66.0, "{mean:.0} bytes for both");
    }

    #[test]
    fn a_street_full_of_people_is_one_datagram() {
        let mut rng = Rng(11);
        let (mut writer, mut reader, mut seq) = (MovesWriter::default(), MovesReader::default(), 41);
        let me = player(&mut rng, 77);
        let mut npcs: Vec<NpcState> = (0..64).map(|n| npc(&mut rng, 2_653_604 + n, me.position)).collect();
        // Ten drivers, somebody 400 m away, and one whose position is no number.
        for n in 0..10 {
            (npcs[20 + n].vehicle, npcs[20 + n].seat) = (2_653_604 + n as u32, 1);
        }
        npcs[63].position.x += 700.0;
        let parts = writer.write(Some(&me), None, &npcs, &mut seq);
        assert_eq!(parts.len(), 1);
        assert!(parts[0].len() <= MAX_PLAIN && parts[0].len() < 64 * 16 + 80, "{} bytes", parts[0].len());
        let got = reader.read(&parts[0][1..]).unwrap();
        let ClientMessage::NpcStates(batch) = &got[1] else { panic!() };
        assert_eq!((batch.seq, seq, batch.states.len()), (42, 42, 64));
        for (a, b) in npcs.iter().zip(&batch.states) {
            assert_eq!((a.id, a.flags, a.vehicle, a.seat), (b.id, b.flags, b.vehicle, b.seat));
            assert!(close(a.position, b.position, 0.006) && close(a.velocity, b.velocity, 0.026));
            assert_eq!(quant_yaw(a.yaw), quant_yaw(b.yaw));
        }
        // More than fit into one: every one of them once, each part newer than the last.
        let many: Vec<NpcState> = (0..300).map(|n| npc(&mut rng, 9_000 + n * 3, me.position)).collect();
        let parts = writer.write(None, None, &many, &mut seq);
        assert!(parts.len() >= 4 && parts.iter().all(|part| part.len() <= MAX_PLAIN));
        let mut ids = Vec::new();
        let mut last = 42;
        for part in &parts {
            for message in reader.read(&part[1..]).unwrap() {
                let ClientMessage::NpcStates(batch) = message else { panic!() };
                assert_eq!(batch.seq, last + 1);
                last = batch.seq;
                ids.extend(batch.states.iter().map(|n| n.id));
            }
        }
        assert_eq!(ids, many.iter().map(|n| n.id).collect::<Vec<_>>());
        assert_eq!(last, seq);
        // Nothing to say is no datagram.
        assert!(writer.write(None, None, &[], &mut seq).is_empty() && seq == last);
    }

    /// The looks may be lost with a datagram or two, not for long.
    #[test]
    fn who_he_is_comes_again() {
        let mut rng = Rng(5);
        let (mut writer, mut seq) = (MovesWriter::default(), 0);
        let mut late = MovesReader::default();
        let mut known_after = None;
        for n in 0..200u32 {
            let p = player(&mut rng, n + 1);
            let parts = writer.write(Some(&p), None, &[], &mut seq);
            // The first ten never came.
            if n < 10 {
                continue;
            }
            let got = late.read(&parts[0][1..]).unwrap();
            let ClientMessage::Player(q) = &got[0] else { panic!() };
            if q.model == p.model && known_after.is_none() {
                known_after = Some(n);
            }
            assert!(q.model == p.model || (q.model == 0 && known_after.is_none()));
        }
        assert!(known_after.is_some_and(|n| n <= LOOKS_EVERY), "{known_after:?}");
        writer.reset();
        let parts = writer.write(Some(&player(&mut rng, 5)), None, &[], &mut seq);
        assert_ne!(parts[0][2] & P_LOOKS, 0, "a new session is told at once");
    }

    #[test]
    fn nonsense_is_refused() {
        let mut rng = Rng(19);
        let (mut writer, mut seq) = (MovesWriter::default(), 0);
        let me = player(&mut rng, 77);
        let v = car(&mut rng, 77, 12);
        let npcs: Vec<NpcState> = (0..9).map(|n| npc(&mut rng, 100 + n, me.position)).collect();
        let whole = writer.write(Some(&me), Some(&v), &npcs, &mut seq).remove(0);
        assert!(MovesReader::default().read(&whole[1..]).is_some());
        // Cut short anywhere, or longer than it says.
        for end in 1..whole.len() {
            assert!(MovesReader::default().read(&whole[1..end]).is_none(), "{end} of {} bytes", whole.len());
        }
        let mut longer = whole.clone();
        longer.push(0);
        assert!(MovesReader::default().read(&longer[1..]).is_none());
        for has in [0u8, 8, 0x80] {
            assert!(MovesReader::default().read(&[has]).is_none());
        }
        // Anything at all: no panic, and never more than a datagram can hold.
        for _ in 0..200_000 {
            let mut body = whole[1..].to_vec();
            for _ in 0..1 + rng.next() % 6 {
                let at = rng.next() as usize % body.len();
                body[at] = rng.next() as u8;
            }
            if let Some(messages) = MovesReader::default().read(&body) {
                assert!(messages.len() <= 3);
            }
        }
        // Places that are no numbers go through as they are: the server's own checks are for them.
        let mut odd = me.clone();
        odd.position.x = f32::NAN;
        odd.velocity.y = f32::INFINITY;
        let mut lost = npcs.clone();
        lost[0].position.y = f32::NAN;
        let parts = writer.write(Some(&odd), None, &lost, &mut seq);
        let got = MovesReader::default().read(&parts[0][1..]).unwrap();
        let ClientMessage::Player(q) = &got[0] else { panic!() };
        assert!(q.position.x.is_nan() && (q.velocity.y - 327.67).abs() < 0.01);
        let ClientMessage::NpcStates(batch) = &got[1] else { panic!() };
        assert!(batch.states[0].position.y.is_nan() && batch.states.len() == 9);
    }
}
