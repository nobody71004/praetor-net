//! A zone's whole state on its way to the gateway, as flat bytes.
//!
//! The gateway asks every zone for its state up to forty times a second. Field
//! by field through serde that was the largest single cost of a full zone; a
//! player is 89 fixed bytes here, written and read in one go, sorted by id, and
//! his name travels once per connection.

use std::sync::Arc;

use pnet_core::game_protocol::{NpcSnapshot, Vec3, VehicleSnapshot, WorldSnapshot};
use pnet_core::proto10::{PlayerState, RawState};
use serde::{Deserialize, Serialize};

/// Bytes that serde moves in one piece, not one by one.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Blob(pub Vec<u8>);

impl Serialize for Blob {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_bytes(&self.0)
    }
}

impl<'de> Deserialize<'de> for Blob {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct Bytes;
        impl serde::de::Visitor<'_> for Bytes {
            type Value = Blob;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("bytes")
            }
            fn visit_bytes<E>(self, v: &[u8]) -> Result<Blob, E> {
                Ok(Blob(v.to_vec()))
            }
            fn visit_byte_buf<E>(self, v: Vec<u8>) -> Result<Blob, E> {
                Ok(Blob(v))
            }
        }
        d.deserialize_byte_buf(Bytes)
    }
}

/// How busy a zone is, with every state it sends.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub(crate) struct ZoneLoad {
    /// Share of the last second in which the zone's world was locked by work.
    pub busy: f32,
    /// Longest wait of its tick in the last second, in milliseconds.
    pub tick_late_ms: u32,
    pub players: u32,
}

const PLAYER_BYTES: usize = 89;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct PackedState {
    tick: u64,
    server_time_ms: u64,
    world: WorldSnapshot,
    players: Blob,
    /// Index in `players` and name, for those this connection has not sent.
    names: Vec<(u32, String)>,
    vehicles: Vec<VehicleSnapshot>,
    npcs: Vec<NpcSnapshot>,
    pub load: ZoneLoad,
}

/// A zone's state as it was copied under the lock: the players as rows in no
/// order, everything else as it is. Copying whole `PlayerState`s held the lock
/// four times as long, most of it to count one more user of every name.
pub(crate) struct Rows {
    pub tick: u64,
    pub server_time_ms: u64,
    pub world: WorldSnapshot,
    /// Id, and where his row is.
    pub ids: Vec<(u64, u32)>,
    pub bytes: Vec<u8>,
    pub vehicles: Vec<VehicleSnapshot>,
    pub npcs: Vec<NpcSnapshot>,
}

/// One player's row. A name never changes while its player is online, so it
/// is not in here.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Row {
    pub id: u64,
    pub position: [f32; 3],
    pub velocity: [f32; 3],
    pub yaw: f32,
    pub pitch: f32,
    pub health: f32,
    pub armor: f32,
    pub weapon: u32,
    pub flags: u32,
    pub vehicle_id: u64,
    pub seat: u8,
    pub seq: u32,
    pub age_ms: u16,
    pub character_hash: u32,
    pub model: u64,
    pub level: u16,
    pub xp: u32,
}

impl Rows {
    pub fn with_capacity(players: usize) -> Self {
        Self {
            tick: 0,
            server_time_ms: 0,
            world: WorldSnapshot::default(),
            ids: Vec::with_capacity(players),
            bytes: Vec::with_capacity(players * PLAYER_BYTES),
            vehicles: Vec::new(),
            npcs: Vec::new(),
        }
    }

    pub fn push(&mut self, row: &Row) {
        self.ids.push((row.id, self.ids.len() as u32));
        self.bytes.extend_from_slice(&to_bytes(row));
    }
}

/// The zone's side of one connection: whose names it has sent.
#[derive(Default)]
pub(crate) struct SentNames {
    sent: Vec<u64>,
}

