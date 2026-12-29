//! `--roam`: bots that move like players across the whole map.
//!
//! Every bot stands still for a moment after its Welcome (the server needs a
//! position before it accepts a car claim), then:
//!
//! * on foot, it walks, jogs or sprints to a waypoint, sometimes stops for a
//!   few seconds, and picks the next one. The `--crowd` bots stay within
//!   `CROWD_RADIUS_M` of `--center` (where a game client watches), so they
//!   keep crossing the zone corner; the others take 200-900 m legs over the
//!   whole `--area`.
//! * a driver (`--drivers` share) claims a car (`ClaimVehicle`, the Ganado by
//!   default) and drives it: crowd drivers at 9-20 m/s within
//!   `CROWD_DRIVE_RADIUS_M` of the centre, the others at 15-38 m/s on
//!   0.8-2.5 km legs. A driver whose claim the server refuses five times walks
//!   instead.
//!
//! Turns are rate-limited (a car cannot spin on the spot), and nobody is at
//! full speed or at a stop from one moment to the next, so what a game client
//! shows is smooth driving and running, and the zone cluster sees a steady
//! stream of border crossings with cars and their drivers.

use std::f32::consts::{PI, TAU};
use std::fs::File;
use std::io::{LineWriter, Write};
use std::sync::Mutex;

use pnet_core::client::{Client, ClientEvent};
use pnet_core::game_protocol as game;
use pnet_core::pace::{self, Need, Pace};
use pnet_core::proto::KIND_APP8;

/// Pedestrians of the crowd stay this close to the centre, unless
/// `--crowd-radius` says more or less.
pub const CROWD_RADIUS_M: f32 = 90.0;
/// Crowd drivers stay this close to the centre.
pub const CROWD_DRIVE_RADIUS_M: f32 = 220.0;
/// Standing still after the Welcome before moving or claiming a car.
const SETTLE_MS: u64 = 2_000;
const CLAIM_RETRY_MS: u64 = 3_000;
const MAX_CLAIM_TRIES: u32 = 5;
/// How fast a person and a car get faster or slower, m/s².
const FOOT_GRIP: f32 = 12.0;
const CAR_GRIP: f32 = 7.0;
/// One claim per bot, so the claim number is always this.
const CLAIM_ID: u32 = 1;
/// The pistol's number on the wire (`mod/eagle-eye-gns.hpp`).
const PISTOL_ID: u32 = 1;

pub struct RoamConfig {
    pub area: Option<[f32; 4]>,
    pub center: [f32; 2],
    /// A person's height at `center`, and what the ground gains for each metre
    /// to +x and to +y (`--slope`): an apron of 200 m is not level.
    pub height: f32,
    pub slope: [f32; 2],
    pub car_model: u64,
    pub drivers: f32,
    /// This share of the bots carries a pistol, and on half of its ways walks
    /// with it pointed at `center`, whatever way it goes.
    pub aimers: f32,
    /// Point on a zone border, X,Y: the crowd bots dip across the nearest
    /// border line (x = X or y = Y) and back home, again and again.
    pub dip: Option<[f32; 2]>,
    /// Farthest a bot dips across the border, in metres.
    pub dip_radius: f32,
    /// The crowd's people stay this close to `center`.
    pub crowd_radius: f32,
    /// Nobody of the crowd takes a car.
    pub crowd_on_foot: bool,
    /// Least time between two states of one kind (`--rate`).
    pub least_ms: u64,
    /// Every state that a bot sends, a line each (`--trace`): what really
    /// happened, for a test that looks at what somebody else's game shows.
    pub trace: Option<Mutex<LineWriter<File>>>,
}

impl RoamConfig {
    /// `kind id milliseconds x y z vx vy`: when by the clock of this machine.
    fn note(&self, kind: char, id: u64, stamp: u32, at: game::Vec3, velocity: [f32; 2]) {
        if let Some(trace) = &self.trace {
            let ms = pace::STAMP_EPOCH_MS + f64::from(stamp) * pace::STAMP_UNIT_MS;
            let mut out = trace.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let _ = writeln!(out, "{kind} {id} {ms:.0} {:.4} {:.4} {:.4} {:.4} {:.4}", at.x, at.y, at.z, velocity[0], velocity[1]);
        }
    }
}

