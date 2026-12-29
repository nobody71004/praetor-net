//! Authoritative vehicle state for the protocol-8 path.
//!
//! Positions stay in game protocol order (x/y ground, z up), the same order the
//! game adapter sends and reads. Player positions in [`crate::world`] use the
//! compact x/z-ground order, so callers convert at the boundary.

use std::collections::{HashMap, HashSet};

use crate::proto8::{
    Quat, SeatOccupant, Vec3, VehicleInput, VehicleSnapshot, WorldEvent, MAX_VEHICLE_SEATS,
};

pub const MAX_VEHICLES: usize = 1_000;
pub const MAX_CLAIMED_PER_PLAYER: usize = 8;
/// How far the claiming player may be from the vehicle they claim.
pub const MAX_VEHICLE_CLAIM_DISTANCE: f32 = 30.0;
/// How far a player may be from a network vehicle when entering it.
pub const MAX_VEHICLE_ENTRY_DISTANCE: f32 = 15.0;
pub const MAX_VEHICLE_SPEED_MPS: f32 = 120.0;
pub const MAX_VEHICLE_VERTICAL_SPEED_MPS: f32 = 60.0;
/// An empty claimed vehicle despawns after this long.
pub const CLAIMED_IDLE_DESPAWN_MS: u64 = 10 * 60 * 1000;
/// An empty vehicle whose owner left despawns after this long.
pub const ORPHAN_DESPAWN_MS: u64 = 30 * 1000;

#[derive(Clone, Debug)]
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
    /// The driver's last reported body state byte, so a driver's unchanged
    /// input cannot undo a passenger's door or window change.
    pub last_input_doors: u8,
    /// Claiming player; 0 for server/mod vehicles, which never despawn.
    pub owner: u64,
    /// The claimer's token, so a repeated claim is idempotent.
    pub claim: u32,
    pub occupants: [u64; MAX_VEHICLE_SEATS],
    pub seq: u32,
    pub last_update_ms: u64,
    pub last_occupied_ms: u64,
    pub created_ms: u64,
}

/// Whether a client's state is not newer than the last one that counted; none
/// counted yet when that is 0. The numbers go round.
fn stale(seq: u32, last: u32) -> bool {
    last != 0 && seq.wrapping_sub(last) as i32 <= 0
}

impl Vehicle {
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
            last_input_doors: 0,
            owner: 0,
            claim: 0,
            occupants: [0; MAX_VEHICLE_SEATS],
            seq: 0,
            last_update_ms: 0,
            last_occupied_ms: at_ms,
            created_ms: at_ms,
        }
    }

    pub fn contains(&self, player_id: u64) -> bool {
        self.occupants.contains(&player_id)
    }

    pub fn is_empty(&self) -> bool {
        self.occupants.iter().all(|id| *id == 0)
    }

    pub fn seat_of(&self, player_id: u64) -> Option<u8> {
        self.occupants
            .iter()
            .position(|id| *id == player_id)
            .map(|seat| seat as u8)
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
            age_ms: at_ms
                .saturating_sub(self.last_update_ms)
                .min(u16::MAX as u64) as u16,
        }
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

#[derive(Default)]
pub struct EventOutcome {
    /// Events every client receives.
    pub broadcast: Vec<WorldEvent>,
    /// Events only the acting client receives.
    pub reply: Vec<WorldEvent>,
}

impl EventOutcome {
    pub fn rejected(vehicle_id: u64, seat: u8, reason: String) -> Self {
        Self {
            broadcast: Vec::new(),
            reply: vec![WorldEvent::VehicleEnterRejected {
                vehicle_id,
                seat,
                reason,
            }],
        }
    }
}

pub struct VehicleStore {
    vehicles: HashMap<u64, Vehicle>,
    next_id: u64,
}

impl Default for VehicleStore {
    fn default() -> Self {
        Self::new()
    }
}

impl VehicleStore {
    pub fn new() -> Self {
        Self {
            vehicles: HashMap::new(),
            next_id: 1,
        }
    }

    pub fn len(&self) -> usize {
        self.vehicles.len()
    }

    pub fn is_empty(&self) -> bool {
        self.vehicles.is_empty()
    }

    pub fn get(&self, id: u64) -> Option<&Vehicle> {
        self.vehicles.get(&id)
    }

    pub fn owned_by(&self, player_id: u64) -> usize {
        self.vehicles
            .values()
            .filter(|vehicle| vehicle.owner == player_id)
            .count()
    }

