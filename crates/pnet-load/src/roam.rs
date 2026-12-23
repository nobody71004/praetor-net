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
//! Turns are rate-limited (a car cannot spin on the spot), so what a game
//! client shows is smooth driving and running, and the zone cluster sees a
//! steady stream of border crossings with cars and their drivers.

use std::f32::consts::{PI, TAU};

use pnet_core::client::{Client, ClientEvent};
use pnet_core::game_protocol as game;
use pnet_core::proto::KIND_APP8;

/// Pedestrians of the crowd stay this close to the centre.
pub const CROWD_RADIUS_M: f32 = 90.0;
/// Crowd drivers stay this close to the centre.
pub const CROWD_DRIVE_RADIUS_M: f32 = 220.0;
/// Standing still after the Welcome before moving or claiming a car.
const SETTLE_MS: u64 = 2_000;
const CLAIM_RETRY_MS: u64 = 3_000;
const MAX_CLAIM_TRIES: u32 = 5;
/// One claim per bot, so the claim number is always this.
const CLAIM_ID: u32 = 1;

pub struct RoamConfig {
    pub area: Option<[f32; 4]>,
    pub center: [f32; 2],
    pub height: f32,
    pub car_model: u64,
    pub drivers: f32,
    /// Point on a zone border, X,Y: the crowd bots dip across the nearest
    /// border line (x = X or y = Y) and back home, again and again.
    pub dip: Option<[f32; 2]>,
    /// Farthest a bot dips across the border, in metres.
    pub dip_radius: f32,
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
    pub mode: Mode,
    pos: [f32; 2],
    /// Start spot: the home a --dip bot comes back to.
    home: [f32; 2],
    /// --dip: true when the next target is across the border.
    dipping: bool,
    /// Direction of travel, radians from +X (`heading` turns it into the
    /// game's yaw).
    yaw: f32,
    speed: f32,
    target: [f32; 2],
    leg_started_ms: u64,
    leg_budget_ms: u64,
    idle_until_ms: u64,
    welcomed_ms: Option<u64>,
    last_ms: u64,
    rng: u64,
    seq: u32,
    vehicle_seq: u32,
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

fn upright(yaw: f32) -> game::Quat {
    game::Quat {
        x: 0.0,
        y: 0.0,
        z: (yaw / 2.0).sin(),
        w: (yaw / 2.0).cos(),
    }
}

impl RoamBot {
    /// `start` is the bot's spot (game x/y); `crowd` keeps it near the centre.
    pub fn new(index: usize, start: [f32; 2], crowd: bool, cfg: &RoamConfig) -> Self {
        let mut rng = 0xC0FF_EE00_D15E_A5E5 ^ (index as u64).wrapping_mul(0x2545_F491_4F6C_DD1D);
        let roll = (splitmix(&mut rng) >> 40) as f32 / (1u64 << 24) as f32;
        Self {
            crowd,
            driver: roll < cfg.drivers,
            mode: Mode::Settling,
            pos: start,
            home: start,
            dipping: false,
            yaw: (splitmix(&mut rng) >> 40) as f32 / (1u64 << 24) as f32 * TAU,
            speed: 0.0,
            target: start,
            leg_started_ms: 0,
            leg_budget_ms: 0,
            idle_until_ms: 0,
            welcomed_ms: None,
            last_ms: 0,
            rng,
            seq: 0,
            vehicle_seq: 0,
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
        self.vehicle_id = 0;
        self.claim_tries = 0;
        self.gave_up = false;
    }

    fn unit(&mut self) -> f32 {
        (splitmix(&mut self.rng) >> 40) as f32 / (1u64 << 24) as f32
    }

    pub fn speed(&self) -> f32 {
        self.speed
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
            let reach = if driving { CROWD_DRIVE_RADIUS_M } else { CROWD_RADIUS_M };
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
                for axis in 0..2 {
                    let (min, max) = (area[axis] + 20.0, area[axis + 2] - 20.0);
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
    pub fn drive(&mut self, client: &mut Client, now: u64, cfg: &RoamConfig) {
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
                    position: game::Vec3::new(self.pos[0], self.pos[1], cfg.height),
                    rotation: upright(heading(self.yaw)),
                    seat: 0,
                    npc: 0,
                });
                if let Ok(body) = game::encode(&claim) {
                    client.send_raw_reliable(KIND_APP8, &body);
                }
            }
        }

