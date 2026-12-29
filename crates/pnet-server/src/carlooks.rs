//! What the cars of the players look like (0.13.0).
//!
//! A car's paint, trim, livery and parts are its own in every game: until
//! 0.13.0 a car came to the others as its bare model, so a police Lowline was a
//! grey one there, and nobody saw the colour that its driver had picked. Now the
//! game of its driver says what it wears, in one text (`mod/car_look.hpp`):
//! `A547B790:06540D01:gvwA...` is its kit, its preset (zeros when it has none)
//! and four signs for each of its parts. Every game that shows a copy asks for
//! that and puts it on.
//!
//! * `leonida:vehicle:look`, client to server, `[vehicle, "A547B790:06540D01:gvwA"]`:
//!   what the vehicle I drive wears. Server to client: the same, for a vehicle
//!   that the client had asked about, now and whenever it changes. An empty look
//!   is the answer when nobody has said anything yet: a copy near the player
//!   waits a moment for the look, and that is how its game knows where it stands.
//! * `leonida:vehicle:looks`, client to server, `[vehicle, vehicle, ...]`: I
//!   show these.
//!
//! A look without parts means that preset as the game has it: that is how a
//! version that an admin puts down comes (`spawn_vehicle`).
//!
//! The server passes the names on and reads nothing in them but that they are
//! names. Shared by `leonida-mp` and `pnet-server` like the rest of the
//! extensions.

use super::{Out, World};
use crate::protocol::ServerMessage;
use std::collections::HashMap;
use std::time::{Duration, Instant};

pub const VEHICLE_LOOK_EVENT: &str = "leonida:vehicle:look";
pub const VEHICLE_LOOKS_EVENT: &str = "leonida:vehicle:looks";

/// Kit and preset, `KKKKKKKK:PPPPPPPP:`.
const HEAD: usize = 18;
/// Parts one look may have, and vehicles one message may ask about.
const MOST_PARTS: usize = 176;
const MOST_ASKED: usize = 40;
/// Games that are told when a car changes; the oldest makes room.
const MOST_GAMES: usize = 256;
const MOST_CARS: usize = 60_000;
/// A car nobody asked about for that long is forgotten.
const FORGET: Duration = Duration::from_secs(45 * 60);
/// The snapshot that says who sits in a car can be a moment behind its game.
const BELIEVE: Duration = Duration::from_secs(4);

struct Car {
    look: String,
    games: Vec<u64>,
    used: Instant,
}

struct Waiting {
    since: Instant,
    player: u64,
    vehicle: u64,
    look: String,
}

#[derive(Default)]
pub struct CarLooks {
    cars: HashMap<u64, Car>,
    waiting: Vec<Waiting>,
    news: Vec<Out>,
    swept: Option<Instant>,
}

/// A look as the games write it: the kit and the preset in eight hex digits
/// each, then four signs of base64url for every part.
pub fn is_look(text: &str) -> bool {
    let text = text.as_bytes();
    (HEAD..=HEAD + 4 * MOST_PARTS).contains(&text.len())
        && (text.len() - HEAD) % 4 == 0
        && text.iter().enumerate().all(|(i, b)| match i {
            8 | 17 => *b == b':',
            _ if i < HEAD => matches!(b, b'0'..=b'9' | b'A'..=b'F'),
            _ => b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'),
        })
}

fn drives(world: &dyn World, player: u64, vehicle: u64) -> bool {
    world.spot(player).is_some_and(|spot| spot.vehicle == vehicle && spot.seat == 0)
}

fn told(vehicle: u64, look: &str) -> ServerMessage {
    ServerMessage::ScriptEvent {
        name: VEHICLE_LOOK_EVENT.into(),
        payload: format!("[{vehicle},\"{look}\"]"),
    }
}

impl CarLooks {
    /// What the car this player drives wears. False: that is no such message.
    pub fn tell(&mut self, world: &dyn World, player: u64, payload: &str, out: &mut Vec<Out>) -> bool {
        let Ok((vehicle, look)) = serde_json::from_str::<(u64, String)>(payload) else {
            return false;
        };
        if vehicle == 0 || !is_look(&look) {
            return false;
        }
        if drives(world, player, vehicle) {
            self.wears(world, player, vehicle, look, out);
        } else if self.waiting.len() < 1_000 {
            self.waiting.retain(|w| w.player != player);
            self.waiting.push(Waiting { since: Instant::now(), player, vehicle, look });
        }
        true
    }

    fn wears(&mut self, world: &dyn World, player: u64, vehicle: u64, look: String, out: &mut Vec<Out>) {
        self.sweep(false);
        let now = Instant::now();
        let car = self.cars.entry(vehicle).or_insert_with(|| Car { look: String::new(), games: Vec::new(), used: now });
        car.used = now;
        if car.look == look {
            return;
        }
        car.games.retain(|game| *game == player || world.player(*game).is_some());
        for game in car.games.iter().filter(|game| **game != player) {
            out.push(Out::To(*game, told(vehicle, &look)));
        }
        car.look = look;
    }

    /// This player's game shows these. False: that is no such message.
    pub fn ask(&mut self, player: u64, payload: &str, out: &mut Vec<Out>) -> bool {
        let Ok(vehicles) = serde_json::from_str::<Vec<u64>>(payload) else {
            return false;
        };
        if vehicles.is_empty() || vehicles.len() > MOST_ASKED {
            return false;
        }
        self.sweep(false);
        let now = Instant::now();
        for vehicle in vehicles.into_iter().filter(|vehicle| *vehicle != 0) {
            let car = self.cars.entry(vehicle).or_insert_with(|| Car { look: String::new(), games: Vec::new(), used: now });
            car.used = now;
            if !car.games.contains(&player) {
                if car.games.len() >= MOST_GAMES {
                    car.games.remove(0);
                }
                car.games.push(player);
            }
            out.push(Out::To(player, told(vehicle, &car.look)));
        }
        true
    }

    /// The server made this vehicle, and it is to look like that.
    pub fn made(&mut self, vehicle: u64, look: &str) {
        let games = self.cars.remove(&vehicle).map(|car| car.games).unwrap_or_default();
        self.news.extend(games.iter().map(|game| Out::To(*game, told(vehicle, look))));
        self.cars.insert(vehicle, Car { look: look.to_string(), games, used: Instant::now() });
    }

    /// Says what waited until the server knew who sits where.
    pub fn tick(&mut self, world: &dyn World, out: &mut Vec<Out>) {
        out.append(&mut self.news);
        if self.waiting.is_empty() {
            return;
        }
        for w in std::mem::take(&mut self.waiting) {
            if drives(world, w.player, w.vehicle) {
                self.wears(world, w.player, w.vehicle, w.look, out);
            } else if w.since.elapsed() < BELIEVE {
                self.waiting.push(w);
            }
        }
    }

    fn sweep(&mut self, now: bool) {
        let due = self.swept.is_none_or(|at| at.elapsed() > Duration::from_secs(300));
        if !now && !due && self.cars.len() < MOST_CARS {
            return;
        }
        self.swept = Some(Instant::now());
        self.cars.retain(|_, car| car.used.elapsed() < FORGET);
        if self.cars.len() >= MOST_CARS {
            let mut ages: Vec<Duration> = self.cars.values().map(|car| car.used.elapsed()).collect();
            ages.sort_unstable();
            let oldest = ages[MOST_CARS / 2];
            self.cars.retain(|_, car| car.used.elapsed() < oldest);
        }
    }

    #[cfg(test)]
    pub(super) fn known(&self) -> usize {
        self.cars.len()
    }
}