/// The game counts a person's place at his hips and a car's at its middle.
const CAR_BELOW_PERSON_M: f32 = 0.45;

impl RoamConfig {
    fn height_at(&self, x: f32, y: f32) -> f32 {
        self.height + (x - self.center[0]) * self.slope[0] + (y - self.center[1]) * self.slope[1]
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Mode {
    /// Standing after the Welcome.
    Settling,
    /// A driver waiting for its car.
    Claiming,
    Walking,
    Driving,
}

pub struct RoamBot {
    pub crowd: bool,
    pub driver: bool,
    /// Has a pistol, and points it at the centre on this way.
    armed: bool,
    aiming: bool,
    pub mode: Mode,
    pos: [f32; 2],
    /// Start spot: the home a --dip bot comes back to.
    home: [f32; 2],
    /// --dip: true when the next target is across the border.
    dipping: bool,
    /// Direction of travel, radians from +X (`heading` turns it into the
    /// game's yaw).
    yaw: f32,
    /// The speed of this leg, and how fast he is right now.
    speed: f32,
    going: f32,
    target: [f32; 2],
    leg_started_ms: u64,
    leg_budget_ms: u64,
    idle_until_ms: u64,
    welcomed_ms: Option<u64>,
    last_ms: u64,
    rng: u64,
    seq: u32,
    vehicle_seq: u32,
    pace: Pace,
    pub vehicle_id: u64,
    claim_tries: u32,
    next_claim_ms: u64,
    pub claims_sent: u32,
    pub claims_refused: u32,
    pub gave_up: bool,
    pub travelled_m: f64,
    pub vehicle_inputs: u64,
    pub legs: u64,
    pub last_refusal: Option<String>,
}

fn splitmix(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

fn wrap_angle(mut a: f32) -> f32 {
    while a > PI {
        a -= TAU;
    }
    while a < -PI {
        a += TAU;
    }
    a
}

/// The game's heading for a direction of travel: radians counter-clockwise
/// from +Y (`crowd.rs`, the GNS bots), where travel along `angle` (from +X)
/// is the heading `angle - 90°`.
fn heading(angle: f32) -> f32 {
    wrap_angle(angle - PI / 2.0)
}

impl RoamBot {
    /// `start` is the bot's spot (game x/y); `crowd` keeps it near the centre.
    pub fn new(index: usize, start: [f32; 2], crowd: bool, cfg: &RoamConfig) -> Self {
        let mut rng = 0xC0FF_EE00_D15E_A5E5 ^ (index as u64).wrapping_mul(0x2545_F491_4F6C_DD1D);
        let roll = (splitmix(&mut rng) >> 40) as f32 / (1u64 << 24) as f32;
        Self {
            crowd,
            driver: roll < cfg.drivers && !(crowd && cfg.crowd_on_foot),
            armed: roll >= cfg.drivers && roll < cfg.drivers + cfg.aimers,
            aiming: false,
            mode: Mode::Settling,
            pos: start,
            home: start,
            dipping: false,
            yaw: (splitmix(&mut rng) >> 40) as f32 / (1u64 << 24) as f32 * TAU,
            speed: 0.0,
            going: 0.0,
            target: start,
            leg_started_ms: 0,
            leg_budget_ms: 0,
            idle_until_ms: 0,
            welcomed_ms: None,
            last_ms: 0,
            rng,
            seq: 0,
            vehicle_seq: 0,
            pace: Pace::default(),
            vehicle_id: 0,
            claim_tries: 0,
            next_claim_ms: 0,
            claims_sent: 0,
            claims_refused: 0,
            gave_up: false,
            travelled_m: 0.0,
            vehicle_inputs: 0,
            legs: 0,
            last_refusal: None,
        }
    }

    /// The connection was made again: his car is gone, and he goes on from
    /// where he is.
    pub fn start_again(&mut self) {
        self.mode = Mode::Settling;
        self.welcomed_ms = None;
        self.last_ms = 0;
        self.speed = 0.0;
        self.going = 0.0;
        self.vehicle_id = 0;
        self.claim_tries = 0;
        self.gave_up = false;
    }

    fn unit(&mut self) -> f32 {
        (splitmix(&mut self.rng) >> 40) as f32 / (1u64 << 24) as f32
    }

    /// How fast he is right now, m/s.
    pub fn speed(&self) -> f32 {
        self.going
    }

    /// The server's answers to this bot's claim.
    pub fn on_event(&mut self, event: &ClientEvent) {
        let ClientEvent::App { kind, data } = event else {
            return;
        };
        if *kind != KIND_APP8 {
            return;
        }
        match pnet_core::proto8::decode_server(data) {
            Some(game::ServerMessage::Event(game::WorldEvent::VehicleClaimed {
                claim,
                vehicle_id,
                ..
            })) if claim == CLAIM_ID && self.driver && !self.gave_up => {
                self.vehicle_id = vehicle_id;
            }
            Some(game::ServerMessage::Event(game::WorldEvent::VehicleEnterRejected {
                vehicle_id,
                reason,
                ..
            })) if self.mode == Mode::Claiming && (vehicle_id == 0 || vehicle_id == self.vehicle_id) => {
                self.claims_refused += 1;
                self.last_refusal = Some(reason);
                self.vehicle_id = 0;
            }
            Some(game::ServerMessage::Event(game::WorldEvent::VehicleRemoved { vehicle_id }))
                if vehicle_id != 0 && vehicle_id == self.vehicle_id =>
            {
                // The server took the car (a limit or a sweep): claim again.
                self.vehicle_id = 0;
                self.mode = Mode::Claiming;
                self.speed = 0.0;
                self.going = 0.0;
                self.claim_tries = 0;
            }
            _ => {}
        }
    }

    /// The next dip spot across the nearest border line of `cfg.dip`: 5 m to
    /// `dip_radius` past the line from the bot's home side, with +-10 m of
    /// spread along the line.
    fn dip_target(&mut self, cfg: &RoamConfig) -> [f32; 2] {
        let dip = cfg.dip.unwrap_or(cfg.center);
        let radius = cfg.dip_radius.max(10.0);
        let across = 5.0 + self.unit() * (radius - 5.0);
        let along = (self.unit() - 0.5) * 20.0;
        let dx = self.home[0] - dip[0];
        let dy = self.home[1] - dip[1];
        if dx.abs() <= dy.abs() {
            // Nearest border line is x = dip.x.
            let side = if dx >= 0.0 { -1.0 } else { 1.0 };
            [dip[0] + side * across, self.home[1] + along]
        } else {
            // Nearest border line is y = dip.y.
            let side = if dy >= 0.0 { -1.0 } else { 1.0 };
            [self.home[0] + along, dip[1] + side * across]
        }
    }

    fn pick_target(&mut self, cfg: &RoamConfig, now: u64) {
        let driving = self.mode == Mode::Driving;
        let (target, speed, budget_s);
        if self.crowd && cfg.dip.is_some() {
            if self.dipping {
                target = [
                    self.home[0] + (self.unit() - 0.5) * 3.0,
                    self.home[1] + (self.unit() - 0.5) * 3.0,
                ];
                self.dipping = false;
            } else {
                target = self.dip_target(cfg);
                self.dipping = true;
            }
            speed = if driving {
                9.0 + self.unit() * 11.0
            } else {
                self.foot_speed()
            };
        } else if self.crowd {
            let reach = if driving { CROWD_DRIVE_RADIUS_M } else { cfg.crowd_radius };
            let angle = self.unit() * TAU;
            let r = reach * self.unit().sqrt();
            target = [cfg.center[0] + angle.cos() * r, cfg.center[1] + angle.sin() * r];
            speed = if driving {
                9.0 + self.unit() * 11.0
            } else {
                self.foot_speed()
            };
        } else {
            let (lo, hi) = if driving { (800.0, 2_500.0) } else { (200.0, 900.0) };
            let angle = self.unit() * TAU;
            let d = lo + (hi - lo) * self.unit();
            let mut t = [self.pos[0] + angle.cos() * d, self.pos[1] + angle.sin() * d];
            if let Some(area) = cfg.area {
                // Reflect off the area's edges instead of piling up on them.
                // A car needs room to turn before the edge.
                for axis in 0..2 {
                    let margin = if driving { 60.0f32 } else { 20.0 }.min((area[axis + 2] - area[axis]) * 0.2);
                    let (min, max) = (area[axis] + margin, area[axis + 2] - margin);
                    if t[axis] < min {
                        t[axis] = (2.0 * min - t[axis]).min(max);
                    } else if t[axis] > max {
                        t[axis] = (2.0 * max - t[axis]).max(min);
                    }
                }
            }
            target = t;
            speed = if driving {
                15.0 + self.unit() * 23.0
            } else {
                self.foot_speed()
            };
        }
        self.aiming = self.armed && self.unit() < 0.5;
        let speed = if self.aiming { speed.min(1.0 + self.unit()) } else { speed };
        let dx = target[0] - self.pos[0];
        let dy = target[1] - self.pos[1];
        budget_s = (dx.hypot(dy) / speed.max(0.5)) * 2.5 + 10.0;
        self.target = target;
        self.speed = speed;
        self.leg_started_ms = now;
        self.leg_budget_ms = (budget_s * 1000.0) as u64;
        self.legs += 1;
    }

    /// Walk (30%), jog (40%) or sprint (30%).
    fn foot_speed(&mut self) -> f32 {
        let roll = self.unit();
        if roll < 0.3 {
            1.4 + self.unit() * 0.4
        } else if roll < 0.7 {
            3.4 + self.unit() * 0.8
        } else {
            6.0 + self.unit() * 1.0
        }
    }

    /// Advance the bot to `now` and send what is due: movement every input
    /// period, claims while a driver has no car.
    /// `unix_ms` is `now` by the wall clock, which numbers what it sends.
    pub fn drive(&mut self, client: &mut Client, now: u64, unix_ms: f64, cfg: &RoamConfig) {
        let welcomed = *self.welcomed_ms.get_or_insert(now);
        let dt = if self.last_ms == 0 {
            0.0
        } else {
            (now.saturating_sub(self.last_ms) as f32 / 1000.0).min(0.5)
        };
        self.last_ms = now;

        if self.mode == Mode::Settling && now.saturating_sub(welcomed) >= SETTLE_MS {
            if self.driver {
                self.mode = Mode::Claiming;
            } else {
                self.mode = Mode::Walking;
                self.pick_target(cfg, now);
            }
        }
        if self.mode == Mode::Claiming {
            if self.vehicle_id != 0 {
                self.mode = Mode::Driving;
                self.pick_target(cfg, now);
            } else if self.claim_tries >= MAX_CLAIM_TRIES {
                self.gave_up = true;
                self.mode = Mode::Walking;
                self.pick_target(cfg, now);
            } else if now >= self.next_claim_ms {
                self.claim_tries += 1;
                self.claims_sent += 1;
                self.next_claim_ms = now + CLAIM_RETRY_MS;
                let claim = game::ClientMessage::Event(game::ClientEvent::ClaimVehicle {
                    claim: CLAIM_ID,
                    model: cfg.car_model,
                    position: game::Vec3::new(
                        self.pos[0],
                        self.pos[1],
                        cfg.height_at(self.pos[0], self.pos[1]) - CAR_BELOW_PERSON_M,
                    ),
                    rotation: crate::upright(heading(self.yaw)),
                    seat: 0,
                    npc: 0,
                });
                if let Ok(body) = game::encode(&claim) {
                    client.send_raw_reliable(KIND_APP8, &body);
                }
            }
        }

        let velocity = if matches!(self.mode, Mode::Walking | Mode::Driving) {
            self.travel(cfg, now, dt)
        } else {
            [0.0, 0.0]
        };
        self.send(client, now, unix_ms, cfg, velocity);
    }

    /// `dt` seconds of his way. The velocity is what the step really was.
    fn travel(&mut self, cfg: &RoamConfig, now: u64, dt: f32) -> [f32; 2] {
        let driving = self.mode == Mode::Driving;
        let mut want = 0.0;
        if now >= self.idle_until_ms {
            let dip_crowd = self.crowd && cfg.dip.is_some();
            // Cars normally turn toward the next waypoint 22 m early (their
            // smallest circle is 20 m); a dip car must reach the far side of
            // the border, or it never crosses.
            let arrive = if driving && !dip_crowd { 22.0 } else { 1.0 };
            let distance = (self.target[0] - self.pos[0]).hypot(self.target[1] - self.pos[1]);
            if distance <= arrive || now.saturating_sub(self.leg_started_ms) > self.leg_budget_ms {
                if !driving && !dip_crowd && self.unit() < 0.25 {
                    // Stop and stand a moment (idle animation for watchers).
                    self.idle_until_ms = now + 800 + (self.unit() * 3_200.0) as u64;
                }
                self.pick_target(cfg, now);
            }
            if now >= self.idle_until_ms {
                // Turn toward the waypoint at a limited rate: cars carve
                // curves, people turn quickly.
                let turn_rate = if driving {
                    (9.0 / self.going.max(1.0)).clamp(0.35, 1.2)
                } else {
                    (20.0 / self.going.max(1.0)).clamp(2.0, 5.0)
                };
                let diff = wrap_angle((self.target[1] - self.pos[1]).atan2(self.target[0] - self.pos[0]) - self.yaw);
                self.yaw = wrap_angle(self.yaw + diff.clamp(-turn_rate * dt, turn_rate * dt));
                // Slow down for a sharp turn, as anybody would.
                want = self.speed * diff.cos().max(0.35);
            }
        }
        let grip = if driving { CAR_GRIP } else { FOOT_GRIP } * dt;
        self.going += (want - self.going).clamp(-grip, grip);
        let before = self.pos;
        self.pos[0] += self.yaw.cos() * self.going * dt;
        self.pos[1] += self.yaw.sin() * self.going * dt;
        if let Some(area) = cfg.area {
            self.pos[0] = self.pos[0].clamp(area[0], area[2]);
            self.pos[1] = self.pos[1].clamp(area[1], area[3]);
        }
        let moved = [self.pos[0] - before[0], self.pos[1] - before[1]];
        self.travelled_m += moved[0].hypot(moved[1]) as f64;
        if dt > 0.0 {
            [moved[0] / dt, moved[1] / dt]
        } else {
            [0.0, 0.0]
        }
    }

    /// What the game client tells, as often as it tells it
    /// (`server/src/pnetbridge.rs`).
    fn send(&mut self, client: &mut Client, now: u64, unix_ms: f64, cfg: &RoamConfig, velocity: [f32; 2]) {
        let driving = self.mode == Mode::Driving && self.vehicle_id != 0;
        let speed = velocity[0].hypot(velocity[1]);
        let flags = if driving {
            game::FLAG_IN_VEHICLE
        } else if speed > 5.0 {
            game::FLAG_ON_FOOT | game::FLAG_SPRINTING
        } else if speed > 2.4 {
            game::FLAG_ON_FOOT | game::FLAG_RUNNING
        } else if speed > 0.25 {
            game::FLAG_ON_FOOT | game::FLAG_WALKING
        } else {
            game::FLAG_ON_FOOT
        };
        let (flags, yaw) = if self.aiming {
            let to = [cfg.center[0] - self.pos[0], cfg.center[1] - self.pos[1]];
            (flags | game::FLAG_AIMING, heading(to[1].atan2(to[0])))
        } else {
            (flags, heading(self.yaw))
        };
        let velocity3 = game::Vec3::new(velocity[0], velocity[1], 0.0);
        // Numbered by the moment it was taken, and moved to exactly that moment.
        let at = |stamp: u32| {
            let rest = (pace::stamp_rest_ms(unix_ms, stamp) / 1_000.0) as f32;
            let (x, y) = (self.pos[0] + velocity[0] * rest, self.pos[1] + velocity[1] * rest);
            game::Vec3::new(x, y, cfg.height_at(x, y))
        };
        let need = Need {
            now_ms: now,
            least_ms: cfg.least_ms,
            asked_ms: client.input_spacing_ms() as u64,
            unconfirmed: client.unconfirmed(),
        };
        let seq = pace::stamp(unix_ms, self.seq);
        let player = game::PlayerInput {
            seq,
            position: at(seq),
            velocity: velocity3,
            yaw,
            pitch: 0.0,
            health: 200.0,
            armor: 0.0,
            weapon: if self.armed { PISTOL_ID } else { 0 },
            flags,
            vehicle_id: if driving { self.vehicle_id } else { 0 },
            seat: 0,
            character_hash: 0,
            model: 0,
        };
        if self.pace.player(&player, need) {
            self.seq = seq;
            cfg.note('p', client.player_id, seq, player.position, velocity);
            client.send_game_player(&player);
        }
        if driving {
            let seq = pace::stamp(unix_ms, self.vehicle_seq);
            let mut position = at(seq);
            position.z -= CAR_BELOW_PERSON_M;
            let vehicle = game::VehicleInput {
                seq,
                vehicle_id: self.vehicle_id,
                position,
                rotation: crate::upright(heading(self.yaw)),
                velocity: velocity3,
                health: 1000.0,
                doors: 0,
                honk: false,
                engine: true,
                flags: 1,
            };
            if !self.pace.vehicle(&vehicle, need) {
                return;
            }
            self.vehicle_seq = seq;
            cfg.note('v', vehicle.vehicle_id, seq, vehicle.position, velocity);
            if let Ok(body) = game::encode(&game::ClientMessage::Vehicle(vehicle)) {
                client.send_raw_data(KIND_APP8, &body);
                self.vehicle_inputs += 1;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(drivers: f32) -> RoamConfig {
        RoamConfig {
            area: Some([-6000.0, -6000.0, 6000.0, 8000.0]),
            center: [-322.8, 45.6],
            height: 3.4,
            slope: [0.0, 0.0],
            car_model: 0x65A4_6D35_B8A9_CFAD,
            drivers,
            aimers: 0.0,
            dip: None,
            dip_radius: 80.0,
            crowd_radius: CROWD_RADIUS_M,
            crowd_on_foot: false,
            least_ms: 25,
            trace: None,
        }
    }

    #[test]
    fn heading_points_where_the_bot_goes() {
        // The game draws a heading h facing (-sin h, cos h).
        for angle in [0.0f32, 0.7, 1.6, 3.0, -2.2] {
            let h = heading(angle);
            assert!((-h.sin() - angle.cos()).abs() < 1e-5 && (h.cos() - angle.sin()).abs() < 1e-5);
        }
    }

    #[test]
    fn the_ground_rises_with_the_slope() {
        let mut cfg = cfg(0.0);
        cfg.slope = [-0.001, -0.003];
        assert!((cfg.height_at(-322.8, 45.6) - 3.4).abs() < 1e-6);
        assert!((cfg.height_at(-222.8, -54.4) - 3.6).abs() < 1e-4);
    }

    #[test]
    fn driver_share_is_close_to_the_flag() {
        let cfg = cfg(0.15);
        let drivers = (0..20_000)
            .filter(|i| RoamBot::new(*i, [0.0, 0.0], false, &cfg).driver)
            .count();
        assert!((2_700..3_300).contains(&drivers), "{drivers}");
    }

    #[test]
    fn crowd_walkers_stay_near_the_centre_and_area_walkers_travel() {
        let cfg = cfg(0.0);
        let mut crowd = RoamBot::new(3, cfg.center, true, &cfg);
        let mut far = RoamBot::new(4, [0.0, 0.0], false, &cfg);
        crowd.welcomed_ms = Some(0);
        far.welcomed_ms = Some(0);
        crowd.last_ms = 1;
        far.last_ms = 1;
        crowd.mode = Mode::Walking;
        far.mode = Mode::Walking;
        crowd.pick_target(&cfg, 1);
        far.pick_target(&cfg, 1);
        let mut max_from_centre: f32 = 0.0;
        for step in 1..=6_000u64 {
            // 10 Hz for 10 minutes, without a client: move only.
            let now = 1 + step * 100;
            for bot in [&mut crowd, &mut far] {
                bot.travel(&cfg, now, 0.1);
            }
            let dx = crowd.pos[0] - cfg.center[0];
            let dy = crowd.pos[1] - cfg.center[1];
            max_from_centre = max_from_centre.max(dx.hypot(dy));
        }
        assert!(max_from_centre <= CROWD_RADIUS_M + 3.0, "{max_from_centre}");
        assert!(crowd.travelled_m > 1_000.0, "{}", crowd.travelled_m);
        assert!(far.travelled_m > 1_000.0, "{}", far.travelled_m);
        assert!(crowd.legs > 10 && far.legs > 2);
    }

    #[test]
    fn dip_walkers_cross_the_border_and_come_home() {
        let mut cfg = cfg(0.0);
        cfg.dip = Some([-322.8, 45.6]);
        cfg.dip_radius = 80.0;
        // Home in zone 4 (x > -322.8, y > 45.6), 14.4 m from the y border.
        let home = [-300.0, 60.0];
        let mut bot = RoamBot::new(7, home, true, &cfg);
        bot.welcomed_ms = Some(0);
        bot.last_ms = 1;
        bot.mode = Mode::Walking;
        bot.pick_target(&cfg, 1);
        let border_y = 45.6f32;
        let mut above = bot.pos[1] > border_y;
        let mut crossings = 0u32;
        let mut min_y = bot.pos[1];
        let mut max_y = bot.pos[1];
        let mut max_x_off = 0.0f32;
        for step in 1..=6_000u64 {
            bot.travel(&cfg, 1 + step * 100, 0.1);
            let now_above = bot.pos[1] > border_y;
            if now_above != above {
                crossings += 1;
                above = now_above;
            }
            min_y = min_y.min(bot.pos[1]);
            max_y = max_y.max(bot.pos[1]);
            max_x_off = max_x_off.max((bot.pos[0] - home[0]).abs());
        }
        // It crosses to the far side and comes back, again and again, but
        // stays within the dip radius of the border and near home.x.
        assert!(crossings >= 6, "crossings {crossings}");
        assert!(min_y >= border_y - 80.0 - 2.0, "min_y {min_y}");
        assert!(min_y < border_y - 4.0, "min_y {min_y}");
        assert!(max_y <= home[1] + 4.0, "max_y {max_y}");
        assert!(max_x_off <= 14.0, "max_x_off {max_x_off}");
        assert!(bot.legs > 10);
    }

    #[test]
    fn dip_car_keeps_crossing() {
        let mut cfg = cfg(1.0);
        cfg.dip = Some([-322.8, 45.6]);
        cfg.dip_radius = 80.0;
        let home = [-300.0, 60.0];
        let mut bot = RoamBot::new(11, home, true, &cfg);
        bot.welcomed_ms = Some(0);
        bot.last_ms = 1;
        bot.mode = Mode::Driving;
        bot.vehicle_id = 42;
        bot.pick_target(&cfg, 1);
        let border_y = 45.6f32;
        let mut above = bot.pos[1] > border_y;
        let mut crossings = 0u32;
        for step in 1..=6_000u64 {
            bot.travel(&cfg, 1 + step * 100, 0.1);
            let now_above = bot.pos[1] > border_y;
            if now_above != above {
                crossings += 1;
                above = now_above;
            }
        }
        assert!(crossings >= 4, "crossings {crossings}");
        assert!(bot.legs > 6, "legs {}", bot.legs);
    }

    /// Nobody is thrown from one speed to another, at a waypoint, at a stop
    /// or at the edge of the area: what a game shows of it can be measured
    /// against that (`mod/tests/sync_e2e.cpp`).
    #[test]
    fn nobody_jumps_from_one_speed_to_another() {
        let mut cfg = cfg(1.0);
        cfg.area = Some([-1_000.0, -1_000.0, 1_000.0, 1_000.0]);
        for (index, mode) in [(5, Mode::Walking), (6, Mode::Driving), (7, Mode::Driving), (8, Mode::Walking)] {
            for crowd in [false, true] {
                let mut bot = RoamBot::new(index, [900.0, 900.0], crowd, &cfg);
                bot.mode = mode;
                bot.pick_target(&cfg, 1);
                let (mut last, mut worst, mut fastest) = ([0.0f32; 2], 0.0f32, 0.0f32);
                for step in 1..=20 * 600u64 {
                    let now = bot.travel(&cfg, 1 + step * 50, 0.05);
                    worst = worst.max((now[0] - last[0]).hypot(now[1] - last[1]) / 0.05);
                    fastest = fastest.max(now[0].hypot(now[1]));
                    last = now;
                }
                assert!(worst < 26.0, "bot {index}, crowd {crowd}: {worst} m/s²");
                assert!(fastest > 1.0 && bot.legs > 2, "{fastest} m/s, {} legs", bot.legs);
            }
        }
    }
}