        let mut velocity = [0.0f32, 0.0];
        if matches!(self.mode, Mode::Walking | Mode::Driving) && now >= self.idle_until_ms {
            let dx = self.target[0] - self.pos[0];
            let dy = self.target[1] - self.pos[1];
            let distance = dx.hypot(dy);
            let driving = self.mode == Mode::Driving;
            let dip_crowd = self.crowd && cfg.dip.is_some();
            // Cars normally turn toward the next waypoint 15 m early; a dip
            // car must reach the far side of the border, or it never crosses.
            let arrive = if dip_crowd {
                1.0
            } else if driving {
                15.0
            } else {
                1.0
            };
            if distance <= arrive || now.saturating_sub(self.leg_started_ms) > self.leg_budget_ms {
                if !driving && !dip_crowd && self.unit() < 0.25 {
                    // Stop and stand a moment (idle animation for watchers).
                    self.idle_until_ms = now + 800 + (self.unit() * 3_200.0) as u64;
                    self.speed = 0.0;
                }
                self.pick_target(cfg, now);
                if now < self.idle_until_ms {
                    self.speed = 0.0;
                }
            } else {
                // Turn toward the waypoint at a limited rate: cars carve
                // curves, people turn quickly.
                let want = dy.atan2(dx);
                let turn_rate = if driving {
                    (9.0 / self.speed.max(1.0)).clamp(0.35, 1.2)
                } else {
                    5.0
                };
                let diff = wrap_angle(want - self.yaw);
                self.yaw = wrap_angle(self.yaw + diff.clamp(-turn_rate * dt, turn_rate * dt));
                // Slow down for a sharp turn, as a driver would.
                let along = if driving { diff.cos().max(0.35) } else { 1.0 };
                let step = (self.speed * along * dt).min(distance);
                self.pos[0] += self.yaw.cos() * step;
                self.pos[1] += self.yaw.sin() * step;
                self.travelled_m += step as f64;
                if dt > 0.0 {
                    velocity = [self.yaw.cos() * step / dt, self.yaw.sin() * step / dt];
                }
            }
        }
        if let Some(area) = cfg.area {
            self.pos[0] = self.pos[0].clamp(area[0], area[2]);
            self.pos[1] = self.pos[1].clamp(area[1], area[3]);
        }
        self.send(client, cfg, velocity);
    }