impl SentNames {
    /// `names` looks up the names of players this connection has not sent. A
    /// player missing from one state gets his name again when he comes back.
    pub fn pack(&mut self, mut rows: Rows, load: ZoneLoad, names: impl FnOnce(&[u64]) -> Vec<Option<String>>) -> PackedState {
        rows.ids.sort_unstable();
        let mut bytes = Vec::with_capacity(rows.bytes.len());
        let mut fresh = Vec::new();
        let mut places = Vec::new();
        let mut sent = Vec::with_capacity(rows.ids.len());
        let mut before = self.sent.iter().peekable();
        for (at, (id, index)) in rows.ids.iter().enumerate() {
            while before.next_if(|old| *old < id).is_some() {}
            if before.peek() != Some(&id) {
                fresh.push(*id);
                places.push(at as u32);
            }
            sent.push(*id);
            let from = *index as usize * PLAYER_BYTES;
            bytes.extend_from_slice(&rows.bytes[from..from + PLAYER_BYTES]);
        }
        self.sent = sent;
        let mut named = Vec::with_capacity(fresh.len());
        if !fresh.is_empty() {
            for ((at, id), name) in places.into_iter().zip(&fresh).zip(names(&fresh)) {
                match name {
                    Some(name) => named.push((at, name)),
                    // Left between the copy and now: ask again if he is back.
                    None => {
                        if let Ok(gone) = self.sent.binary_search(id) {
                            self.sent.remove(gone);
                        }
                    }
                }
            }
        }
        let mut vehicles = rows.vehicles;
        vehicles.sort_unstable_by_key(|v| v.id);
        PackedState {
            tick: rows.tick,
            server_time_ms: rows.server_time_ms,
            world: rows.world,
            players: Blob(bytes),
            names: named,
            vehicles,
            npcs: rows.npcs,
            load,
        }
    }
}

/// The gateway's side: every player's name as one shared string.
#[derive(Default)]
pub(super) struct KnownNames {
    known: Vec<(u64, Arc<str>)>,
}

impl KnownNames {
    /// `None` for a state that is not whole.
    pub fn unpack(&mut self, state: PackedState) -> Option<RawState> {
        let (rows, []) = state.players.0.as_chunks::<PLAYER_BYTES>() else {
            return None;
        };
        let nameless: Arc<str> = Arc::from("");
        let mut players = Vec::with_capacity(rows.len());
        let mut known = Vec::with_capacity(rows.len());
        let mut before = self.known.iter().peekable();
        let mut fresh = state.names.iter().peekable();
        let mut last = 0;
        for (at, row) in rows.iter().enumerate() {
            let mut p = from_bytes(row, &nameless);
            if at > 0 && p.id <= last {
                return None;
            }
            last = p.id;
            while before.next_if(|(old, _)| *old < p.id).is_some() {}
            if let Some((_, name)) = fresh.next_if(|(index, _)| *index as usize == at) {
                p.name = name.as_str().into();
            } else if let Some((_, name)) = before.peek().filter(|(old, _)| *old == p.id) {
                p.name = name.clone();
            }
            known.push((p.id, p.name.clone()));
            players.push(p);
        }
        self.known = known;
        Some(RawState {
            tick: state.tick,
            server_time_ms: state.server_time_ms,
            world: state.world,
            players,
            vehicles: state.vehicles,
            npcs: state.npcs,
        })
    }
}

fn to_bytes(p: &Row) -> [u8; PLAYER_BYTES] {
    let mut row = [0u8; PLAYER_BYTES];
    let mut at = 0;
    macro_rules! put {
        ($($value:expr),*) => {$(
            let bytes = $value.to_le_bytes();
            row[at..at + bytes.len()].copy_from_slice(&bytes);
            at += bytes.len();
        )*};
    }
    put!(
        p.id, p.position[0], p.position[1], p.position[2], p.velocity[0], p.velocity[1], p.velocity[2], p.yaw, p.pitch,
        p.health, p.armor, p.weapon, p.flags, p.vehicle_id, p.seat, p.seq, p.age_ms, p.character_hash, p.model,
        p.level, p.xp
    );
    debug_assert_eq!(at, PLAYER_BYTES);
    row
}