    pub fn snapshots_near(
        &self,
        origin: Vec3,
        radius_m: f32,
        cap: usize,
        own_vehicle: u64,
        at_ms: u64,
    ) -> Vec<VehicleSnapshot> {
        let r2 = radius_m * radius_m;
        let mut near: Vec<(f32, &Vehicle)> = self
            .vehicles
            .values()
            .filter(|vehicle| {
                vehicle.id == own_vehicle || vehicle.position.distance_sq(origin) <= r2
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
        near.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.id.cmp(&b.1.id)));
        near.truncate(cap);
        near.into_iter()
            .map(|(_, vehicle)| vehicle.snapshot_at(at_ms))
            .collect()
    }

    pub fn all_snapshots(&self, at_ms: u64) -> Vec<VehicleSnapshot> {
        self.vehicles
            .values()
            .map(|vehicle| vehicle.snapshot_at(at_ms))
            .collect()
    }

    pub fn claim(
        &mut self,
        player_id: u64,
        player_pos: Vec3,
        claim: u32,
        model: u64,
        position: Vec3,
        rotation: Quat,
        seat: u8,
        at_ms: u64,
    ) -> EventOutcome {
        if seat as usize >= MAX_VEHICLE_SEATS {
            return EventOutcome::rejected(0, seat, format!("seat {seat} is out of range"));
        }
        if model == 0 || !position.is_finite() || !rotation.is_finite() {
            return EventOutcome::rejected(0, seat, "invalid vehicle claim".to_string());
        }
        let distance = player_pos.distance_sq(position).sqrt();
        if !distance.is_finite() || distance > MAX_VEHICLE_CLAIM_DISTANCE {
            return EventOutcome::rejected(
                0,
                seat,
                format!("claimed vehicle is {distance:.1} m away"),
            );
        }
        let existing = self
            .vehicles
            .values()
            .find(|vehicle| vehicle.owner == player_id && vehicle.claim == claim)
            .map(|vehicle| vehicle.id);
        if let Some(vehicle_id) = existing {
            let mut outcome = EventOutcome::default();
            match self.take_seat(player_id, player_pos, 0, vehicle_id, seat, at_ms, MAX_VEHICLE_CLAIM_DISTANCE) {
                Ok(events) => outcome.broadcast = events,
                Err(reason) => return EventOutcome::rejected(vehicle_id, seat, reason),
            }
            outcome.reply.push(WorldEvent::VehicleClaimed {
                player_id,
                claim,
                vehicle_id,
                seat,
            });
            return outcome;
        }

        let mut outcome = EventOutcome::default();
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
                    "too many occupied vehicles claimed by this player".to_string(),
                );
            };
            let (_, vehicle_id, _) = owned.remove(index);
            self.vehicles.remove(&vehicle_id);
            outcome
                .broadcast
                .push(WorldEvent::VehicleRemoved { vehicle_id });
        }
        if self.vehicles.len() >= MAX_VEHICLES {
            return EventOutcome::rejected(0, seat, "server vehicle limit reached".to_string());
        }
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1).max(1);
        let mut vehicle = Vehicle::new(id, model, position, at_ms);
        vehicle.rotation = rotation;
        vehicle.owner = player_id;
        vehicle.claim = claim;
        vehicle.last_update_ms = at_ms;
        self.vehicles.insert(id, vehicle);
        let snapshot = self
            .vehicles
            .get(&id)
            .expect("just inserted")
            .snapshot_at(at_ms);
        outcome
            .broadcast
            .push(WorldEvent::VehicleSpawned { vehicle: snapshot });
        // Whoever claims a vehicle sits in it already in his own game: the limit for walking up to one does not count here.
        match self.take_seat(player_id, player_pos, 0, id, seat, at_ms, MAX_VEHICLE_CLAIM_DISTANCE) {
            Ok(events) => outcome.broadcast.extend(events),
            Err(reason) => {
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
        outcome.reply.push(WorldEvent::VehicleClaimed {
            player_id,
            claim,
            vehicle_id: id,
            seat,
        });
        outcome
    }

    /// Seat a player. `current_vehicle` is the player's previous vehicle, if
    /// any; it is cleared first when it differs.
    pub fn enter(
        &mut self,
        player_id: u64,
        player_pos: Vec3,
        current_vehicle: u64,
        vehicle_id: u64,
        seat: u8,
        at_ms: u64,
    ) -> Result<Vec<WorldEvent>, String> {
        self.take_seat(player_id, player_pos, current_vehicle, vehicle_id, seat, at_ms, MAX_VEHICLE_ENTRY_DISTANCE)
    }

    #[allow(clippy::too_many_arguments)]
    fn take_seat(
        &mut self,
        player_id: u64,
        player_pos: Vec3,
        current_vehicle: u64,
        vehicle_id: u64,
        seat: u8,
        at_ms: u64,
        reach: f32,
    ) -> Result<Vec<WorldEvent>, String> {
        if seat as usize >= MAX_VEHICLE_SEATS {
            return Err(format!("seat {seat} is out of range"));
        }
        let vehicle = self
            .vehicles
            .get(&vehicle_id)
            .ok_or_else(|| format!("vehicle {vehicle_id} does not exist"))?;
        let distance = player_pos.distance_sq(vehicle.position).sqrt();
        let allowed = reach + vehicle.speed() * 0.5;
        if !distance.is_finite() || distance > allowed {
            return Err(format!(
                "too far from vehicle {vehicle_id} ({distance:.1} m, limit {allowed:.1} m)"
            ));
        }
        if current_vehicle == vehicle_id && vehicle.occupants[seat as usize] == player_id {
            return Ok(Vec::new());
        }
        let holder = vehicle.occupants[seat as usize];
        if holder != 0 && holder != player_id {
            return Err(format!(
                "seat {seat} of vehicle {vehicle_id} is taken by player {holder}"
            ));
        }

        let mut events = Vec::new();
        if current_vehicle != 0 && current_vehicle != vehicle_id {
            if self.clear_player(player_id, current_vehicle, at_ms) {
                events.push(WorldEvent::VehicleExited {
                    player_id,
                    vehicle_id: current_vehicle,
                });
            }
        }
        let vehicle = self
            .vehicles
            .get_mut(&vehicle_id)
            .ok_or_else(|| format!("vehicle {vehicle_id} does not exist"))?;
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
            if vehicle.driver != player_id {
                vehicle.seq = 0; // every driver numbers by himself
            }
            vehicle.driver = player_id;
            vehicle.last_input_doors = 0;
        }
        vehicle.last_occupied_ms = at_ms;
        events.push(WorldEvent::VehicleEntered {
            player_id,
            vehicle_id,
            seat,
        });
        Ok(events)
    }

    pub fn exit(&mut self, player_id: u64, vehicle_id: u64, at_ms: u64) -> Option<WorldEvent> {
        if vehicle_id == 0 {
            return None;
        }
        if !self.clear_player(player_id, vehicle_id, at_ms) {
            return None;
        }
        Some(WorldEvent::VehicleExited {
            player_id,
            vehicle_id,
        })
    }

    fn clear_player(&mut self, player_id: u64, vehicle_id: u64, at_ms: u64) -> bool {
        let Some(vehicle) = self.vehicles.get_mut(&vehicle_id) else {
            return false;
        };
        let mut found = false;
        for seat in 0..MAX_VEHICLE_SEATS {
            if vehicle.occupants[seat] == player_id {
                vehicle.occupants[seat] = 0;
                found = true;
            }
        }
        if vehicle.driver == player_id {
            vehicle.driver = 0;
            vehicle.last_input_doors = 0;
            vehicle.velocity = Vec3::new(0.0, 0.0, 0.0);
            vehicle.honk = false;
        }
        vehicle.last_occupied_ms = at_ms;
        found
    }

    /// Driver-only movement update. Returns false for a stale or impossible
    /// packet, which the caller counts as a violation.
    pub fn apply_input(&mut self, player_id: u64, input: &VehicleInput, at_ms: u64) -> bool {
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
        let dt = at_ms.saturating_sub(vehicle.last_update_ms).max(1) as f32 / 1000.0;
        let distance = vehicle.position.distance_sq(input.position).sqrt();
        if distance > MAX_VEHICLE_SPEED_MPS * dt + 8.0 {
            // Keep the sequence so a bad packet is not retried, but hold the
            // last good transform.
            vehicle.seq = input.seq;
            return false;
        }
        vehicle.seq = input.seq;
        vehicle.position = input.position;
        vehicle.rotation = input.rotation;
        let speed_h = input.velocity.x.hypot(input.velocity.y);
        let speed_v = input.velocity.z.abs();
        vehicle.velocity =
            if speed_h > MAX_VEHICLE_SPEED_MPS || speed_v > MAX_VEHICLE_VERTICAL_SPEED_MPS {
                let scale = if speed_h > MAX_VEHICLE_SPEED_MPS {
                    MAX_VEHICLE_SPEED_MPS / speed_h
                } else {
                    1.0
                };
                Vec3::new(
                    input.velocity.x * scale,
                    input.velocity.y * scale,
                    input.velocity.z.clamp(
                        -MAX_VEHICLE_VERTICAL_SPEED_MPS,
                        MAX_VEHICLE_VERTICAL_SPEED_MPS,
                    ),
                )
            } else {
                input.velocity
            };
        let health_cap = if vehicle.health <= 0.0 {
            5000.0
        } else {
            vehicle.health + 200.0
        };
        vehicle.health = input.health.clamp(0.0, health_cap.min(5000.0));
        // Only the bits the driver changed since its last packet are applied:
        // a passenger's door, hood, trunk or window bit must survive the
        // driver's next state packet.
        let changed_doors = input.doors ^ vehicle.last_input_doors;
        vehicle.last_input_doors = input.doors;
        vehicle.doors = (vehicle.doors & !changed_doors) | (input.doors & changed_doors);
        vehicle.honk = input.honk;
        vehicle.engine = input.engine;
        vehicle.flags = input.flags;
        vehicle.last_update_ms = at_ms;
        vehicle.last_occupied_ms = at_ms;
        true
    }

    pub fn door(&mut self, player_id: u64, vehicle_id: u64, doors: u8) -> Option<WorldEvent> {
        let vehicle = self.vehicles.get_mut(&vehicle_id)?;
        if !vehicle.contains(player_id) {
            return None;
        }
        vehicle.doors = doors;
        Some(WorldEvent::VehicleDoor {
            source: player_id,
            vehicle_id,
            doors: vehicle.doors,
        })
    }

    pub fn honk(&mut self, player_id: u64, vehicle_id: u64, honk: bool) -> Option<WorldEvent> {
        let vehicle = self.vehicles.get_mut(&vehicle_id)?;
        if !vehicle.contains(player_id) {
            return None;
        }
        vehicle.honk = honk;
        Some(WorldEvent::VehicleHonk {
            source: player_id,
            vehicle_id,
            honk,
        })
    }

    pub fn seat_of(&self, player_id: u64) -> Option<(u64, u8)> {
        self.vehicles
            .values()
            .find_map(|vehicle| vehicle.seat_of(player_id).map(|seat| (vehicle.id, seat)))
    }

    /// Clear the player's seat and remove the empty vehicles they own.
    pub fn leave(&mut self, player_id: u64, at_ms: u64) -> Vec<WorldEvent> {
        let mut events = Vec::new();
        let occupied: Vec<u64> = self
            .vehicles
            .values()
            .filter(|vehicle| vehicle.contains(player_id))
            .map(|vehicle| vehicle.id)
            .collect();
        for vehicle_id in occupied {
            self.clear_player(player_id, vehicle_id, at_ms);
        }
        let doomed: Vec<u64> = self
            .vehicles
            .values()
            .filter(|vehicle| vehicle.owner == player_id && vehicle.is_empty())
            .map(|vehicle| vehicle.id)
            .collect();
        for vehicle_id in doomed {
            self.vehicles.remove(&vehicle_id);
            events.push(WorldEvent::VehicleRemoved { vehicle_id });
        }
        events
    }

    /// Remove empty claimed vehicles that are idle or whose owner left.
    pub fn sweep(&mut self, at_ms: u64, connected: &HashSet<u64>) -> Vec<WorldEvent> {
        let doomed: Vec<u64> = self
            .vehicles
            .values()
            .filter(|vehicle| vehicle.owner != 0 && vehicle.is_empty())
            .filter(|vehicle| {
                let idle = at_ms.saturating_sub(vehicle.last_occupied_ms);
                idle >= CLAIMED_IDLE_DESPAWN_MS
                    || (!connected.contains(&vehicle.owner) && idle >= ORPHAN_DESPAWN_MS)
            })
            .map(|vehicle| vehicle.id)
            .collect();
        let mut events = Vec::new();
        for vehicle_id in doomed {
            self.vehicles.remove(&vehicle_id);
            events.push(WorldEvent::VehicleRemoved { vehicle_id });
        }
        events
    }
}