    fn send(&mut self, client: &mut Client, cfg: &RoamConfig, velocity: [f32; 2]) {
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
        let position = game::Vec3::new(self.pos[0], self.pos[1], cfg.height);
        let velocity3 = game::Vec3::new(velocity[0], velocity[1], 0.0);
        self.seq = self.seq.wrapping_add(1);
        client.send_game_player(&game::PlayerInput {
            seq: self.seq,
            position,
            velocity: velocity3,
            yaw: heading(self.yaw),
            pitch: 0.0,
            health: 200.0,
            armor: 0.0,
            weapon: 0,
            flags,
            vehicle_id: if driving { self.vehicle_id } else { 0 },
            seat: 0,
            character_hash: 0,
            model: 0,
        });
        if driving {
            self.vehicle_seq = self.vehicle_seq.wrapping_add(1);
            let vehicle = game::ClientMessage::Vehicle(game::VehicleInput {
                seq: self.vehicle_seq,
                vehicle_id: self.vehicle_id,
                position,
                rotation: upright(heading(self.yaw)),
                velocity: velocity3,
                health: 1000.0,
                doors: 0,
                honk: false,
                engine: true,
                flags: 1,
            });
            if let Ok(body) = game::encode(&vehicle) {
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
            car_model: 0x65A4_6D35_B8A9_CFAD,
            drivers,
            dip: None,
            dip_radius: 80.0,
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
                let dt = 0.1;
                bot.last_ms = now;
                if now >= bot.idle_until_ms {
                    let dx = bot.target[0] - bot.pos[0];
                    let dy = bot.target[1] - bot.pos[1];
                    let d = dx.hypot(dy);
                    if d <= 1.0 || now.saturating_sub(bot.leg_started_ms) > bot.leg_budget_ms {
                        bot.pick_target(&cfg, now);
                    } else {
                        let want = dy.atan2(dx);
                        let diff = wrap_angle(want - bot.yaw);
                        bot.yaw = wrap_angle(bot.yaw + diff.clamp(-5.0 * dt, 5.0 * dt));
                        let s = (bot.speed * dt).min(d);
                        bot.pos[0] += bot.yaw.cos() * s;
                        bot.pos[1] += bot.yaw.sin() * s;
                        bot.travelled_m += s as f64;
                    }
                }
            }
            let dx = crowd.pos[0] - cfg.center[0];
            let dy = crowd.pos[1] - cfg.center[1];
            max_from_centre = max_from_centre.max(dx.hypot(dy));
        }
        assert!(max_from_centre <= CROWD_RADIUS_M + 1.0, "{max_from_centre}");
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
            let now = 1 + step * 100;
            let dt = 0.1;
            bot.last_ms = now;
            if now >= bot.idle_until_ms {
                let dx = bot.target[0] - bot.pos[0];
                let dy = bot.target[1] - bot.pos[1];
                let d = dx.hypot(dy);
                if d <= 1.0 || now.saturating_sub(bot.leg_started_ms) > bot.leg_budget_ms {
                    bot.pick_target(&cfg, now);
                } else {
                    let want = dy.atan2(dx);
                    let diff = wrap_angle(want - bot.yaw);
                    bot.yaw = wrap_angle(bot.yaw + diff.clamp(-5.0 * dt, 5.0 * dt));
                    let s = (bot.speed * dt).min(d);
                    bot.pos[0] += bot.yaw.cos() * s;
                    bot.pos[1] += bot.yaw.sin() * s;
                }
            }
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
        assert!(max_y <= home[1] + 2.0, "max_y {max_y}");
        assert!(max_x_off <= 12.0, "max_x_off {max_x_off}");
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
            let now = 1 + step * 100;
            let dt = 0.1;
            bot.last_ms = now;
            if now >= bot.idle_until_ms {
                let dx = bot.target[0] - bot.pos[0];
                let dy = bot.target[1] - bot.pos[1];
                let d = dx.hypot(dy);
                if d <= 1.0 || now.saturating_sub(bot.leg_started_ms) > bot.leg_budget_ms {
                    bot.pick_target(&cfg, now);
                } else {
                    let want = dy.atan2(dx);
                    let diff = wrap_angle(want - bot.yaw);
                    let turn_rate = (9.0 / bot.speed.max(1.0)).clamp(0.35, 1.2);
                    bot.yaw = wrap_angle(bot.yaw + diff.clamp(-turn_rate * dt, turn_rate * dt));
                    let along = diff.cos().max(0.35);
                    let s = (bot.speed * along * dt).min(d);
                    bot.pos[0] += bot.yaw.cos() * s;
                    bot.pos[1] += bot.yaw.sin() * s;
                }
            }
            let now_above = bot.pos[1] > border_y;
            if now_above != above {
                crossings += 1;
                above = now_above;
            }
        }
        assert!(crossings >= 4, "crossings {crossings}");
        assert!(bot.legs > 6, "legs {}", bot.legs);
    }
}