fn from_bytes(row: &[u8; PLAYER_BYTES], name: &Arc<str>) -> PlayerState {
    let mut at = 0;
    macro_rules! get {
        ($kind:ty) => {{
            const SIZE: usize = std::mem::size_of::<$kind>();
            let mut bytes = [0u8; SIZE];
            bytes.copy_from_slice(&row[at..at + SIZE]);
            at += SIZE;
            <$kind>::from_le_bytes(bytes)
        }};
    }
    let player = PlayerState {
        id: get!(u64),
        name: name.clone(),
        position: Vec3::new(get!(f32), get!(f32), get!(f32)),
        velocity: Vec3::new(get!(f32), get!(f32), get!(f32)),
        yaw: get!(f32),
        pitch: get!(f32),
        health: get!(f32),
        armor: get!(f32),
        weapon: get!(u32),
        flags: get!(u32),
        vehicle_id: get!(u64),
        seat: get!(u8),
        seq: get!(u32),
        age_ms: get!(u16),
        character_hash: get!(u32),
        model: get!(u64),
        level: get!(u16),
        xp: get!(u32),
    };
    debug_assert_eq!(at, PLAYER_BYTES);
    player
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(id: u64) -> Row {
        Row {
            id,
            position: [1.5, -2.5, id as f32],
            velocity: [0.1, 0.2, 0.3],
            yaw: 1.0,
            pitch: -0.5,
            health: 77.5,
            armor: 12.0,
            weapon: 9,
            flags: 0x8000_0001,
            vehicle_id: (3 << 32) | 7,
            seat: 2,
            seq: 123_456,
            age_ms: 777,
            character_hash: 0xdead_beef,
            model: 0x0123_4567_89ab_cdef,
            level: 40,
            xp: 9_999,
        }
    }

    fn rows(ids: &[u64]) -> Rows {
        let mut rows = Rows::with_capacity(ids.len());
        rows.tick = 5;
        for id in ids {
            rows.push(&row(*id));
        }
        rows
    }

    fn lookup(ids: &[u64]) -> Vec<Option<String>> {
        ids.iter().map(|id| Some(format!("name-{id}"))).collect()
    }

    /// One poll through bincode, as over the RPC. Returns the names that went
    /// over the wire and the state the gateway has after it.
    fn poll(zone: &mut SentNames, gateway: &mut KnownNames, ids: &[u64]) -> (Vec<String>, RawState) {
        let packed = zone.pack(rows(ids), ZoneLoad::default(), lookup);
        let packed: PackedState = bincode::deserialize(&bincode::serialize(&packed).unwrap()).unwrap();
        let sent = packed.names.iter().map(|(_, name)| name.clone()).collect();
        (sent, gateway.unpack(packed).expect("a whole state"))
    }

    #[test]
    fn every_field_arrives_and_players_are_sorted() {
        let (_, got) = poll(&mut SentNames::default(), &mut KnownNames::default(), &[9, 3]);
        assert_eq!(got.players.iter().map(|p| p.id).collect::<Vec<_>>(), [3, 9]);
        let (p, want) = (&got.players[1], row(9));
        let same = Row {
            id: p.id,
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
            age_ms: p.age_ms,
            character_hash: p.character_hash,
            model: p.model,
            level: p.level,
            xp: p.xp,
        };
        assert_eq!((same, &*p.name), (want, "name-9"));
    }

    #[test]
    fn a_name_travels_once_per_connection() {
        let (mut zone, mut gateway) = (SentNames::default(), KnownNames::default());
        let shown = |state: &RawState| state.players.iter().map(|p| p.name.to_string()).collect::<Vec<_>>();
        let (sent, first) = poll(&mut zone, &mut gateway, &[1, 2]);
        assert_eq!((sent, shown(&first)), (vec!["name-1".into(), "name-2".into()], vec!["name-1".into(), "name-2".into()]));
        let (sent, second) = poll(&mut zone, &mut gateway, &[2, 1]);
        assert!(sent.is_empty());
        assert_eq!(shown(&second), ["name-1", "name-2"]);
        assert!(Arc::ptr_eq(&first.players[0].name, &second.players[0].name), "one string per player");
        // The second leaves this zone and comes back: his name goes again.
        let (sent, one) = poll(&mut zone, &mut gateway, &[1]);
        assert_eq!((sent.len(), shown(&one)), (0, vec!["name-1".to_string()]));
        let (sent, both) = poll(&mut zone, &mut gateway, &[1, 2, 7]);
        assert_eq!((sent, shown(&both).len()), (vec!["name-2".to_string(), "name-7".to_string()], 3));
        // A new connection starts over.
        let (sent, _) = poll(&mut SentNames::default(), &mut KnownNames::default(), &[1]);
        assert_eq!(sent, ["name-1"]);
        // Somebody left while the state was packed: his name is asked for again.
        let packed = zone.pack(rows(&[1, 9]), ZoneLoad::default(), |_| vec![None]);
        assert!(packed.names.is_empty());
        let (sent, _) = poll(&mut zone, &mut gateway, &[1, 9]);
        assert_eq!(sent, ["name-9"]);
    }

    #[test]
    fn a_broken_state_is_refused() {
        let mut packed = SentNames::default().pack(rows(&[1, 2]), ZoneLoad::default(), lookup);
        packed.players.0.pop();
        assert!(KnownNames::default().unpack(packed).is_none());
        let mut packed = SentNames::default().pack(rows(&[1, 2]), ZoneLoad::default(), lookup);
        packed.players.0.rotate_left(PLAYER_BYTES);
        assert!(KnownNames::default().unpack(packed).is_none(), "not sorted");
    }
}
